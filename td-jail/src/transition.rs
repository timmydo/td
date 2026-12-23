use crate::{
    authority::{
        self, decode_mountinfo_path, mount_identity_for_path, path_is_same_or_child, paths_overlap,
        FilesystemGrant, FilesystemSourceKind, LaunchPlan, ResolvedFile, ResolvedResourceLimits,
    },
    cgroup, firefox, seccomp, sys,
    workload_accounts::{builder_join_mount, BUILDER_JOIN, KVM_DEVICE, KVM_RDEV},
    workspace::{self, WorkspacePlan},
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd};
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

pub const PROBE_ARG: &str = "--probe-transition";
pub const RESOURCE_PROBE_ARG: &str = "--probe-resource-caps";
pub const PROCESS_TOKEN_PROBE_ARG: &str = "--probe-process-token";
pub const APPLICATION_FILTER_PROBE_ARG: &str = "--probe-application-filter";
pub const FIREFOX_SUPPORT_PROBE_ARG: &str = "--probe-firefox-support";
pub const FIREFOX_GL_PROBE_ARG: &str = "--probe-firefox-gl";
pub const FIREFOX_NETWORK_PROBE_ARG: &str = "--probe-firefox-network";
pub const FIREFOX_SOAK_PROBE_ARG: &str = "--probe-firefox-soak";
pub const FIREFOX_SECCOMP_AUDIT_PROBE_ARG: &str = "--probe-firefox-seccomp-audit";
pub const FIREFOX_INPUT_PROBE_ARG: &str = "--probe-firefox-input";
pub const FIREFOX_DOWNLOAD_PROBE_ARG: &str = "--probe-firefox-download";
const FILTER_ARG: &str = "--internal-write-seccomp-filter";
const APPLICATION_SESSION_ARG: &str = "--internal-application-session";
const CGROUP_CLEANUP_ARG: &str = "--internal-cgroup-cleanup";
const CGROUP_CLEANUP_WATCH_ARG: &str = "--internal-cgroup-cleanup-watch";
const CGROUP_CLEANUP_READY: [u8; 1] = [1];
const STAGE2_ARG: &str = "--internal-stage-2";
const STAGE2_PROBE_ARG: &str = "--probe";
const STAGE2_LAUNCH_ARG: &str = "--launch";
const STAGE2_RESOLV_CONF_ARG: &str = "--resolv-conf";
const STAGE2_MACHINE_ID_ARG: &str = "--machine-id";
const STAGE2_TIMEZONE_ARG: &str = "--timezone";
const STAGE2_FIREFOX_AUTOTEST_POLICY_ARG: &str = "--firefox-autotest-policy";
const STAGE2_FIREFOX_SECCOMP_PROBE_ARG: &str = "--firefox-seccomp-probe";
pub(crate) const STAGE2_APPLICATION_FILTER_ARG: &str = "--application-filter";
const STAGE2_FETCH_SOCKET_ARG: &str = "--fetch-socket";
const STAGE2_LOADER_LIBRARY_PATH_ARG: &str = "--loader-library-path";
const STAGE2_RUNTIME_ALIASES_ARG: &str = "--runtime-aliases";
const STAGE2_TERMINAL_ARG: &str = "--terminal";
const STAGE2_WORKING_DIRECTORY_ARG: &str = "--working-directory";
const STAGE2_ENVIRONMENT_ARG: &str = "--environment";
const STAGE2_FILESYSTEMS_ARG: &str = "--filesystems";
const STAGE2_RESOURCES_ARG: &str = "--resources";
const STAGE2_ARGUMENTS_ARG: &str = "--arguments";
const STAGE2_WORKSPACE_ARG: &str = "--workspace";
const STAGE2_PROGRAMS_ARG: &str = "--programs";
const STAGE2_PATH_ARG: &str = "--path";
const STAGE2_ALIASES_ARG: &str = "--path-aliases";
const STAGE2_HOME_ARG: &str = "--home";
const STAGE2_WORKTREES_ARG: &str = "--worktrees";
const STAGE2_REPOSITORIES_ARG: &str = "--repositories";
const STAGE2_CHAIN_ARG: &str = "--git-chain";
const STAGE2_SHARED_ARG: &str = "--shared";
const NO_CGROUP_MEMBERSHIP: &str = "none";
/// Stage 2's spelling for "this launch carries no zone". A tzdb zone name
/// starts every component with a capital, so no zone can be spelled this.
const NO_TIMEZONE: &str = "absent";
const REAPER_CHILD_ARG: &str = "--internal-reaper-child";
const REAPER_ORPHAN_ARG: &str = "--internal-reaper-orphan";
const SURVIVOR_CHILD_ARG: &str = "--internal-survivor-child";
const SURVIVOR_ORPHAN_ARG: &str = "--internal-survivor-orphan";
/// applications/testing.md stage-1 teardown check's three roles. The driver is the only one an
/// operator names.
///
/// The driver spawns the stage-1 role rather than being stage 1 itself for
/// one reason that decides the whole shape: it has to KILL stage 1, and the
/// only kill safe Rust offers is `Child::kill` on a process you spawned.
/// Reaching a pid td-jail did not spawn would mean `kill(2)` with a real pid,
/// and UNSAFE.md, td-jail pins that syscall to pid -1 — so an outside-in probe
/// would have to widen the crate's audited syscall surface to test it.
pub const KILL_REAPS_PROBE_ARG: &str = "--probe-kill-reaps";
const KILL_REAPS_STAGE1_ARG: &str = "--internal-kill-reaps-stage-1";
const KILL_HOLD_CHILD_ARG: &str = "--internal-kill-hold-child";
const STAGE2_KILL_HOLD_ARG: &str = "--kill-hold";
const KILL_REAPS_APPLICATION: &str = "td-jail-cleanup";
pub const TRANSITION_MARKER: &str = "TD-JAIL-TRANSITION-OK";
pub const HOST_DEGRADATION_CGROUP: &str =
    "TD-JAIL-HOST-DEGRADATION aggregate-memory-task-and-cpu-caps=unenforced reason=no-delegated-cgroup";
pub const WORKSPACE_DEGRADATION: &str =
    "TD-JAIL-HOST-DEGRADATION workspace-memory-task-and-cpu-caps=unenforced reason=launcher-cgroup";
pub const HOST_DEGRADATION_WAYLAND: &str =
    "TD-JAIL-HOST-DEGRADATION wayland-global-filter=unenforced reason=direct-host-socket";
const STAGE2_MARKER: &str = "TD-JAIL-STAGE2-OK";
/// What the applications/testing.md stage-1 teardown check driver prints once the killed instance
/// is gone.
///
/// Fixed rather than carrying the pids it observed: the pids differ every
/// boot, and a console oracle that has to pattern-match cannot say the line
/// was produced by the code that did the proving. The pids go on a separate
/// diagnostic line that nothing depends on.
///
/// That diagnostic reaches the console only when the probe FAILS, which is
/// when it is worth reading: the boot leg captures the probe's whole output
/// in a command substitution and echoes it back only on the failure path.
/// On success the leg prints this marker and nothing else.
pub const KILL_REAPS_MARKER: &str = "TD-JAIL-KILL-REAPS-OK";
const STAGE2_HOLD_MARKER: &str = "TD-JAIL-STAGE2-HOLDING";
const TOKEN_LEN: usize = 32;
/// Bytes of randomness in an instance name's suffix.
///
/// Sixteen hex characters onto a name of at most 32 leaves 49, inside the
/// broker's 64-byte instance-name ceiling. It is a uniqueness suffix and not a
/// secret — the broker's own token is the secret — so the width only has to
/// make a collision between two live launches implausible.
const INSTANCE_SUFFIX_LEN: usize = 8;
const TEST_LEAK_ENV: &str = "TD_JAIL_TEST_LEAK_FD";
const MAX_CAPABILITY: u32 = 63;
const SYS_ADMIN_MASK: u64 = 1_u64 << sys::CAP_SYS_ADMIN;
const SETPCAP_MASK: u64 = 1_u64 << sys::CAP_SETPCAP;

const SCRATCH_ROOT: &str = "/tmp";
const NEW_ROOT: &str = "/tmp/td-jail-root";
const PUT_OLD: &str = "/tmp/td-jail-root/oldroot";
const OLD_ROOT: &str = "/oldroot";
const REAPER_PROBE_PATH: &str = "/tmp/td-jail-reaper-probe";
const REAPER_TIMEOUT: Duration = Duration::from_secs(2);
const REAPER_POLL: Duration = Duration::from_millis(5);
/// How long applications/testing.md stage-1 teardown check's driver gives the kernel to empty the
/// killed instance out of the host's `/proc`.
///
/// Generous because the failure it must not produce is a flake: the teardown
/// it waits for is a kernel one with no userspace polling in it, so a real
/// pass takes milliseconds and only a real defect approaches this.
const KILL_REAPS_TIMEOUT: Duration = Duration::from_secs(10);
/// The cleanup watcher gets its own window after the processes have stopped.
/// Its internal empty-leaf wait has the same ten-second ceiling; the extra
/// margin covers the final directory removal and the driver's observation.
const KILL_REAPS_CGROUP_TIMEOUT: Duration = Duration::from_secs(12);
const KILL_REAPS_POLL: Duration = Duration::from_millis(10);
/// The ceiling on every process that deliberately holds still for the stage-1 teardown check (applications/testing.md).
///
/// The driver's own deadline is far shorter, so no passing run reaches this.
/// It exists so that a defect in the probe cannot leave a jailed process
/// holding a boot open until the td-vmm oracle's whole-run timeout, which
/// would report the failure as something else entirely.
const KILL_HOLD_CEILING: Duration = Duration::from_secs(120);
/// The ceiling on the two roles that BLOCK, which is a different problem
/// from the ceiling on the two that hold.
///
/// `hold_until_reaped` only binds a role that has already reported. A stage
/// 2 that hangs BEFORE its report leaves stage 1 blocked in
/// `read_report_line`, and a stage 1 that hangs leaves the driver blocked in
/// the same call -- and neither read can carry a deadline of its own,
/// because a pipe read in `std` has no timeout. So the deadline lives
/// outside the read, in a thread.
///
/// Below `KILL_HOLD_CEILING` on purpose: the blocked roles give up first,
/// and the holders then expire on their own rather than being left behind
/// by a process that has already reported failure.
const KILL_REAPS_CEILING: Duration = Duration::from_secs(60);
/// Fresh outer ceiling after the driver finishes its pre-kill proof.
/// The two sequential production waits total 22 seconds; one extra second
/// keeps the watchdog outside their own deadline decisions.
const KILL_REAPS_POST_CEILING: Duration = Duration::from_secs(23);
const KILL_HOLD_POLL: Duration = Duration::from_millis(50);
/// Ceiling on the one line the stage-1 role reports to the driver, and on the
/// one the held stage 2 reports to it.
const KILL_REAPS_REPORT_LIMIT: u64 = 128;
/// Ceiling on the `/proc` walk that resolves the jailed descendant.
const MAX_PROC_SCAN: usize = 4096;
const SURVIVOR_TERM_TIMEOUT: Duration = Duration::from_secs(2);
const SURVIVOR_KILL_TIMEOUT: Duration = Duration::from_secs(2);
const SURVIVOR_PROBE_LIFETIME: Duration = Duration::from_secs(30);
const PULSE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STAGE2_OUTPUT_LIMIT: usize = 4096;
const FIREFOX_SECCOMP_AUDIT_LIMIT: u64 = 32 * 1024 * 1024;
const WRITE_PROBE_PREFIX: &str = ".td-jail-write-probe-";
const ETC_SIZE_BYTES: usize = 8 * 1024 * 1024;
const NSSWITCH_CONF: &str = "passwd: files\ngroup: files\nhosts: files dns\n";
const RUNTIME_ROOT: &str = "/usr";
const LOCALTIME_PATH: &str = "/etc/localtime";
const TD_OWNED_ETC_NAMES: &[&str] = &[
    "group",
    "hostname",
    "hosts",
    "localtime",
    "machine-id",
    "nsswitch.conf",
    "passwd",
    "resolv.conf",
    "ssl",
];
const RUNTIME_ETC_ALLOWLIST: &[&str] = &[
    "dconf",
    "fonts",
    "gtk-3.0",
    "gtk-4.0",
    "ld.so.cache",
    "ld.so.conf",
    "ld.so.conf.d",
    "pango",
    "pulse",
    "vulkan",
    "xdg",
];
const RUNTIME_ALIASES: &[(&str, &str)] = &[
    ("bin", "/usr/bin"),
    ("lib", "/usr/lib"),
    ("lib64", "/usr/lib64"),
    ("sbin", "/usr/sbin"),
];
/// A workspace takes the loader directories and selected tools from its runtime.
const WORKSPACE_RUNTIME_ALIASES: &[(&str, &str)] = &[("lib", "/usr/lib"), ("lib64", "/usr/lib64")];
const WORKSPACE_RUNTIME_TOOLS: &[(&str, &str)] = &[
    ("sh", "/usr/bin/bash"),
    ("bash", "/usr/bin/bash"),
    ("curl", "/usr/bin/curl"),
];
/// Keep SDK implementations visible through PATH as native /bin grows.
const RUNTIME_PATH_TOOLS: &[&str] = &["find", "fold", "stat", "awk", "sha512sum", "diff"];
/// `native-glibc`'s `/lib64`: the same links as `/lib`, so a foreign
/// program's `/lib64/ld-linux-x86-64.so.2` is td's glibc loader.
const NATIVE_LIB64_TARGET: &str = "/lib";

/// A workspace's runtime supplies the loader's files in place of the
/// host's, and nothing else of its `/etc`.
const WORKSPACE_RUNTIME_ETC_ALLOWLIST: &[&str] = &["ld.so.cache", "ld.so.conf", "ld.so.conf.d"];
/// The workspace `/etc` names a runtime may never replace: its synthesized
/// files and development's resolver.
const WORKSPACE_OWNED_ETC_NAMES: &[&str] = &[
    "group",
    "hostname",
    "hosts",
    "nsswitch.conf",
    "passwd",
    "resolv.conf",
];

/// What a kind's `/etc` takes from its runtime's `usr/etc`, and the names
/// the kind owns, which the allowlist must leave out.
struct RuntimeEtc {
    allowlist: &'static [&'static str],
    owned: &'static [&'static str],
}

const APPLICATION_RUNTIME_ETC: RuntimeEtc = RuntimeEtc {
    allowlist: RUNTIME_ETC_ALLOWLIST,
    owned: TD_OWNED_ETC_NAMES,
};
const WORKSPACE_RUNTIME_ETC: RuntimeEtc = RuntimeEtc {
    allowlist: WORKSPACE_RUNTIME_ETC_ALLOWLIST,
    owned: WORKSPACE_OWNED_ETC_NAMES,
};

const DEVICE_NODES: &[(&str, u64, u64)] = &[
    ("null", 1, 3),
    ("zero", 1, 5),
    ("full", 1, 7),
    ("random", 1, 8),
    ("urandom", 1, 9),
];

/// Bound into `/dev` only under `devices=tty`. Inside the jail it resolves,
/// as everywhere, to the opener's controlling terminal, which stage 1
/// acquired and read back before stage 2 existed.
const TERMINAL_NODE: (&str, u64, u64) = ("tty", 5, 0);

/// Unix98 pseudo-terminal slaves are the only terminal class the grant
/// accepts: a fresh pty such as td-term's, never a console or serial line.
const PTY_SLAVE_MAJORS: std::ops::RangeInclusive<u64> = 136..=143;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Identity {
    uid: u32,
    gid: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LaunchIdentityMap {
    inside: Identity,
    outside: Identity,
}

#[derive(Debug, Eq, PartialEq)]
struct NamespaceSnapshot {
    user: PathBuf,
    mount: PathBuf,
    pid: PathBuf,
    uts: PathBuf,
    network: PathBuf,
}

#[derive(Debug, Default, Eq, PartialEq)]
struct SurvivorReap {
    count: u64,
    sole_child: Option<(i32, i32)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrainOutcome {
    Drained,
    DeadlineExpired,
}

impl SurvivorReap {
    fn record(&mut self, pid: i32, status: i32) {
        self.sole_child = if self.count == 0 {
            Some((pid, status))
        } else {
            None
        };
        self.count = self.count.saturating_add(1);
    }
}

impl NamespaceSnapshot {
    fn read() -> io::Result<Self> {
        Ok(Self {
            user: fs::read_link("/proc/self/ns/user")?,
            mount: fs::read_link("/proc/self/ns/mnt")?,
            pid: fs::read_link("/proc/self/ns/pid")?,
            uts: fs::read_link("/proc/self/ns/uts")?,
            network: fs::read_link("/proc/self/ns/net")?,
        })
    }

    fn require_application_change(&self, before: &Self, isolate_network: bool) -> io::Result<()> {
        for (name, old, new) in [
            ("user", &before.user, &self.user),
            ("mount", &before.mount, &self.mount),
            ("uts", &before.uts, &self.uts),
        ] {
            if old == new {
                return Err(io::Error::other(format!(
                    "unshare reported success but the {name} namespace did not change"
                )));
            }
        }
        match (isolate_network, self.network == before.network) {
            (true, true) => Err(io::Error::other(
                "unshare reported success but the network namespace did not change",
            )),
            (false, false) => Err(io::Error::other(
                "shared network policy unexpectedly changed the network namespace",
            )),
            _ => Ok(()),
        }
    }
}

fn require_child_pid_namespace_changed(before: &NamespaceSnapshot, child: u32) -> io::Result<()> {
    let path = format!("/proc/{child}/ns/pid");
    let current = fs::read_link(&path)
        .map_err(|e| io::Error::other(format!("read stage-2 PID namespace at {path}: {e}")))?;
    if current == before.pid {
        return Err(io::Error::other(
            "stage 2 remained in stage 1's PID namespace",
        ));
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub enum Mode {
    Probe,
    ResourceProbe {
        application: String,
    },
    ApplicationFilterProbe {
        application: String,
        filter: authority::ApplicationFilter,
    },
    ProcessTokenProbe {
        application: String,
        token: String,
    },
    FirefoxSupportProbe,
    FirefoxGlProbe,
    FirefoxNetworkProbe,
    FirefoxSoakProbe,
    FirefoxSeccompAuditProbe {
        firefox_pid: u32,
    },
    FirefoxInputProbe {
        stage: firefox::InputStage,
    },
    FirefoxDownloadProbe,
    WriteFilter(authority::ApplicationFilter),
    ApplicationSession {
        parent: u32,
        argv0: OsString,
        arguments: Vec<OsString>,
    },
    CgroupCleanupBootstrap {
        membership: String,
    },
    CgroupCleanupWatcher {
        membership: String,
    },
    Stage2 {
        token: [u8; TOKEN_LEN],
        identity: Identity,
        outside_identity: Identity,
        action: Stage2Action,
    },
    ReaperChild,
    ReaperOrphan,
    SurvivorChild,
    SurvivorOrphan,
    KillReapsProbe,
    KillReapsStage1 {
        expected_parent: u32,
        instance: String,
    },
    KillHoldChild,
}

/// Everything stage 2 was told to launch, which is most of what `Mode` is.
///
/// Held BEHIND the variant rather than in it: inline, this one case decided
/// the size of every `Mode` value the parser returns, including the modes that
/// carry nothing. It is parsed once per process and consumed once, so the
/// indirection costs a pointer hop on a path that runs a single time.
#[derive(Debug, Eq, PartialEq)]
pub struct Stage2Launch {
    render: Option<RenderView>,
    security_keys: Vec<u8>,
    entry: String,
    resolv_conf: bool,
    machine_id: String,
    timezone: Option<String>,
    firefox_autotest_policy: bool,
    firefox_seccomp_probe: bool,
    application_filter: authority::ApplicationFilter,
    /// The fetch service's directory is bound under the runtime directory
    /// (`sockets=fetch`), and the readback requires it there, its socket
    /// under it.
    fetch_socket: bool,
    /// The runtime supplies the loader: stage 1 linked the four aliases
    /// into `/usr` and said so in its own word, and stage 2 proves them.
    runtime_aliases: bool,
    /// Stage 1 acquired the session's controlling terminal and passed it as
    /// this process's stdout; the entry gets it as all three stdio.
    terminal: bool,
    /// Where the entry starts, as the jail spells it: the caller's own
    /// directory mapped through the grant that binds it, or None when the
    /// caller stood outside every grant. Stage 2 still requires the
    /// directory to be there before it uses it, so this is a request and
    /// not a promise.
    working_directory: Option<PathBuf>,
    environment: Vec<(OsString, OsString)>,
    filesystems: Vec<Stage2Filesystem>,
    resources: ResolvedResourceLimits,
    cgroup_membership: String,
    arguments: Vec<OsString>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Stage2Action {
    Probe,
    /// applications/testing.md stage-1 teardown check: become the instance, then wait to be torn
    /// down.
    ///
    /// It shares `Probe`'s containment exactly — same absent filesystem plan,
    /// same empty `/etc` binding, same probe-only reaper-probe bind — because
    /// the thing under test is what stage 1's death does, not what stage 2
    /// was told to mount. The one difference is the terminal arm.
    KillHold {
        cgroup_membership: String,
    },
    Launch(Box<Stage2Launch>),
    /// The `workspace` kind: its own plan, filter and channel stdio.
    Workspace(Box<Stage2Workspace>),
}

impl Stage2Action {
    /// Only a launch names one; every probe runs under the standard program.
    fn application_filter(&self) -> authority::ApplicationFilter {
        match self {
            Stage2Action::Launch(launch) => launch.application_filter,
            _ => authority::ApplicationFilter::Standard,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchMounts {
    Ephemeral,
    Sandbox,
    Workspace,
}

impl ScratchMounts {
    fn builder_join(self, development: bool, runtime: bool) -> bool {
        self == Self::Sandbox && development && !runtime
    }

    fn for_workspace(plan: &WorkspacePlan) -> Self {
        if plan.sandbox {
            Self::Sandbox
        } else if plan.scratch.is_empty() {
            Self::Ephemeral
        } else {
            Self::Workspace
        }
    }
}

/// What stage 2 of a `workspace` launch was told: the plan it reads back
/// and the entry it starts. The environment is not carried; it follows
/// from `home`, `path` and `runtime` (`workspace::environment`).
#[derive(Debug, Eq, PartialEq)]
pub struct Stage2Workspace {
    development: bool,
    scratch: ScratchMounts,
    /// A runtime is bound at `/usr`, in place of the host's `/usr`, `/lib` and
    /// `/lib64`.
    runtime: bool,
    /// `native-glibc`: td's glibc ABI at `/lib` and `/lib64`, in place of
    /// the host's.
    native: bool,
    kvm: bool,
    programs: Vec<String>,
    aliases: Vec<crate::host_path::Alias>,
    path: Vec<PathBuf>,
    home: PathBuf,
    worktrees: Vec<PathBuf>,
    repositories: Vec<PathBuf>,
    chain: Vec<Stage2Filesystem>,
    shared: Vec<Stage2Filesystem>,
    working_directory: PathBuf,
    arguments: Vec<OsString>,
}

impl Stage2Workspace {
    fn entry(&self) -> io::Result<PathBuf> {
        self.programs
            .first()
            .map(|name| Path::new(workspace::PROGRAM_DIR).join(name))
            .ok_or_else(usage_error)
    }

    fn trees(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.home.as_path())
            .chain(self.worktrees.iter().map(PathBuf::as_path))
            .chain(self.repositories.iter().map(PathBuf::as_path))
            .chain(self.shared.iter().map(|grant| grant.target.as_path()))
    }
}

#[derive(Clone, Copy)]
struct Stage2ResourceBinding<'a> {
    limits: ResolvedResourceLimits,
    membership: &'a str,
}

/// What this launch's selective `/etc` CONTAINS, carried as one value.
///
/// Four facts rather than four parameters because they are one decision, and
/// because two adjacent booleans threaded through two frames are two chances
/// to transpose them — which would build one `/etc` and prove a different one
/// correct, with both halves agreeing.
#[derive(Clone, Copy)]
struct EtcBinding<'a> {
    resolv_conf: bool,
    timezone: Option<&'a str>,
    firefox_autotest_policy: bool,
    machine_id: Option<&'a str>,
    /// The forwarded `TERM` under the grant, whose one description is bound.
    terminal: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct Stage2MountBinding<'a> {
    render: Option<&'a RenderView>,
    security_keys: &'a [SecurityKey],
    filesystems: &'a [FilesystemGrant],
    resolv_conf: bool,
    machine_id: &'a str,
    timezone: Option<&'a str>,
    firefox_autotest_policy: bool,
    firefox_seccomp_probe: bool,
    application_filter: authority::ApplicationFilter,
    fetch_socket: bool,
    loader_library_path: Option<&'a str>,
    runtime_aliases: bool,
    terminal: bool,
    working_directory: Option<&'a Path>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RuntimeEtcEntry {
    name: &'static str,
    source: PathBuf,
    source_kind: FilesystemSourceKind,
    source_device: u64,
    source_inode: u64,
}

struct CgroupCleanup {
    child: Option<Child>,
    keepalive: Option<io::PipeWriter>,
}

struct ManagedCgroup {
    instance: Option<cgroup::Instance>,
    cleanup: Option<CgroupCleanup>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stage2Filesystem {
    target: PathBuf,
    read_only: bool,
    source_kind: FilesystemSourceKind,
}

pub fn parse_mode<I>(
    admission: &impl crate::allocation::Reservations,
    mut args: I,
) -> io::Result<Mode>
where
    I: Iterator<Item = OsString>,
{
    let mode = args.next().ok_or_else(usage_error)?;
    if mode == PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::Probe);
    }
    if mode == RESOURCE_PROBE_ARG {
        let application = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        authority::validate_application_name(&application)?;
        return Ok(Mode::ResourceProbe { application });
    }
    if mode == APPLICATION_FILTER_PROBE_ARG {
        let application = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        let filter = args
            .next()
            .as_deref()
            .and_then(OsStr::to_str)
            .and_then(authority::ApplicationFilter::from_wire)
            .ok_or_else(usage_error)?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::ApplicationFilterProbe {
            application,
            filter,
        });
    }
    if mode == PROCESS_TOKEN_PROBE_ARG {
        let application = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        let token = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        authority::validate_application_name(&application)?;
        if !cgroup::valid_process_token(&token) {
            return Err(usage_error());
        }
        return Ok(Mode::ProcessTokenProbe { application, token });
    }
    if mode == FIREFOX_GL_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxGlProbe);
    }
    if mode == FIREFOX_SUPPORT_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxSupportProbe);
    }
    if mode == FIREFOX_NETWORK_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxNetworkProbe);
    }
    if mode == FIREFOX_SOAK_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxSoakProbe);
    }
    if mode == FIREFOX_SECCOMP_AUDIT_PROBE_ARG {
        let firefox_pid = parse_positive_pid(args.next())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxSeccompAuditProbe { firefox_pid });
    }
    if mode == FIREFOX_INPUT_PROBE_ARG {
        let stage = args
            .next()
            .and_then(|value| value.into_string().ok())
            .and_then(|value| firefox::InputStage::parse(&value))
            .ok_or_else(usage_error)?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxInputProbe { stage });
    }
    if mode == FIREFOX_DOWNLOAD_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::FirefoxDownloadProbe);
    }
    if mode == FILTER_ARG {
        let filter = match args.next() {
            None => authority::ApplicationFilter::Standard,
            Some(name) => name
                .to_str()
                .and_then(authority::ApplicationFilter::from_wire)
                .ok_or_else(usage_error)?,
        };
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::WriteFilter(filter));
    }
    if mode == APPLICATION_SESSION_ARG {
        let parent = parse_positive_pid(args.next())?;
        let argv0 = args.next().ok_or_else(usage_error)?;
        let mut arguments = Vec::new();
        for arg in args {
            crate::allocation::push_in(admission, &mut arguments, arg)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        return Ok(Mode::ApplicationSession {
            parent,
            argv0,
            arguments,
        });
    }
    if mode == CGROUP_CLEANUP_ARG {
        let membership = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        cgroup::validate_expected_membership(&membership)?;
        return Ok(Mode::CgroupCleanupBootstrap { membership });
    }
    if mode == CGROUP_CLEANUP_WATCH_ARG {
        let membership = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        cgroup::validate_expected_membership(&membership)?;
        return Ok(Mode::CgroupCleanupWatcher { membership });
    }
    if mode == STAGE2_ARG {
        let encoded = args.next().ok_or_else(usage_error)?;
        let uid = parse_id(args.next(), "uid")?;
        let gid = parse_id(args.next(), "gid")?;
        let outside_uid = parse_id(args.next(), "outside uid")?;
        let outside_gid = parse_id(args.next(), "outside gid")?;
        let action = parse_stage2_action(admission, &mut args, uid)?;
        return Ok(Mode::Stage2 {
            token: decode_token(&encoded)?,
            identity: Identity { uid, gid },
            outside_identity: Identity {
                uid: outside_uid,
                gid: outside_gid,
            },
            action,
        });
    }
    if mode == REAPER_CHILD_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::ReaperChild);
    }
    if mode == REAPER_ORPHAN_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::ReaperOrphan);
    }
    if mode == SURVIVOR_CHILD_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::SurvivorChild);
    }
    if mode == SURVIVOR_ORPHAN_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::SurvivorOrphan);
    }
    if mode == KILL_REAPS_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::KillReapsProbe);
    }
    if mode == KILL_REAPS_STAGE1_ARG {
        let expected_parent = parse_positive_pid(args.next())?;
        let instance = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        cgroup::validate_instance_for_application(&instance, KILL_REAPS_APPLICATION)?;
        return Ok(Mode::KillReapsStage1 {
            expected_parent,
            instance,
        });
    }
    if mode == KILL_HOLD_CHILD_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Mode::KillHoldChild);
    }
    Err(usage_error())
}

fn parse_stage2_action<I>(
    admission: &impl crate::allocation::Reservations,
    args: &mut I,
    uid: u32,
) -> io::Result<Stage2Action>
where
    I: Iterator<Item = OsString>,
{
    let action = args.next().ok_or_else(usage_error)?;
    if action == STAGE2_PROBE_ARG {
        if args.next().is_some() {
            return Err(usage_error());
        }
        return Ok(Stage2Action::Probe);
    }
    if action == STAGE2_KILL_HOLD_ARG {
        let cgroup_membership = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if args.next().is_some() {
            return Err(usage_error());
        }
        cgroup::validate_expected_membership(&cgroup_membership)?;
        return Ok(Stage2Action::KillHold { cgroup_membership });
    }
    if action == STAGE2_WORKSPACE_ARG {
        return parse_stage2_workspace(admission, args)
            .map(|plan| Stage2Action::Workspace(Box::new(plan)));
    }
    if action == STAGE2_LAUNCH_ARG {
        let entry = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        authority::validate_entry(&entry)?;
        if args.next().as_deref() != Some(STAGE2_RESOLV_CONF_ARG.as_ref()) {
            return Err(usage_error());
        }
        let resolv_conf = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("present") => true,
            Some("absent") => false,
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_MACHINE_ID_ARG.as_ref()) {
            return Err(usage_error());
        }
        let machine_id = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if !authority::valid_machine_id(&machine_id) {
            return Err(usage_error());
        }
        if args.next().as_deref() != Some(STAGE2_TIMEZONE_ARG.as_ref()) {
            return Err(usage_error());
        }
        let timezone = match args.next().ok_or_else(usage_error)?.into_string() {
            Ok(value) if value == NO_TIMEZONE => None,
            Ok(value) if authority::valid_timezone_name(&value) => Some(value),
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_FIREFOX_AUTOTEST_POLICY_ARG.as_ref()) {
            return Err(usage_error());
        }
        let firefox_autotest_policy = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("present") => true,
            Some("absent") => false,
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_FIREFOX_SECCOMP_PROBE_ARG.as_ref()) {
            return Err(usage_error());
        }
        let firefox_seccomp_probe = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("present") => true,
            Some("absent") => false,
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_APPLICATION_FILTER_ARG.as_ref()) {
            return Err(usage_error());
        }
        let application_filter = args
            .next()
            .as_deref()
            .and_then(OsStr::to_str)
            .and_then(authority::ApplicationFilter::from_wire)
            .ok_or_else(usage_error)?;
        // The audit proof's helper and its marker describe the standard program.
        if firefox_seccomp_probe && application_filter != authority::ApplicationFilter::Standard {
            return Err(usage_error());
        }
        if args.next().as_deref() != Some(STAGE2_FETCH_SOCKET_ARG.as_ref()) {
            return Err(usage_error());
        }
        let fetch_socket = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("present") => true,
            Some("absent") => false,
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_RUNTIME_ALIASES_ARG.as_ref()) {
            return Err(usage_error());
        }
        let runtime_aliases = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("present") => true,
            Some("absent") => false,
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_LOADER_LIBRARY_PATH_ARG.as_ref()) {
            return Err(usage_error());
        }
        let loader_library_path = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("absent") => None,
            Some("present") => Some(
                args.next()
                    .ok_or_else(usage_error)?
                    .into_string()
                    .map_err(|_| usage_error())?,
            ),
            _ => return Err(usage_error()),
        };
        authority::validate_stage2_loader_library_path(loader_library_path.as_deref())?;
        // A package library path is searched by the runtime's loader, which
        // only the aliases reach.
        if loader_library_path.is_some() && !runtime_aliases {
            return Err(usage_error());
        }
        if args.next().as_deref() != Some(STAGE2_TERMINAL_ARG.as_ref()) {
            return Err(usage_error());
        }
        let terminal = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("present") => true,
            Some("absent") => false,
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_WORKING_DIRECTORY_ARG.as_ref()) {
            return Err(usage_error());
        }
        let working_directory = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("absent") => None,
            Some("present") => {
                let value = PathBuf::from(args.next().ok_or_else(usage_error)?);
                authority::validate_stage2_working_directory(&value)?;
                Some(value)
            }
            _ => return Err(usage_error()),
        };
        if args.next().as_deref() != Some(STAGE2_ENVIRONMENT_ARG.as_ref()) {
            return Err(usage_error());
        }
        let count = parse_count(args.next(), "environment count")?;
        let max_entries = authority::MAX_ENVIRONMENT_ENTRIES
            + if terminal {
                authority::TERMINAL_ENVIRONMENT_ENTRIES
            } else {
                0
            };
        if count > max_entries {
            return Err(usage_error());
        }
        let mut environment = crate::allocation::with_capacity_in(admission, count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        for _ in 0..count {
            let key = args.next().ok_or_else(usage_error)?;
            let value = args.next().ok_or_else(usage_error)?;
            environment.push((key, value));
        }
        authority::validate_environment_list(
            &environment,
            uid,
            loader_library_path.as_deref(),
            // Stage 1 emitted this authenticated environment from the
            // permission-bearing ApplicationSpec. Here the environment is
            // the stage-2 wire format, so this proves only that its Pulse
            // pair remains internally complete and exact.
            environment.iter().any(|(key, _)| key == "PULSE_SERVER"),
            terminal,
        )?;
        if args.next().as_deref() != Some(STAGE2_FILESYSTEMS_ARG.as_ref()) {
            return Err(usage_error());
        }
        let filesystem_count = parse_count(args.next(), "filesystem count")?;
        if filesystem_count > crate::permissions::MAX_FILESYSTEM_ENTRIES {
            return Err(usage_error());
        }
        let mut filesystems = crate::allocation::with_capacity_in(admission, filesystem_count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        for _ in 0..filesystem_count {
            let target = args
                .next()
                .ok_or_else(usage_error)?
                .into_string()
                .map_err(|_| usage_error())?;
            let target = PathBuf::from(target);
            authority::validate_filesystem_target(&target)?;
            if filesystems
                .last()
                .is_some_and(|prior: &Stage2Filesystem| prior.target >= target)
            {
                return Err(usage_error());
            }
            if filesystems
                .iter()
                .any(|grant: &Stage2Filesystem| paths_overlap(&grant.target, &target))
            {
                return Err(usage_error());
            }
            let mode = args.next().ok_or_else(usage_error)?;
            let (read_only, source_kind) = match mode.to_str() {
                Some("ro-dir") => (true, FilesystemSourceKind::Directory),
                Some("rw-dir") => (false, FilesystemSourceKind::Directory),
                Some("ro-file") => (true, FilesystemSourceKind::File),
                Some("rw-file") => (false, FilesystemSourceKind::File),
                _ => return Err(usage_error()),
            };
            filesystems.push(Stage2Filesystem {
                target,
                read_only,
                source_kind,
            });
        }
        if args.next().as_deref() != Some(STAGE2_RESOURCES_ARG.as_ref()) {
            return Err(usage_error());
        }
        let memory_high_bytes = parse_u64(args.next(), "memory-high")?;
        let memory_max_bytes = parse_u64(args.next(), "memory-max")?;
        let pids_max = parse_id(args.next(), "pids-max")?;
        let cpu_quota_usec = parse_u64(args.next(), "cpu-max quota")?;
        let cpu_period_usec = parse_u64(args.next(), "cpu-max period")?;
        let resources = ResolvedResourceLimits::from_stage2(
            memory_high_bytes,
            memory_max_bytes,
            pids_max,
            cpu_quota_usec,
            cpu_period_usec,
        )?;
        let cgroup_membership = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if cgroup_membership != NO_CGROUP_MEMBERSHIP {
            cgroup::validate_expected_membership(&cgroup_membership)?;
        }
        let mut render = if loader_library_path.as_deref()
            == Some(crate::flathub_app::FIREFOX_GL_LIBRARY_PATH)
        {
            if entry != "/app/bin/firefox"
                || application_filter != authority::ApplicationFilter::Standard
                || cgroup_membership == NO_CGROUP_MEMBERSHIP
                || args.next().as_deref() != Some(OsStr::new("--render-node"))
            {
                return Err(usage_error());
            }
            let mut word = || {
                args.next()
                    .and_then(|arg| arg.into_string().ok())
                    .ok_or_else(usage_error)
            };
            Some(RenderView::parse(word()?, word()?)?)
        } else {
            None
        };
        let mut security_keys = Vec::new();
        let mut delimiter = args.next();
        if delimiter.as_deref() == Some(OsStr::new("--web-render-node")) {
            if entry != "/app/bin/td-web"
                || application_filter != authority::ApplicationFilter::Web
                || cgroup_membership == NO_CGROUP_MEMBERSHIP
                || loader_library_path.is_some()
                || runtime_aliases
                || terminal
            {
                return Err(usage_error());
            }
            let device = args
                .next()
                .and_then(|s| s.into_string().ok())
                .ok_or_else(usage_error)?;
            render = Some(RenderView::native(device)?);
            delimiter = args.next();
        }
        while delimiter.as_deref() == Some(OsStr::new("--security-key")) {
            let web = entry == "/app/bin/td-web"
                && application_filter == authority::ApplicationFilter::Web
                && loader_library_path.is_none()
                && !runtime_aliases
                && !terminal;
            let firefox = entry == "/app/bin/firefox"
                && application_filter == authority::ApplicationFilter::Standard;
            if !(web || firefox) || cgroup_membership == NO_CGROUP_MEMBERSHIP {
                return Err(usage_error());
            }
            let index = args
                .next()
                .and_then(|arg| {
                    let word = arg.to_str()?;
                    if !word.bytes().all(|b| b.is_ascii_digit())
                        || (word.len() > 1 && word.starts_with('0'))
                    {
                        return None;
                    }
                    word.parse::<u8>().ok()
                })
                .filter(|index| security_keys.last().is_none_or(|last| last < index))
                .ok_or_else(usage_error)?;
            crate::allocation::push_in(admission, &mut security_keys, index)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            delimiter = args.next();
        }
        if delimiter.as_deref() != Some(STAGE2_ARGUMENTS_ARG.as_ref()) {
            return Err(usage_error());
        }
        return Ok(Stage2Action::Launch(Box::new(Stage2Launch {
            render,
            security_keys,
            entry,
            resolv_conf,
            machine_id,
            timezone,
            firefox_autotest_policy,
            firefox_seccomp_probe,
            application_filter,
            fetch_socket,
            runtime_aliases,
            terminal,
            working_directory,
            environment,
            filesystems,
            resources,
            cgroup_membership,
            arguments: authority::collect_arguments(admission, args)?,
        })));
    }
    Err(usage_error())
}

fn parse_u64(value: Option<OsString>, name: &str) -> io::Result<u64> {
    value
        .ok_or_else(usage_error)?
        .to_str()
        .ok_or_else(usage_error)?
        .parse()
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid stage-2 {name}: {error}"),
            )
        })
}

fn parse_id(value: Option<OsString>, name: &str) -> io::Result<u32> {
    value
        .ok_or_else(usage_error)?
        .to_str()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("stage-2 {name} is not UTF-8"),
            )
        })?
        .parse()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid stage-2 {name}: {e}"),
            )
        })
}

fn parse_positive_pid(value: Option<OsString>) -> io::Result<u32> {
    let value = value.ok_or_else(usage_error)?;
    let value = value.to_str().ok_or_else(usage_error)?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(usage_error());
    }
    let pid = value.parse::<u32>().map_err(|_| usage_error())?;
    if pid == 0 {
        return Err(usage_error());
    }
    Ok(pid)
}

struct LaunchArguments {
    bytes: Vec<u8>,
    lengths: Vec<usize>,
}

impl LaunchArguments {
    fn iter(&self) -> impl Iterator<Item = &OsStr> {
        use std::os::unix::ffi::OsStrExt;
        self.lengths
            .iter()
            .scan(self.bytes.as_slice(), |remaining, &len| {
                let (word, rest) = remaining.split_at_checked(len)?;
                *remaining = rest;
                Some(OsStr::from_bytes(word))
            })
    }
}

struct LaunchWords<'a, R> {
    admission: &'a R,
    arguments: LaunchArguments,
}

impl<'a, R: crate::allocation::Reservations> LaunchWords<'a, R> {
    fn new(admission: &'a R, capacity: usize) -> io::Result<Self> {
        let lengths = crate::allocation::with_capacity_in(admission, capacity)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        Ok(Self {
            admission,
            arguments: LaunchArguments {
                lengths,
                bytes: Vec::new(),
            },
        })
    }

    fn header(
        &mut self,
        token: &[u8; TOKEN_LEN],
        identity_map: LaunchIdentityMap,
    ) -> io::Result<()> {
        self.word(STAGE2_ARG)?;
        let mut hex = [0; TOKEN_LEN * 2];
        for (slot, digit) in hex.iter_mut().zip(token_digits(token)) {
            *slot = digit as u8;
        }
        self.word(std::str::from_utf8(&hex).map_err(|_| io::ErrorKind::InvalidData)?)?;
        for id in [
            identity_map.inside.uid,
            identity_map.inside.gid,
            identity_map.outside.uid,
            identity_map.outside.gid,
        ] {
            self.number(id)?;
        }
        Ok(())
    }

    fn word(&mut self, value: impl AsRef<OsStr>) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let bytes = value.as_ref().as_bytes();
        crate::allocation::extend_from_slice_in(self.admission, &mut self.arguments.bytes, bytes)
            .and_then(|()| {
                crate::allocation::push_in(self.admission, &mut self.arguments.lengths, bytes.len())
            })
            .map_err(|_| io::ErrorKind::OutOfMemory.into())
    }

    fn number(&mut self, value: impl std::fmt::Display) -> io::Result<()> {
        let mut digits = [0; 20];
        self.word(
            crate::allocation::format_into(&mut digits, format_args!("{value}"))
                .map_err(|_| io::ErrorKind::InvalidData)?,
        )
    }

    fn presence(&mut self, field: &str, present: bool) -> io::Result<()> {
        self.word(field)?;
        self.word(if present { "present" } else { "absent" })
    }
}

struct Stage2Invocation<'a> {
    entry: &'a str,
    environment: &'a [(OsString, OsString)],
    arguments: &'a [OsString],
}

fn stage2_launch_arguments(
    admission: &impl crate::allocation::Reservations,
    token: &[u8; TOKEN_LEN],
    identity_map: LaunchIdentityMap,
    invocation: Stage2Invocation<'_>,
    mounts: Stage2MountBinding<'_>,
    resources: Stage2ResourceBinding<'_>,
) -> io::Result<LaunchArguments> {
    let Stage2Invocation {
        entry,
        environment,
        arguments,
    } = invocation;
    // Up to 47 fixed words including both optional paths and DRM.
    let capacity = 47usize
        .saturating_add(environment.len().saturating_mul(2))
        .saturating_add(mounts.filesystems.len().saturating_mul(2))
        .saturating_add(mounts.security_keys.len().saturating_mul(2))
        .saturating_add(arguments.len());
    let mut out = LaunchWords::new(admission, capacity)?;
    out.header(token, identity_map)?;
    out.word(STAGE2_LAUNCH_ARG)?;
    out.word(entry)?;
    out.presence(STAGE2_RESOLV_CONF_ARG, mounts.resolv_conf)?;
    for value in [
        STAGE2_MACHINE_ID_ARG,
        mounts.machine_id,
        STAGE2_TIMEZONE_ARG,
        mounts.timezone.unwrap_or(NO_TIMEZONE),
    ] {
        out.word(value)?;
    }
    out.presence(
        STAGE2_FIREFOX_AUTOTEST_POLICY_ARG,
        mounts.firefox_autotest_policy,
    )?;
    out.presence(
        STAGE2_FIREFOX_SECCOMP_PROBE_ARG,
        mounts.firefox_seccomp_probe,
    )?;
    out.word(STAGE2_APPLICATION_FILTER_ARG)?;
    out.word(mounts.application_filter.wire())?;
    out.presence(STAGE2_FETCH_SOCKET_ARG, mounts.fetch_socket)?;
    out.presence(STAGE2_RUNTIME_ALIASES_ARG, mounts.runtime_aliases)?;
    out.presence(
        STAGE2_LOADER_LIBRARY_PATH_ARG,
        mounts.loader_library_path.is_some(),
    )?;
    if let Some(value) = mounts.loader_library_path {
        out.word(value)?;
    }
    out.presence(STAGE2_TERMINAL_ARG, mounts.terminal)?;
    out.presence(
        STAGE2_WORKING_DIRECTORY_ARG,
        mounts.working_directory.is_some(),
    )?;
    if let Some(path) = mounts.working_directory {
        out.word(path)?;
    }
    out.word(STAGE2_ENVIRONMENT_ARG)?;
    out.number(environment.len())?;
    for (key, value) in environment {
        out.word(key)?;
        out.word(value)?;
    }
    out.word(STAGE2_FILESYSTEMS_ARG)?;
    out.number(mounts.filesystems.len())?;
    for grant in mounts.filesystems {
        out.word(&grant.target)?;
        out.word(match (grant.read_only, grant.source_kind) {
            (true, FilesystemSourceKind::Directory) => "ro-dir",
            (false, FilesystemSourceKind::Directory) => "rw-dir",
            (true, FilesystemSourceKind::File) => "ro-file",
            (false, FilesystemSourceKind::File) => "rw-file",
        })?;
    }
    out.word(STAGE2_RESOURCES_ARG)?;
    out.number(resources.limits.memory_high_bytes)?;
    out.number(resources.limits.memory_max_bytes)?;
    out.number(resources.limits.pids_max)?;
    out.number(resources.limits.cpu_quota_usec)?;
    out.number(resources.limits.cpu_period_usec)?;
    out.word(resources.membership)?;
    if let Some(view) = mounts.render {
        if let Some(slot) = &view.slot {
            out.word("--render-node")?;
            out.word(&view.device)?;
            out.word(slot)?;
        } else {
            out.word("--web-render-node")?;
            out.word(&view.device)?;
        }
    }
    for key in mounts.security_keys {
        out.word("--security-key")?;
        out.number(key.index)?;
    }
    out.word(STAGE2_ARGUMENTS_ARG)?;
    for argument in arguments {
        out.word(argument)?;
    }
    Ok(out.arguments)
}

fn parse_count(value: Option<OsString>, name: &str) -> io::Result<usize> {
    value
        .ok_or_else(usage_error)?
        .to_str()
        .ok_or_else(usage_error)?
        .parse()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid stage-2 {name}: {e}"),
            )
        })
}

fn usage_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "bare td-jail accepts only --probe-transition, --probe-kill-reaps, --probe-resource-caps NAME, --probe-process-token NAME TOKEN, --probe-application-filter NAME FILTER, --probe-firefox-support, --probe-firefox-gl, --probe-firefox-network, --probe-firefox-soak, --probe-firefox-seccomp-audit PID, --probe-firefox-download, or --probe-firefox-input arm|focus|menu|final|clipboard-refocus-arm|clipboard-refocus|clipboard|download|file-chooser|file-chooser-focus|file-chooser-result; installed applications are selected by argv[0]",
    )
}

fn current_identity() -> io::Result<Identity> {
    let status = fs::read_to_string("/proc/self/status")?;
    Ok(Identity {
        uid: effective_id(&status, "Uid:")?,
        gid: effective_id(&status, "Gid:")?,
    })
}

fn capability_row(status: &str, key: &str) -> io::Result<u64> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .ok_or_else(|| io::Error::other(format!("/proc/self/status has no {key} row")))?
        .trim();
    u64::from_str_radix(value, 16)
        .map_err(|e| io::Error::other(format!("invalid /proc/self/status {key}: {e}")))
}

fn effective_id(status: &str, key: &str) -> io::Result<u32> {
    let fields = status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .ok_or_else(|| io::Error::other(format!("/proc/self/status has no {key} row")))?;
    fields
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| io::Error::other(format!("/proc/self/status {key} has no effective id")))?
        .parse()
        .map_err(|e| io::Error::other(format!("invalid /proc/self/status {key}: {e}")))
}

fn decimal_status_row(status: &str, key: &str) -> io::Result<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .ok_or_else(|| io::Error::other(format!("/proc/self/status has no {key} row")))?
        .trim()
        .parse::<u32>()
        .map_err(|e| io::Error::other(format!("invalid /proc/self/status {key}: {e}")))
}

fn install_identity_maps(inside: Identity, outside: Identity) -> io::Result<()> {
    fs::write("/proc/self/setgroups", "deny\n")?;
    fs::write(
        "/proc/self/uid_map",
        format!("{} {} 1\n", inside.uid, outside.uid),
    )?;
    fs::write(
        "/proc/self/gid_map",
        format!("{} {} 1\n", inside.gid, outside.gid),
    )?;
    require_single_map("/proc/self/uid_map", inside.uid, Some(outside.uid))?;
    require_single_map("/proc/self/gid_map", inside.gid, Some(outside.gid))
}

fn install_launch_identity_maps(
    inside: Identity,
    outside: Identity,
    host_mode: bool,
) -> io::Result<()> {
    let result = (|| {
        install_identity_maps(inside, outside)?;
        if current_identity()? != inside {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "application identity map did not produce the configured inside identity",
            ));
        }
        Ok(())
    })();
    result.map_err(|error| {
        if host_mode {
            io::Error::new(
                error.kind(),
                format!("host mode requires user-namespace identity mapping: {error}"),
            )
        } else {
            error
        }
    })
}

fn require_single_map(path: &str, inside: u32, outside: Option<u32>) -> io::Result<()> {
    let text = fs::read_to_string(path)?;
    validate_single_map(path, &text, inside, outside)
}

fn validate_single_map(
    path: &str,
    text: &str,
    inside: u32,
    outside: Option<u32>,
) -> io::Result<()> {
    let mut rows = text.lines().filter(|line| !line.trim().is_empty());
    let row = rows
        .next()
        .ok_or_else(|| io::Error::other(format!("{path} is empty after write")))?;
    if rows.next().is_some() {
        return Err(io::Error::other(format!(
            "{path} contains more than the one identity mapping td-jail wrote"
        )));
    }
    let values = row
        .split_whitespace()
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io::Error::other(format!("invalid {path} readback: {e}")))?;
    let valid = values.len() == 3
        && values.first() == Some(&inside)
        && values.get(2) == Some(&1)
        && outside.is_none_or(|expected| values.get(1) == Some(&expected));
    if !valid {
        return Err(io::Error::other(format!(
            "{path} readback does not match the identity map td-jail wrote"
        )));
    }
    Ok(())
}

fn random_token() -> io::Result<[u8; TOKEN_LEN]> {
    let mut token = [0_u8; TOKEN_LEN];
    fs::File::open("/dev/urandom")?.read_exact(&mut token)?;
    Ok(token)
}

/// A name for one launch of one application.
///
/// applications/bus.md's instance name identifies a LAUNCH, not an application: two windows of
/// the same program are two instances, and the broker refuses a name that is
/// already registered. So it carries a random suffix rather than the pid — a
/// pid is unique among live processes and is reissued, which is the property
/// this module spends its time not relying on elsewhere.
///
/// The proof token is deliberately not reused here. That token is a one-shot
/// secret that authenticates stage 2 through the pipe; an instance name is an
/// identifier, compared by the broker and echoed back in its refusals — the
/// duplicate-registration error quotes it. Nothing today puts an instance name
/// on the wire to another peer, but a name goes where names go, and a secret
/// spent as one stops being a secret at whichever of those places comes first.
fn instance_name(application: &str) -> io::Result<String> {
    let mut suffix = [0_u8; INSTANCE_SUFFIX_LEN];
    fs::File::open("/dev/urandom")?.read_exact(&mut suffix)?;
    let mut name = String::with_capacity(application.len() + 1 + suffix.len() * 2);
    name.push_str(application);
    name.push('-');
    for byte in suffix {
        name.push(encode_nibble(byte >> 4));
        name.push(encode_nibble(byte & 0x0f));
    }
    Ok(name)
}

fn encode_token(token: &[u8; TOKEN_LEN]) -> String {
    let mut encoded = String::with_capacity(TOKEN_LEN * 2);
    encoded.extend(token_digits(token));
    encoded
}

fn token_digits(token: &[u8; TOKEN_LEN]) -> impl Iterator<Item = char> + '_ {
    token
        .iter()
        .flat_map(|byte| [encode_nibble(byte >> 4), encode_nibble(byte & 0x0f)])
}

fn encode_nibble(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        _ => char::from(b'a' + nibble - 10),
    }
}

fn decode_token(encoded: &OsString) -> io::Result<[u8; TOKEN_LEN]> {
    let bytes = encoded
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "stage-2 token is not UTF-8"))?
        .as_bytes();
    if bytes.len() != TOKEN_LEN * 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stage-2 token has the wrong length",
        ));
    }
    let mut token = [0_u8; TOKEN_LEN];
    for (index, slot) in token.iter_mut().enumerate() {
        let offset = index * 2;
        let high = decode_nibble(bytes.get(offset).copied())?;
        let low = decode_nibble(bytes.get(offset + 1).copied())?;
        *slot = (high << 4) | low;
    }
    Ok(token)
}

fn decode_nibble(byte: Option<u8>) -> io::Result<u8> {
    match byte {
        Some(value @ b'0'..=b'9') => Ok(value - b'0'),
        Some(value @ b'a'..=b'f') => Ok(value - b'a' + 10),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stage-2 token is not lowercase hexadecimal",
        )),
    }
}

fn tokens_equal(left: &[u8; TOKEN_LEN], right: &[u8; TOKEN_LEN]) -> bool {
    left.iter()
        .zip(right)
        .fold(0_u8, |different, (a, b)| different | (a ^ b))
        == 0
}

fn cstring(value: &str) -> io::Result<CString> {
    CString::new(value).map_err(|_| io::Error::other(format!("path contains NUL: {value:?}")))
}

fn close_inherited_descriptors(preserve: &[u32]) -> io::Result<()> {
    let mut descriptors = Vec::new();
    for entry in fs::read_dir("/proc/self/fd")? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("/proc/self/fd contained a non-UTF-8 descriptor name"))?;
        let descriptor = name.parse::<u32>().map_err(|e| {
            io::Error::other(format!(
                "/proc/self/fd contained nonnumeric entry {name:?}: {e}"
            ))
        })?;
        if descriptor > 2 && !preserve.contains(&descriptor) {
            descriptors.push(descriptor);
        }
    }
    descriptors.sort_unstable();
    descriptors.dedup();
    for descriptor in descriptors {
        if let Err(error) = sys::close(descriptor) {
            if error.raw_os_error() != Some(9) {
                return Err(io::Error::other(format!(
                    "close inherited descriptor {descriptor}: {error}"
                )));
            }
        }
    }
    Ok(())
}

fn install_test_leak_if_requested() -> io::Result<Option<u32>> {
    let Some(value) = std::env::var_os(TEST_LEAK_ENV) else {
        return Ok(None);
    };
    if value != "1" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{TEST_LEAK_ENV} must be 1 when present"),
        ));
    }
    let raw = fs::File::open("/proc/self/status")?.into_raw_fd();
    let descriptor = u32::try_from(raw)
        .map_err(|e| io::Error::other(format!("test leak descriptor is invalid: {e}")))?;
    if descriptor <= 2 || fs::symlink_metadata(format!("/proc/self/fd/{descriptor}")).is_err() {
        return Err(io::Error::other(
            "test leak did not create a live descriptor above stderr",
        ));
    }
    Ok(Some(descriptor))
}

fn require_descriptor_closed(descriptor: u32) -> io::Result<()> {
    match fs::symlink_metadata(format!("/proc/self/fd/{descriptor}")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::other(format!(
            "descriptor closure sweep left test descriptor {descriptor} open"
        ))),
    }
}

fn require_only_stdio_descriptors() -> io::Result<()> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir("/proc/self/fd")? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("stage-2 descriptor name is not UTF-8"))?;
        let descriptor = name.parse::<u32>().map_err(|e| {
            io::Error::other(format!("stage-2 descriptor name {name:?} is invalid: {e}"))
        })?;
        if descriptor > 2 {
            candidates.push(descriptor);
        }
    }
    for descriptor in candidates {
        match fs::symlink_metadata(format!("/proc/self/fd/{descriptor}")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("stage 2 inherited descriptor {descriptor} above stderr"),
                ));
            }
        }
    }
    Ok(())
}

fn create_dir(path: &str, mode: u32) -> io::Result<()> {
    fs::create_dir(path)
        .map_err(|error| io::Error::new(error.kind(), format!("create {path}: {error}")))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("set mode {mode:#o} on {path}: {error}"),
        )
    })
}

fn mount_tmpfs(path: &str, flags: usize, data: &str) -> io::Result<()> {
    let tmpfs = cstring("tmpfs")?;
    let target = cstring(path)?;
    let data = cstring(data)?;
    sys::mount(Some(&tmpfs), &target, Some(&tmpfs), flags, Some(&data))
        .map_err(|e| io::Error::other(format!("mount tmpfs at {path}: {e}")))
}

fn mount_bind_read_only(source: &str, target: &str) -> io::Result<()> {
    mount_bind(Path::new(source), target)?;
    remount_read_only(target, sys::MS_BIND | sys::MS_NOSUID | sys::MS_NOEXEC)
}

fn require_kvm_node(
    admission: &impl crate::allocation::Reservations,
    node: &fs::Metadata,
    uid: u32,
) -> io::Result<()> {
    if !node.file_type().is_char_device()
        || node.rdev() != KVM_RDEV
        || (node.uid(), node.gid(), node.mode() & 0o7777) != (uid, uid, 0o600)
        || node.nlink() != 1
    {
        return Err(crate::error_in(
            admission,
            io::ErrorKind::InvalidData,
            format_args!("sandbox KVM node has the wrong type, identity or permissions"),
        ));
    }
    Ok(())
}

fn mount_sandbox_kvm(
    admission: &impl crate::allocation::Reservations,
    source: &Path,
    uid: u32,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let pinned = OpenOptions::new()
        .read(true)
        .custom_flags(authority::O_PATH | crate::workload_accounts::O_NOFOLLOW)
        .open(source)?;
    let expected = pinned.metadata()?;
    require_kvm_node(admission, &expected, uid)?;
    let source = source.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let target = crate::text_in(admission, format_args!("{NEW_ROOT}{KVM_DEVICE}"))?;
    fs::File::create_new(&target)?;
    mount_bind_read_only(source, &target)?;
    let actual = fs::symlink_metadata(&target)?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(crate::error_in(
            admission,
            io::ErrorKind::InvalidData,
            format_args!("sandbox KVM bind changed identity"),
        ));
    }
    Ok(())
}

fn mount_application_tree(source: &Path, target: &str) -> io::Result<()> {
    mount_bind(source, target)?;
    remount_read_only(target, sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV)
}

fn mount_private_bind(source: &Path, target: &str, read_only: bool) -> io::Result<()> {
    mount_bind(source, target)?;
    let target_c = cstring(target)?;
    let mut flags =
        sys::MS_REMOUNT | sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;
    if read_only {
        flags |= sys::MS_RDONLY;
    }
    sys::mount(None, &target_c, None, flags, None)
        .map_err(|e| io::Error::other(format!("remount {target} as a private bind: {e}")))
}

fn mount_bind(source: &Path, target: &str) -> io::Result<()> {
    let source = source.to_str().ok_or_else(|| {
        io::Error::other(format!("mount source is not UTF-8: {}", source.display()))
    })?;
    let source_c = cstring(source)?;
    let target_c = cstring(target)?;
    sys::mount(Some(&source_c), &target_c, None, sys::MS_BIND, None)
        .map_err(|e| io::Error::other(format!("bind {source} at {target}: {e}")))
}

fn mount_bind_kind(
    source: &Path,
    target: &Path,
    source_kind: FilesystemSourceKind,
    label: &str,
) -> io::Result<()> {
    let source_text = source.to_str().ok_or_else(|| {
        io::Error::other(format!("{label} source is not UTF-8: {}", source.display()))
    })?;
    let target_text = target.to_str().ok_or_else(|| {
        io::Error::other(format!("{label} target is not UTF-8: {}", target.display()))
    })?;
    let flags = sys::MS_BIND
        | if source_kind == FilesystemSourceKind::Directory {
            sys::MS_REC
        } else {
            0
        };
    sys::mount(
        Some(&cstring(source_text)?),
        &cstring(target_text)?,
        None,
        flags,
        None,
    )
    .map_err(|error| {
        io::Error::other(format!(
            "bind {label} {} at {}: {error}",
            source.display(),
            target.display()
        ))
    })
}

fn mount_filesystem_grant(grant: &FilesystemGrant) -> io::Result<()> {
    mount_grant(grant, false)
}

/// A grant bound at its target, noexec unless `executable`.
fn mount_grant(grant: &FilesystemGrant, executable: bool) -> io::Result<()> {
    authority::validate_filesystem_target(&grant.target)?;
    require_filesystem_source_identity(grant)?;
    let target = prepare_filesystem_target(&grant.target, grant.source_kind)?;
    mount_grant_at(grant, executable, target).map(drop)
}

fn mount_grant_at(
    grant: &FilesystemGrant,
    executable: bool,
    target: PathBuf,
) -> io::Result<Stage2Filesystem> {
    mount_bind_kind(
        &grant.source,
        &target,
        grant.source_kind,
        "filesystem grant",
    )?;
    apply_grant_mount_policy(&target, grant.read_only, executable)?;
    let target_metadata = fs::symlink_metadata(&target)?;
    if target_metadata.dev() != grant.source_device
        || target_metadata.ino() != grant.source_inode
        || (target_metadata.file_type().is_dir()
            != (grant.source_kind == FilesystemSourceKind::Directory))
        || (target_metadata.file_type().is_file()
            != (grant.source_kind == FilesystemSourceKind::File))
        || (grant.source_kind == FilesystemSourceKind::File && target_metadata.nlink() != 1)
    {
        return Err(io::Error::other(format!(
            "filesystem grant target {} does not retain the authenticated source identity",
            grant.target.display()
        )));
    }
    require_filesystem_source_identity(grant)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_bind_source(&mountinfo, &grant.source, &target)?;
    let mounted = Stage2Filesystem {
        target,
        read_only: grant.read_only,
        source_kind: grant.source_kind,
    };
    require_tree_mount_policy(&mountinfo, &mounted, executable)?;
    Ok(mounted)
}

fn require_filesystem_source_identity(grant: &FilesystemGrant) -> io::Result<()> {
    let metadata = fs::symlink_metadata(&grant.source)?;
    let kind_matches = match grant.source_kind {
        FilesystemSourceKind::Directory => metadata.file_type().is_dir(),
        FilesystemSourceKind::File => metadata.file_type().is_file(),
    };
    if !kind_matches
        || metadata.dev() != grant.source_device
        || metadata.ino() != grant.source_inode
        || (grant.source_kind == FilesystemSourceKind::File && metadata.nlink() != 1)
    {
        return Err(io::Error::other(format!(
            "filesystem grant source {} changed after authority resolution",
            grant.source.display()
        )));
    }
    Ok(())
}

fn prepare_filesystem_target(
    target: &Path,
    source_kind: FilesystemSourceKind,
) -> io::Result<PathBuf> {
    let relative = target
        .strip_prefix("/")
        .map_err(|_| io::Error::other("filesystem target is not absolute"))?;
    let mut current = PathBuf::from(NEW_ROOT);
    let components = relative.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let final_component = index + 1 == components.len();
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                let expected_directory =
                    !final_component || source_kind == FilesystemSourceKind::Directory;
                if (expected_directory && !metadata.file_type().is_dir())
                    || (!expected_directory && !metadata.file_type().is_file())
                {
                    return Err(io::Error::other(format!(
                        "filesystem grant target component {} has the wrong type",
                        current.display()
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if final_component && source_kind == FilesystemSourceKind::File {
                    drop(
                        OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&current)?,
                    );
                } else {
                    create_dir(
                        current.to_str().ok_or_else(|| {
                            io::Error::other("filesystem target component is not UTF-8")
                        })?,
                        if final_component { 0o700 } else { 0o755 },
                    )?;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(current)
}

#[derive(Clone, Debug)]
struct MountPolicyRow {
    mountpoint: PathBuf,
    read_only: bool,
    options: BTreeSet<String>,
}

fn grant_mount_rows(mountinfo: &str, target: &Path) -> io::Result<Vec<MountPolicyRow>> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for line in mountinfo.lines() {
        let left = line
            .split_once(" - ")
            .ok_or_else(|| io::Error::other("mountinfo row has no separator"))?
            .0;
        let mut fields = left.split_whitespace();
        let mountpoint = fields
            .nth(4)
            .ok_or_else(|| io::Error::other("mountinfo row has no mount point"))?;
        let options = fields
            .next()
            .ok_or_else(|| io::Error::other("mountinfo row has no mount options"))?
            .split(',')
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        let mountpoint = decode_mountinfo_path(mountpoint)?;
        if !path_is_same_or_child(&mountpoint, target) {
            continue;
        }
        if !seen.insert(mountpoint.clone()) {
            return Err(io::Error::other(format!(
                "mountinfo repeats filesystem grant mountpoint {}",
                mountpoint.display()
            )));
        }
        rows.push(MountPolicyRow {
            read_only: options.contains("ro"),
            mountpoint,
            options,
        });
    }
    if !seen.contains(target) {
        return Err(io::Error::other(format!(
            "mountinfo contains no filesystem grant target {}",
            target.display()
        )));
    }
    Ok(rows)
}

fn sort_grant_mount_rows(rows: &mut [MountPolicyRow]) {
    rows.sort_by(|left, right| {
        right
            .mountpoint
            .components()
            .count()
            .cmp(&left.mountpoint.components().count())
            .then_with(|| right.mountpoint.cmp(&left.mountpoint))
    });
}

fn apply_grant_mount_policy(target: &Path, read_only: bool, executable: bool) -> io::Result<()> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    let mut rows = grant_mount_rows(&mountinfo, target)?;
    sort_grant_mount_rows(&mut rows);
    for row in rows {
        let path = row.mountpoint.to_str().ok_or_else(|| {
            io::Error::other(format!(
                "filesystem grant mountpoint is not UTF-8: {}",
                row.mountpoint.display()
            ))
        })?;
        let target_c = cstring(path)?;
        // A flag the host set stays set: a user namespace cannot clear it.
        let flags = grant_mount_policy_flags(
            read_only || row.read_only,
            executable && !row.options.contains("noexec"),
        );
        sys::mount(None, &target_c, None, flags, None).map_err(|error| {
            io::Error::other(format!(
                "apply filesystem grant policy at {}: {error}",
                row.mountpoint.display()
            ))
        })?;
    }
    Ok(())
}

fn grant_mount_policy_flags(read_only: bool, executable: bool) -> usize {
    let mut flags = sys::MS_REMOUNT | sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV;
    if !executable {
        flags |= sys::MS_NOEXEC;
    }
    if read_only {
        flags |= sys::MS_RDONLY;
    }
    flags
}

fn require_grant_mount_policy(mountinfo: &str, filesystem: &Stage2Filesystem) -> io::Result<()> {
    require_tree_mount_policy(mountinfo, filesystem, false)
}

/// Every mount at and below a grant's target is nosuid and nodev, and
/// noexec unless it is `executable`, where the target itself must not be;
/// read-only throughout for a read-only grant, and writable at its target
/// otherwise.
fn require_tree_mount_policy(
    mountinfo: &str,
    filesystem: &Stage2Filesystem,
    executable: bool,
) -> io::Result<()> {
    let rows = grant_mount_rows(mountinfo, &filesystem.target)?;
    let required: &[&str] = if executable {
        &["nosuid", "nodev"]
    } else {
        &["nosuid", "nodev", "noexec"]
    };
    for row in rows {
        if executable && row.mountpoint == filesystem.target && row.options.contains("noexec") {
            return Err(io::Error::other(format!(
                "executable grant target {} is noexec",
                row.mountpoint.display()
            )));
        }
        for required in required {
            if !row.options.contains(*required) {
                return Err(io::Error::other(format!(
                    "filesystem grant mount {} lacks {required}",
                    row.mountpoint.display()
                )));
            }
        }
        if filesystem.read_only && !row.options.contains("ro") {
            return Err(io::Error::other(format!(
                "read-only filesystem grant has writable mount {}",
                row.mountpoint.display()
            )));
        }
        if !filesystem.read_only
            && row.mountpoint == filesystem.target
            && !row.options.contains("rw")
        {
            return Err(io::Error::other(format!(
                "read-write filesystem grant target {} is not writable",
                row.mountpoint.display()
            )));
        }
    }
    Ok(())
}

fn require_writable_file(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .map(drop)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "open read-write filesystem grant {} for writing: {error}",
                    path.display()
                ),
            )
        })
}

fn remount_read_only(path: &str, flags: usize) -> io::Result<()> {
    let target = cstring(path)?;
    sys::mount(
        None,
        &target,
        None,
        sys::MS_REMOUNT | sys::MS_RDONLY | flags,
        None,
    )
    .map_err(|e| io::Error::other(format!("remount {path} read-only: {e}")))
}

/// The runtime's own `/etc` entries a kind admits, by its `selection`.
fn selected_runtime_etc(
    runtime_files: &Path,
    selection: &RuntimeEtc,
) -> io::Result<Vec<RuntimeEtcEntry>> {
    validate_runtime_etc_allowlist(selection)?;
    let allowlist = selection.allowlist;
    let root = runtime_files.join("etc");
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(io::Error::other(format!(
                "runtime configuration root {} is not a direct directory",
                root.display()
            )));
        }
    }

    let mut selected = Vec::new();
    for name in allowlist {
        let source = root.join(name);
        let metadata = match fs::symlink_metadata(&source) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(metadata) => metadata,
        };
        let source_kind = if metadata.file_type().is_dir() {
            FilesystemSourceKind::Directory
        } else if metadata.file_type().is_file() {
            FilesystemSourceKind::File
        } else {
            return Err(io::Error::other(format!(
                "runtime configuration {} is not a direct file or directory",
                source.display()
            )));
        };
        selected.push(RuntimeEtcEntry {
            name,
            source,
            source_kind,
            source_device: metadata.dev(),
            source_inode: metadata.ino(),
        });
    }
    Ok(selected)
}

fn validate_runtime_etc_allowlist(selection: &RuntimeEtc) -> io::Result<()> {
    let mut previous = None;
    for name in selection.allowlist {
        if name.is_empty()
            || name.contains('/')
            || previous.is_some_and(|prior: &str| prior >= *name)
            || selection.owned.contains(name)
        {
            return Err(io::Error::other(
                "runtime configuration allowlist is not sorted, unique and disjoint",
            ));
        }
        previous = Some(name);
    }
    Ok(())
}

fn require_runtime_etc_source_identity(entry: &RuntimeEtcEntry) -> io::Result<()> {
    let metadata = fs::symlink_metadata(&entry.source)?;
    let kind_matches = match entry.source_kind {
        FilesystemSourceKind::Directory => metadata.file_type().is_dir(),
        FilesystemSourceKind::File => metadata.file_type().is_file(),
    };
    if !kind_matches
        || metadata.dev() != entry.source_device
        || metadata.ino() != entry.source_inode
    {
        return Err(io::Error::other(format!(
            "runtime configuration {} changed after selection",
            entry.source.display()
        )));
    }
    Ok(())
}

fn create_file(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("create jail file {}: {error}", path.display()),
            )
        })?;
    file.write_all(contents)?;
    drop(file);
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn read_bounded_text(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut text = String::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut text)?;
    if u64::try_from(text.len()).map_or(true, |length| length > max_bytes) {
        return Err(io::Error::other(format!(
            "text file {} exceeds {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(text)
}

fn inherited_hostname() -> io::Result<String> {
    let text = read_bounded_text(Path::new("/proc/sys/kernel/hostname"), 65)?;
    let hostname = text.strip_suffix('\n').unwrap_or(&text);
    if hostname.is_empty()
        || hostname.len() > 64
        || !hostname
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return Err(io::Error::other(
            "inherited UTS hostname is not a canonical ASCII hostname",
        ));
    }
    Ok(hostname.to_string())
}

fn passwd(identity: Identity) -> String {
    format!(
        "root:x:0:0:root:/root:/usr/bin/false\n\
td:x:{}:{}:td:/home/td:/usr/bin/false\n\
nobody:x:65534:65534:nobody:/:/usr/bin/false\n",
        identity.uid, identity.gid
    )
}

fn group(identity: Identity) -> String {
    format!(
        "root:x:0:\n\
td:x:{}:\n\
nobody:x:65534:\n",
        identity.gid
    )
}

fn hosts(hostname: &str) -> String {
    format!("127.0.0.1 localhost {hostname}\n::1 localhost ip6-localhost ip6-loopback {hostname}\n")
}

fn require_resolved_file_identity(file: &ResolvedFile, label: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(&file.path)?;
    if !metadata.file_type().is_file()
        || metadata.dev() != file.device
        || metadata.ino() != file.inode
        || metadata.len() != file.size
    {
        return Err(io::Error::other(format!(
            "{label} {} changed after authority resolution",
            file.path.display()
        )));
    }
    Ok(())
}

fn mount_runtime_etc_entry(entry: &RuntimeEtcEntry, etc: &Path) -> io::Result<()> {
    require_runtime_etc_source_identity(entry)?;
    let target = etc.join(entry.name);
    match entry.source_kind {
        FilesystemSourceKind::Directory => {
            create_dir(
                target
                    .to_str()
                    .ok_or_else(|| io::Error::other("runtime etc target is not UTF-8"))?,
                0o555,
            )?;
        }
        FilesystemSourceKind::File => create_file(&target, b"", 0o444)?,
    }
    mount_bind_kind(
        &entry.source,
        &target,
        entry.source_kind,
        "runtime configuration",
    )?;
    apply_grant_mount_policy(&target, true, false)?;
    let target_metadata = fs::symlink_metadata(&target)?;
    if entry.source_device != target_metadata.dev()
        || entry.source_inode != target_metadata.ino()
        || (target_metadata.file_type().is_dir()
            != (entry.source_kind == FilesystemSourceKind::Directory))
        || (target_metadata.file_type().is_file()
            != (entry.source_kind == FilesystemSourceKind::File))
    {
        return Err(io::Error::other(format!(
            "runtime configuration bind {} changed identity",
            entry.name
        )));
    }
    require_runtime_etc_source_identity(entry)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_bind_source(&mountinfo, &entry.source, &target)?;
    require_grant_mount_policy(
        &mountinfo,
        &Stage2Filesystem {
            target,
            read_only: true,
            source_kind: entry.source_kind,
        },
    )
}

fn mount_resolved_file(file: &ResolvedFile, target: &Path, label: &str) -> io::Result<()> {
    require_resolved_file_identity(file, label)?;
    create_file(target, b"", 0o444)?;
    mount_private_bind(
        &file.path,
        target
            .to_str()
            .ok_or_else(|| io::Error::other("resolved file target is not UTF-8"))?,
        true,
    )?;
    let metadata = fs::symlink_metadata(target)?;
    if !metadata.file_type().is_file()
        || metadata.dev() != file.device
        || metadata.ino() != file.inode
        || metadata.len() != file.size
    {
        return Err(io::Error::other(format!(
            "{label} bind {} changed identity",
            target.display()
        )));
    }
    require_resolved_file_identity(file, label)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_bind_source(&mountinfo, &file.path, target)?;
    require_mount(
        &mountinfo,
        target
            .to_str()
            .ok_or_else(|| io::Error::other("resolved file target is not UTF-8"))?,
        None,
        &["ro", "nosuid", "nodev", "noexec"],
        &["rw"],
    )
}

fn mount_resolved_executable(file: &ResolvedFile, target: &Path, label: &str) -> io::Result<()> {
    require_resolved_file_identity(file, label)?;
    create_file(target, b"", 0o555)?;
    let target_text = target
        .to_str()
        .ok_or_else(|| io::Error::other("resolved executable target is not UTF-8"))?;
    mount_bind(&file.path, target_text)?;
    remount_read_only(target_text, sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV)?;
    let metadata = fs::symlink_metadata(target)?;
    if !metadata.file_type().is_file()
        || metadata.dev() != file.device
        || metadata.ino() != file.inode
        || metadata.len() != file.size
        || metadata.mode() & 0o7777 != 0o555
    {
        return Err(io::Error::other(format!(
            "{label} bind {} changed identity or mode",
            target.display()
        )));
    }
    require_resolved_file_identity(file, label)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_bind_source(&mountinfo, &file.path, target)?;
    require_mount(
        &mountinfo,
        target_text,
        None,
        &["ro", "nosuid", "nodev"],
        &["rw", "noexec"],
    )
}

fn prepare_etc(application: &LaunchPlan) -> io::Result<()> {
    let etc = PathBuf::from(format!("{NEW_ROOT}/etc"));
    let identity = Identity {
        uid: application.inside_uid,
        gid: application.inside_gid,
    };
    let etc_text = etc
        .to_str()
        .ok_or_else(|| io::Error::other("jail etc path is not UTF-8"))?;
    mount_tmpfs(
        etc_text,
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        &format!("mode=0755,size={ETC_SIZE_BYTES}"),
    )?;
    let hostname = inherited_hostname()?;
    for (name, contents) in [
        ("passwd", passwd(identity)),
        ("group", group(identity)),
        ("nsswitch.conf", NSSWITCH_CONF.to_string()),
        ("machine-id", application.state.machine_id.clone()),
        ("hostname", format!("{hostname}\n")),
        ("hosts", hosts(&hostname)),
    ] {
        create_file(&etc.join(name), contents.as_bytes(), 0o444)?;
    }
    create_dir(&format!("{etc_text}/ssl"), 0o555)?;
    create_dir(&format!("{etc_text}/ssl/certs"), 0o555)?;
    mount_resolved_file(
        &application.ca_bundle,
        &etc.join("ssl/certs/ca-certificates.crt"),
        "application CA bundle",
    )?;
    if let Some(resolver) = &application.resolv_conf {
        mount_resolved_file(
            resolver,
            &etc.join("resolv.conf"),
            "application resolver configuration",
        )?;
    }
    // glibc reads `/etc/localtime` when `TZ` is unset, so the bind IS the
    // mechanism: no environment entry, no per-application spec row, and
    // nothing an application has to be told. Absent when the launch carries no
    // zone, which leaves glibc on its own built-in UTC.
    if let Some(timezone) = &application.timezone {
        mount_resolved_file(
            &timezone.file,
            &etc.join("localtime"),
            "application timezone",
        )?;
    }
    // One description, at the path the forwarded `TERMINFO` names: the
    // application learns about the terminal it holds and no other.
    if let Some(terminfo) = &application.terminfo {
        let relative = authority::terminfo_entry_relative(&terminfo.name)?;
        create_dir(&format!("{etc_text}/terminfo"), 0o555)?;
        let entry = etc.join("terminfo").join(&relative);
        let letter = entry
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| io::Error::other("terminal description path has no letter"))?;
        create_dir(letter, 0o555)?;
        mount_resolved_file(&terminfo.file, &entry, "terminal description")?;
    }
    if let Some(firefox) = &application.firefox_autotest_policy {
        create_dir(&format!("{etc_text}/firefox"), 0o555)?;
        create_dir(&format!("{etc_text}/firefox/policies"), 0o555)?;
        mount_resolved_file(
            &firefox.policy,
            &etc.join("firefox/policies/policies.json"),
            "Firefox autotest policy",
        )?;
        mount_resolved_file(
            &firefox.ca,
            &etc.join("firefox/policies/td-firefox-autotest-ca.pem"),
            "Firefox autotest CA",
        )?;
    }
    for entry in selected_runtime_etc(&application.runtime_files, &APPLICATION_RUNTIME_ETC)? {
        mount_runtime_etc_entry(&entry, &etc)?;
    }
    remount_read_only(etc_text, sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC)
}

/// The fresh `/dev`, its devpts and `/dev/shm`, and `/tmp` and `/var/tmp`,
/// under the new root every plan shares; returns `/dev`'s path, which the
/// plan remounts read-only last. The scratch trees are noexec unless
/// `executable_scratch`, the workspace kind's, whose worktrees are
/// executable anyway.
fn prepare_base_mounts(
    identity: Identity,
    devices: Devices<'_>,
    executable_scratch: bool,
    scratch: ScratchMounts,
) -> io::Result<String> {
    let dev = format!("{NEW_ROOT}/dev");
    mount_tmpfs(&dev, sys::MS_NOSUID | sys::MS_NOEXEC, "mode=0755")?;
    create_dir(&format!("{dev}/pts"), 0o755)?;
    create_dir(&format!("{dev}/shm"), 0o1777)?;
    if devices.render.is_some() {
        let mut storage = [0; 128];
        create_dir(drm_path(&mut storage, format_args!("{dev}/dri"))?, 0o755)?;
    }
    for (name, _, _) in device_nodes(devices) {
        let target = format!("{dev}/{name}");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        mount_bind_read_only(&format!("/dev/{name}"), &target)?;
    }

    if scratch != ScratchMounts::Workspace {
        mount_tmpfs(
            &format!("{dev}/shm"),
            sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
            "mode=1777,size=536870912",
        )?;
    }
    let devpts = cstring("devpts")?;
    let pts = cstring(&format!("{dev}/pts"))?;
    let pts_data = cstring(&format!(
        "newinstance,ptmxmode=0666,mode=0620,gid={}",
        identity.gid
    ))?;
    sys::mount(
        Some(&devpts),
        &pts,
        Some(&devpts),
        sys::MS_NOSUID | sys::MS_NOEXEC,
        Some(&pts_data),
    )
    .map_err(|e| io::Error::other(format!("mount fresh devpts: {e}")))?;

    symlink("pts/ptmx", format!("{dev}/ptmx"))?;
    symlink("/proc/self/fd", format!("{dev}/fd"))?;
    symlink("/proc/self/fd/0", format!("{dev}/stdin"))?;
    symlink("/proc/self/fd/1", format!("{dev}/stdout"))?;
    symlink("/proc/self/fd/2", format!("{dev}/stderr"))?;

    if scratch == ScratchMounts::Ephemeral {
        let scratch = if executable_scratch {
            sys::MS_NOSUID | sys::MS_NODEV
        } else {
            sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC
        };
        mount_tmpfs(
            &format!("{NEW_ROOT}/tmp"),
            scratch,
            "mode=1777,size=268435456",
        )?;
        mount_tmpfs(
            &format!("{NEW_ROOT}/var/tmp"),
            scratch,
            "mode=1777,size=268435456",
        )?;
    }
    Ok(dev)
}

fn drm_path<'a>(bytes: &'a mut [u8], args: std::fmt::Arguments<'_>) -> io::Result<&'a str> {
    crate::allocation::format_into(bytes, args).map_err(|_| io::ErrorKind::InvalidData.into())
}

struct RenderBind {
    node: crate::render_node::RenderNode,
    view: RenderView,
}

impl RenderBind {
    fn acquire(admission: &impl crate::allocation::Reservations) -> io::Result<Self> {
        let node = crate::render_node::selected(crate::permissions::TD_COMPOSITOR_UID)
            .ok_or_else(|| io::Error::other("no eligible amdgpu render node"))?;
        let mut path = [0; 64];
        let device = node
            .path(&mut path)
            .and_then(|value| value.strip_prefix("/dev/"))
            .ok_or(io::ErrorKind::InvalidData)?;
        let slot = node
            .pci()
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(io::ErrorKind::InvalidData)?;
        let view = RenderView::copy_in(admission, device, slot)?;
        if view.minor != node.minor() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let bind = Self { node, view };
        let meta = bind.check_node("")?;
        require_render_owner(meta.uid(), meta.gid())?;
        Ok(bind)
    }

    fn check_node(&self, prefix: &str) -> io::Result<fs::Metadata> {
        let mut path = [0; 128];
        let meta = fs::symlink_metadata(drm_path(
            &mut path,
            format_args!("{prefix}/dev/{}", self.view.device),
        )?)?;
        if !self.node.matches(&meta) || meta.mode() & 0o7777 != 0o660 {
            return Err(io::Error::other("render node changed identity or mode"));
        }
        Ok(meta)
    }
}

// Only the initial user namespace can see the host uid and group.
fn require_render_owner(uid: u32, gid: u32) -> io::Result<()> {
    if uid != 0 || gid != crate::workload_accounts::RENDER_GID {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

// A comparison value, never authority. All three paths are checked anew
// for launch. Re-publishing the same two commits is harmless.
fn render_snapshot<'a>(
    storage: &'a mut [u8],
    node: &fs::Metadata,
    platform: &Path,
    driver: &Path,
) -> io::Result<&'a str> {
    fn commit(files: &Path) -> io::Result<&str> {
        files
            .parent()
            .filter(|_| files.file_name() == Some(OsStr::new(crate::flathub_app::FILES)))
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .filter(|s| crate::flathub_app::valid_hex64(s))
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
    drm_path(
        storage,
        format_args!(
            "{:016x}{:016x}{:016x}{}{}",
            node.dev(),
            node.ino(),
            node.rdev(),
            commit(platform)?,
            commit(driver)?
        ),
    )
}

fn require_render_match(probe: Option<&OsStr>, current: Option<&str>) -> io::Result<()> {
    if probe != current.map(OsStr::new) {
        return Err(io::Error::other(
            "Firefox graphics changed during launch, retry",
        ));
    }
    Ok(())
}

pub fn probe_firefox_gl(admission: &impl crate::allocation::Reservations) -> io::Result<()> {
    authority::require_firefox_probe()?;
    let render = RenderBind::acquire(admission)?;
    let (platform, driver) = crate::flathub::probe_firefox_gl()?;
    let node = render.check_node("")?;
    require_render_owner(node.uid(), node.gid())?;
    let mut storage = [0; crate::workload_accounts::RENDER_PROBE_BYTES];
    let snapshot = render_snapshot(&mut storage, &node, &platform.files, &driver.files)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(snapshot.as_bytes())?;
    stdout.flush()
}

#[derive(Debug, Eq, PartialEq)]
struct RenderView {
    device: String,
    minor: u32,
    /// Only the Firefox GL driver needs a synthetic PCI view.
    slot: Option<String>,
}

#[derive(Clone, Copy)]
enum SysfsStep<'a> {
    Mount(&'a Path),
    Sources(&'a Path, &'a str),
    Verify(&'a str),
}

fn require_drm_dir(path: &str, names: &[&str]) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other("invalid DRM view directory"));
    }
    require_mode(path, 0o755)?;
    require_names(path, names)
}

const PCI_ATTRIBUTES: &[&str] = &[
    "vendor",
    "device",
    "class",
    "revision",
    "subsystem_vendor",
    "subsystem_device",
    "uevent",
];
const DRM_ATTRIBUTES: &[&str] = &["dev", "uevent"];

// Every planned leaf must already have passed require_mount exactly once.
// No other mount, including one on a parent directory, may remain.
fn require_device_mount_counts(info: &str, render: bool, gl: bool, keys: usize) -> io::Result<()> {
    let mut sys = 0usize;
    let mut dri = 0usize;
    for line in info.lines() {
        let field = line
            .split_ascii_whitespace()
            .nth(4)
            .ok_or(io::ErrorKind::InvalidData)?;
        let path = Path::new(field);
        if path.starts_with("/sys") {
            sys += 1;
        } else if path.starts_with("/dev/dri") {
            dri += 1;
        }
    }
    let attributes = if gl {
        PCI_ATTRIBUTES.len() + DRM_ATTRIBUTES.len()
    } else {
        0
    };
    if sys != keys.saturating_add(attributes) || dri != usize::from(render) {
        return Err(io::Error::other("unexpected sysfs or DRM mount"));
    }
    Ok(())
}

fn pci_source(path: &Path, suffix: &str) -> bool {
    let Some(parents) = path
        .to_str()
        .and_then(|value| value.strip_prefix("/devices/"))
        .and_then(|value| value.strip_suffix(suffix))
        .and_then(|value| value.strip_suffix('/'))
    else {
        return false;
    };
    let mut components = parents.split('/');
    let Some(bridge) = components.next().and_then(|name| name.strip_prefix("pci")) else {
        return false;
    };
    let Some((domain, bus)) = bridge.split_once(':') else {
        return false;
    };
    domain.len() == 4
        && bus.len() == 2
        && domain
            .bytes()
            .chain(bus.bytes())
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && components.all(crate::render_node::pci_slot)
}

impl RenderView {
    fn copy_in(
        admission: &impl crate::allocation::Reservations,
        device: &str,
        slot: &str,
    ) -> io::Result<Self> {
        Self::parse(
            crate::allocation::string_in(admission, device)
                .map_err(|_| io::ErrorKind::OutOfMemory)?,
            crate::allocation::string_in(admission, slot)
                .map_err(|_| io::ErrorKind::OutOfMemory)?,
        )
    }

    fn require_shared_devices(&self, devices: &Path, keys: &[PathBuf]) -> io::Result<()> {
        let metadata = fs::symlink_metadata(devices)?;
        if !metadata.is_dir() || metadata.mode() & 0o7777 != 0o755 {
            return Err(io::Error::other("invalid shared devices directory"));
        }
        for entry in fs::read_dir(devices)? {
            let name = entry?.file_name();
            if name == self.slot.as_deref().ok_or_else(usage_error)? {
                continue;
            }
            if !keys.iter().any(|key| {
                key.strip_prefix("/sys/devices")
                    .is_ok_and(|rest| rest.starts_with(Path::new(&name)))
            }) {
                return Err(io::Error::other("unplanned sysfs device"));
            }
        }
        Ok(())
    }

    fn parse(device: String, slot: String) -> io::Result<Self> {
        if !crate::render_node::pci_slot(&slot) {
            return Err(usage_error());
        }
        let mut view = Self::native(device)?;
        view.slot = Some(slot);
        Ok(view)
    }

    fn native(device: String) -> io::Result<Self> {
        let minor = device
            .strip_prefix("dri/")
            .and_then(crate::render_node::render_minor)
            .ok_or_else(usage_error)?;
        Ok(Self {
            device,
            minor,
            slot: None,
        })
    }

    fn leaf(&self) -> io::Result<&str> {
        self.device.strip_prefix("dri/").ok_or_else(usage_error)
    }

    // Only the PCI leaf is reconstructed. Its host ancestors may also
    // contain unrelated hardware, including the security-key view.
    fn sysfs(&self, prefix: &str, keys: bool, step: SysfsStep<'_>) -> io::Result<()> {
        let slot = self.slot.as_deref().ok_or_else(usage_error)?;
        let leaf = self.leaf()?;
        let mut number = [0; 20];
        let number = drm_path(&mut number, format_args!("226:{}", self.minor))?;
        let mut pci = [0; 64];
        let pci = drm_path(&mut pci, format_args!("/sys/devices/{slot}"))?;
        let mut drm = [0; 80];
        let drm = drm_path(&mut drm, format_args!("{pci}/drm"))?;
        let mut render = [0; 96];
        let render = drm_path(&mut render, format_args!("{drm}/{leaf}"))?;
        let mut target = [0; 256];
        let mut directory = |name: &str, children: &[&str], shared: bool| -> io::Result<()> {
            let path = drm_path(&mut target, format_args!("{prefix}{name}"))?;
            match step {
                SysfsStep::Mount(_) if !shared => create_dir(path, 0o755),
                SysfsStep::Mount(_) => fs::set_permissions(path, fs::Permissions::from_mode(0o755)),
                SysfsStep::Verify(_) if name != "/sys/devices" || !keys => {
                    require_drm_dir(path, children)
                }
                _ => Ok(()),
            }
        };
        let sys: &[&str] = if keys {
            &["bus", "class", "dev", "devices"]
        } else {
            &["bus", "dev", "devices"]
        };
        directory("/sys", sys, keys)?;
        directory("/sys/bus", &["pci"], keys)?;
        directory("/sys/bus/pci", &["devices"], false)?;
        directory("/sys/bus/pci/devices", &[slot], false)?;
        directory("/sys/dev", &["char"], false)?;
        directory("/sys/dev/char", &[number], false)?;
        directory("/sys/devices", &[slot], keys)?;
        directory(
            pci,
            &[
                "drm",
                "subsystem",
                "vendor",
                "device",
                "class",
                "revision",
                "subsystem_vendor",
                "subsystem_device",
                "uevent",
            ],
            false,
        )?;
        directory(drm, &[leaf], false)?;
        directory(render, &["dev", "uevent", "device"], false)?;

        for (parent, name, destination) in [
            ("/sys/bus/pci/devices", slot, pci),
            ("/sys/dev/char", number, render),
            (pci, "subsystem", "/sys/bus/pci"),
            (render, "device", pci),
        ] {
            let path = drm_path(&mut target, format_args!("{prefix}{parent}/{name}"))?;
            match step {
                SysfsStep::Mount(_) => symlink(destination, path)?,
                SysfsStep::Verify(_) if fs::read_link(path)?.as_os_str() != destination => {
                    return Err(io::Error::other("DRM discovery link mismatch"));
                }
                _ => {}
            }
        }
        let mut physical = None;
        for (dir, attributes) in [(pci, PCI_ATTRIBUTES), (render, DRM_ATTRIBUTES)] {
            for name in attributes {
                let path = drm_path(&mut target, format_args!("{prefix}{dir}/{name}"))?;
                let tail = dir.strip_prefix(pci).ok_or(io::ErrorKind::InvalidData)?;
                match step {
                    SysfsStep::Mount(base) | SysfsStep::Sources(base, _) => {
                        let base = base.to_str().ok_or(io::ErrorKind::InvalidData)?;
                        let mut source = [0; 4096];
                        let source =
                            Path::new(drm_path(&mut source, format_args!("{base}{tail}/{name}"))?);
                        if let SysfsStep::Sources(_, info) = step {
                            require_bind_source(info, source, Path::new(path))?;
                        } else {
                            if !fs::symlink_metadata(source)?.is_file() {
                                return Err(io::Error::other("invalid DRM attribute"));
                            }
                            fs::File::create_new(path)?;
                            mount_private_bind(source, path, true)?;
                        }
                    }
                    SysfsStep::Verify(info) => {
                        if !fs::symlink_metadata(path)?.is_file() {
                            return Err(io::Error::other("DRM attribute type mismatch"));
                        }
                        require_mount(
                            info,
                            path,
                            Some("sysfs"),
                            &["ro", "nosuid", "nodev", "noexec"],
                            &["rw"],
                        )?;
                        let mut source = mount_identity_for_path(info, Path::new(path))?;
                        let mut suffix = [0; 128];
                        let suffix = drm_path(&mut suffix, format_args!("{slot}{tail}/{name}"))?;
                        if !pci_source(&source.root, suffix) {
                            return Err(io::Error::other("wrong DRM attribute source"));
                        }
                        // All attributes must come from one PCI directory.
                        source.root.pop();
                        if dir == render {
                            source.root.pop();
                            source.root.pop();
                        }
                        if physical
                            .as_ref()
                            .is_some_and(|expected| expected != &source)
                        {
                            return Err(io::Error::other("mixed DRM attribute sources"));
                        }
                        physical = Some(source);
                    }
                }
            }
        }
        Ok(())
    }
}

// Stage 1 holds the actual hidraw files for the lifetime of the instance.
struct SecurityKey {
    index: u8,
    node: fs::File,
    sysfs: fs::File,
    syspath: PathBuf,
}

impl SecurityKey {
    fn acquire(
        admission: &impl crate::allocation::Reservations,
        plan: &LaunchPlan,
    ) -> io::Result<Vec<Self>> {
        if plan.host_mode
            || plan.outside_uid != plan.outside_gid
            || !crate::workload_accounts::browser_keys(&plan.name, plan.outside_uid)
            || !matches!(
                (
                    plan.name.as_str(),
                    plan.entry.as_str(),
                    plan.application_filter
                ),
                (
                    "firefox",
                    "/app/bin/firefox",
                    authority::ApplicationFilter::Standard
                ) | ("web", "/app/bin/td-web", authority::ApplicationFilter::Web)
            )
        {
            return Ok(Vec::new());
        }
        Self::available(admission, Self::open)
    }

    fn available(
        admission: &impl crate::allocation::Reservations,
        mut open: impl FnMut(u8) -> io::Result<Option<Self>>,
    ) -> io::Result<Vec<Self>> {
        let mut keys = Vec::new();
        for index in 0..=u8::MAX {
            if let Some(key) = open(index)? {
                crate::allocation::push_in(admission, &mut keys, key)
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
            }
        }
        Ok(keys)
    }

    fn open(index: u8) -> io::Result<Option<Self>> {
        let Some((node, sysfs, syspath)) = crate::security_key::open(index)? else {
            return Ok(None);
        };
        let meta = node.metadata()?;
        if meta.gid() != crate::hid_descriptor::BROWSER_KEY_GROUP || meta.mode() & 0o7777 != 0o660 {
            return Ok(None);
        }
        Ok(Some(Self {
            index,
            node,
            sysfs,
            syspath,
        }))
    }

    fn mount(&self, admission: &impl crate::allocation::Reservations) -> io::Result<()> {
        let name = crate::text_in(admission, format_args!("hidraw{}", self.index))?;
        let node = crate::text_in(admission, format_args!("{NEW_ROOT}/dev/{name}"))?;
        fs::File::create_new(&node)?;
        // Bind through this namespace's devtmpfs and sysfs mounts. A proc
        // descriptor link may still refer to the original mount namespace.
        mount_bind_read_only(
            &crate::text_in(admission, format_args!("/dev/{name}"))?,
            &node,
        )?;
        Self::require_pinned_bind(&self.node, &node)?;
        let syspath = self
            .syspath
            .to_str()
            .ok_or_else(|| io::Error::other("invalid HID sysfs path"))?;
        let leaf = crate::text_in(admission, format_args!("{NEW_ROOT}{syspath}"))?;
        fs::create_dir_all(&leaf)?;
        let class = crate::text_in(admission, format_args!("{NEW_ROOT}/sys/class/hidraw"))?;
        fs::create_dir_all(&class)?;
        fs::create_dir_all(crate::text_in(
            admission,
            format_args!("{NEW_ROOT}/sys/bus"),
        )?)?;
        symlink(
            syspath,
            crate::text_in(admission, format_args!("{class}/{name}"))?,
        )?;
        mount_private_bind(&self.syspath, &leaf, true)?;
        Self::require_pinned_bind(&self.sysfs, &leaf)
    }

    fn require_pinned_bind(pinned: &fs::File, target: &str) -> io::Result<()> {
        let expected = pinned.metadata()?;
        let actual = fs::symlink_metadata(target)?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
            return Err(io::Error::other("security key bind changed identity"));
        }
        Ok(())
    }
}

fn prepare_mount_plan(
    admission: &impl crate::allocation::Reservations,
    identity: Identity,
    executable: &Path,
    application: Option<&LaunchPlan>,
    security_keys: &[SecurityKey],
    render: Option<&RenderBind>,
) -> io::Result<()> {
    let root = cstring("/")?;
    sys::mount(None, &root, None, sys::MS_REC | sys::MS_PRIVATE, None)
        .map_err(|e| io::Error::other(format!("make mount tree private: {e}")))?;

    mount_tmpfs(
        SCRATCH_ROOT,
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        "mode=0700",
    )?;
    create_dir(NEW_ROOT, 0o755)?;
    mount_tmpfs(NEW_ROOT, sys::MS_NOSUID | sys::MS_NODEV, "mode=0755")?;

    for (path, mode) in [
        (format!("{NEW_ROOT}/dev"), 0o755),
        (format!("{NEW_ROOT}/proc"), 0o555),
        (format!("{NEW_ROOT}/tmp"), 0o1777),
        (format!("{NEW_ROOT}/var"), 0o755),
        (PUT_OLD.to_string(), 0o700),
    ] {
        create_dir(&path, mode)?;
    }
    create_dir(&format!("{NEW_ROOT}/var/tmp"), 0o1777)?;

    if application.is_some() {
        for (path, mode) in [
            (format!("{NEW_ROOT}/app"), 0o555),
            (format!("{NEW_ROOT}/etc"), 0o755),
            (format!("{NEW_ROOT}/usr"), 0o555),
            (format!("{NEW_ROOT}/run"), 0o755),
            (format!("{NEW_ROOT}/home"), 0o755),
        ] {
            create_dir(&path, mode)?;
        }
    }

    let terminal = application.is_some_and(|plan| plan.terminal);
    if render.is_some_and(|bind| bind.view.slot.is_some())
        != application.is_some_and(|plan| plan.gl.is_some())
        || (render.is_some_and(|bind| bind.view.slot.is_none())
            && !application.is_some_and(|plan| plan.web_render))
    {
        return Err(io::Error::other(
            "render node and driver must be held together",
        ));
    }
    if let Some(bind) = render {
        bind.check_node("")?;
    }
    let devices = Devices {
        terminal,
        render: render.map(|bind| &bind.view),
    };
    let dev = prepare_base_mounts(identity, devices, false, ScratchMounts::Ephemeral)?;
    for key in security_keys {
        key.mount(admission)?;
    }
    if let Some(bind) = render {
        bind.check_node(NEW_ROOT)?;
    }
    if let Some(bind) = render.filter(|b| b.view.slot.is_some()) {
        bind.view.sysfs(
            NEW_ROOT,
            !security_keys.is_empty(),
            SysfsStep::Mount(bind.node.pci()),
        )?;
    }
    if let Some(application) = application {
        if let Some(probe) = &application.firefox_seccomp_probe {
            create_dir(&format!("{NEW_ROOT}/opt"), 0o555)?;
            mount_resolved_executable(
                probe,
                Path::new(&format!("{NEW_ROOT}{}", seccomp::FIREFOX_PROBE_PATH)),
                "Firefox outer-filter probe",
            )?;
        }
        let run = format!("{NEW_ROOT}/run");
        mount_tmpfs(
            &run,
            sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
            "mode=0755,size=67108864",
        )?;
        create_dir(&format!("{run}/user"), 0o755)?;
        let user_runtime = format!("{run}/user/{}", identity.uid);
        create_dir(&user_runtime, 0o700)?;
        let application_runtime = format!("{user_runtime}/{}", crate::authority::RUNTIME_ROOT_NAME);
        create_dir(&application_runtime, 0o700)?;
        let wayland = format!("{user_runtime}/wayland-0");
        let listener = UnixListener::bind(&wayland)
            .map_err(|e| io::Error::other(format!("create Wayland bind target: {e}")))?;
        drop(listener);
        // A bind target must exist, and the kernel's graft check only refuses
        // mounting a directory over a non-directory and the reverse — a regular
        // file would do. A socket is used because it says what the path IS to
        // anyone reading the jail's runtime directory, and because the roster
        // check below is an exact set that a stray empty file would satisfy
        // just as well while meaning nothing. Binding a listener and dropping
        // it is simply how one makes a socket inode; it never accepts, and what
        // survives the drop is the inode.
        let bus = format!("{user_runtime}/bus");
        let listener = UnixListener::bind(&bus)
            .map_err(|e| io::Error::other(format!("create session bus bind target: {e}")))?;
        drop(listener);
        // The fetch service's directory, not its socket inode, for Pulse's
        // reason: the supervised service replaces its socket on a restart,
        // and a jail bound to the directory connects to the new one.
        let fetch = match &application.fetch_runtime {
            Some(source) => {
                let target = format!("{user_runtime}/{}", crate::authority::FETCH_RUNTIME_NAME);
                create_dir(&target, 0o700)?;
                Some((source.clone(), target))
            }
            None => None,
        };
        let pulse = pulse_mount_plan(application.pulse_runtime.as_deref());
        if let Some(pulse) = &pulse {
            create_dir(&format!("{run}/flatpak"), 0o755)?;
            create_dir(&format!("{run}/flatpak/pulse"), 0o755)?;
            create_dir(&pulse.runtime_target, 0o755)?;
            symlink("server/native", format!("{run}/flatpak/pulse/native"))?;
            fs::write(
                &pulse.config_target,
                crate::permissions::APPLICATION_PULSE_CONFIG,
            )?;
            fs::set_permissions(&pulse.config_target, fs::Permissions::from_mode(0o444))?;
            // The tmpfs is made by the mapped application identity, so 0444
            // alone is not immutable. Make the highest private ancestor a
            // read-only mountpoint before adding the server child mount. That
            // prevents replacing either `flatpak` or `pulse`; binding after
            // the child mount would need a recursive bind to preserve it.
            let flatpak_directory = format!("{run}/flatpak");
            mount_private_bind(Path::new(&flatpak_directory), &flatpak_directory, true)?;
        }

        create_dir(&format!("{NEW_ROOT}/home/td"), 0o700)?;
        mount_application_tree(&application.package_files, &format!("{NEW_ROOT}/app"))?;
        mount_runtime_tree(
            &application.runtime_files,
            application_runtime_aliases(application.runtime_aliases),
        )?;
        prepare_etc(application)?;
        if let Some(gl) = &application.gl {
            mount_gl(admission, &gl.files)?;
        }
        mount_private_bind(
            &application.state.home,
            &format!("{NEW_ROOT}/home/td"),
            false,
        )?;
        for (source, target) in [
            (&application.state.config, ".config"),
            (&application.state.cache, ".cache"),
            (&application.state.data, ".local/share"),
            (&application.state.local_state, ".local/state"),
        ] {
            mount_private_bind(source, &format!("{NEW_ROOT}/home/td/{target}"), false)?;
        }
        mount_private_bind(&application.state.runtime, &application_runtime, false)?;
        mount_private_bind(&application.wayland_socket, &wayland, true)?;
        // Read-only like the Wayland socket. It does not cost the app anything:
        // `unix_find_other` asks for `MAY_WRITE` on the path, but `sb_permission`
        // returns `EROFS` only for regular files, directories and symlinks on a
        // read-only SUPERBLOCK, and `MNT_READONLY` is a vfsmount flag that
        // `inode_permission` never consults — it is enforced by
        // `mnt_want_write()` on the write paths. So `connect(2)` works, and
        // `SCM_RIGHTS` is socket-layer and untouched by mount flags.
        //
        // chmod/chown take a mount write reference too. The broker owns the
        // host inode at UID 992, outside this application's map, so the bind's
        // read-only flag is defence in depth for those operations. Unlink is
        // governed by the private tmpfs parent, but the path is a mountpoint
        // (EBUSY) and the app has no CAP_SYS_ADMIN to unmount it.
        mount_private_bind(&application.bus_socket, &bus, true)?;
        // Read-only for the bus's reason: the grant is connect(2), not chmod
        // of the host's socket inode.
        if let Some((source, target)) = &fetch {
            mount_private_bind(source, target, true)?;
        }
        if let Some(pulse) = &pulse {
            mount_private_bind(pulse.source, &pulse.runtime_target, true)?;
        }
        for filesystem in &application.filesystems {
            mount_filesystem_grant(filesystem)?;
        }
        let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
        if let Some(bind) = render.filter(|b| b.view.slot.is_some()) {
            bind.view.sysfs(
                NEW_ROOT,
                !security_keys.is_empty(),
                SysfsStep::Sources(bind.node.pci(), &mountinfo),
            )?;
        }
        if let Some(gl) = &application.gl {
            let target = crate::text_in(
                admission,
                format_args!("{NEW_ROOT}{}", crate::flathub_app::GL_DEFAULT),
            )?;
            require_bind_source(&mountinfo, &gl.files, Path::new(&target))?;
        }
        let mut mounted = vec![
            (application.package_files.clone(), format!("{NEW_ROOT}/app")),
            (application.runtime_files.clone(), format!("{NEW_ROOT}/usr")),
            (
                application.state.home.clone(),
                format!("{NEW_ROOT}/home/td"),
            ),
            (
                application.state.config.clone(),
                format!("{NEW_ROOT}/home/td/.config"),
            ),
            (
                application.state.cache.clone(),
                format!("{NEW_ROOT}/home/td/.cache"),
            ),
            (
                application.state.data.clone(),
                format!("{NEW_ROOT}/home/td/.local/share"),
            ),
            (
                application.state.local_state.clone(),
                format!("{NEW_ROOT}/home/td/.local/state"),
            ),
            (application.state.runtime.clone(), application_runtime),
            (application.wayland_socket.clone(), wayland),
            (application.bus_socket.clone(), bus),
        ];
        if let Some((source, target)) = fetch {
            mounted.push((source, target));
        }
        if let Some(probe) = &application.firefox_seccomp_probe {
            mounted.push((
                probe.path.clone(),
                format!("{NEW_ROOT}{}", seccomp::FIREFOX_PROBE_PATH),
            ));
        }
        if let Some(pulse) = pulse {
            mounted.push((pulse.source.to_path_buf(), pulse.runtime_target));
            let path = format!("{NEW_ROOT}/run/flatpak");
            mounted.push((PathBuf::from(&path), path));
        }
        for (source, target) in mounted {
            require_bind_source(&mountinfo, &source, Path::new(&target))?;
        }
    }
    if application.is_none() {
        mount_reaper_probe(executable)?;
    }
    remount_read_only(&dev, sys::MS_NOSUID | sys::MS_NOEXEC)
}

#[derive(Debug, Eq, PartialEq)]
struct PulseMountPlan<'a> {
    source: &'a Path,
    runtime_target: String,
    config_target: String,
}

fn pulse_mount_plan(source: Option<&Path>) -> Option<PulseMountPlan<'_>> {
    source.map(|source| PulseMountPlan {
        source,
        runtime_target: format!("{NEW_ROOT}/run/flatpak/pulse/server"),
        config_target: format!(
            "{NEW_ROOT}{}",
            crate::permissions::APPLICATION_PULSE_CONFIG_PATH
        ),
    })
}

fn pulse_socket_mode(pulse: bool, host_mode: bool) -> Option<u32> {
    (pulse && !host_mode).then_some(crate::permissions::TD_AUDIO_SOCKET_MODE)
}

/// The aliases an application's runtime takes: [`RUNTIME_ALIASES`] for a
/// dynamic runtime, none for a static or empty one.
fn application_runtime_aliases(dynamic: bool) -> &'static [(&'static str, &'static str)] {
    if dynamic {
        RUNTIME_ALIASES
    } else {
        &[]
    }
}

/// A runtime's tree at `/usr`, read-only but executable, and the given
/// aliases into it at the new root.
fn mount_runtime_tree(files: &Path, aliases: &[(&str, &str)]) -> io::Result<()> {
    mount_application_tree(files, &format!("{NEW_ROOT}{RUNTIME_ROOT}"))?;
    install_runtime_aliases(aliases)
}

/// The Platform is foreign. Follow no link in it to choose a mount point.
fn gl_anchor(admission: &impl crate::allocation::Reservations, root: &str) -> io::Result<String> {
    let path = crate::text_in(
        admission,
        format_args!("{}{}", root, crate::flathub_app::GL_ROOT),
    )?;
    for end in path
        .match_indices('/')
        .map(|(i, _)| i)
        .filter(|i| *i > root.len())
        .chain(std::iter::once(path.len()))
    {
        let prefix = path
            .get(..end)
            .ok_or_else(|| io::Error::other("invalid GL mount point"))?;
        if !fs::symlink_metadata(prefix)?.is_dir() {
            return Err(io::Error::other("indirect GL mount point"));
        }
    }
    Ok(path)
}

/// The link walk proves every required entry exists. Reject extra names
/// at the root and inside each synthetic directory.
fn gl_directory(path: &str, parent: Option<&str>) -> io::Result<()> {
    require_mode(path, 0o755)?;
    for entry in fs::read_dir(path)? {
        let name = entry?.file_name();
        let allowed = parent.is_none() && name == "default"
            || crate::flathub_app::GL_MERGE_DIRS.iter().any(|dir| {
                match (parent, dir.split_once('/')) {
                    (None, Some((first, _))) => name == first,
                    (None, None) => name == *dir,
                    (Some(dir), Some((first, last))) => dir == first && name == last,
                    _ => false,
                }
            });
        if !allowed {
            return Err(io::Error::other("unexpected GL overlay entry"));
        }
    }
    Ok(())
}

fn gl_links(
    admission: &impl crate::allocation::Reservations,
    root: &str,
    create: bool,
) -> io::Result<()> {
    use crate::flathub_app::{GL_DEFAULT, GL_MERGE_DIRS};
    if !create {
        gl_directory(root, None)?;
        let bind = crate::text_in(admission, format_args!("{}/default", root))?;
        if !fs::symlink_metadata(&bind)?.is_dir() {
            return Err(io::Error::other("wrong GL bind type"));
        }
        require_mode(&bind, 0o755)?;
    }
    for dir in GL_MERGE_DIRS {
        let link = crate::text_in(admission, format_args!("{}/{dir}", root))?;
        let target = crate::text_in(admission, format_args!("{GL_DEFAULT}/{dir}"))?;
        if let Some((name, _)) = dir.split_once('/') {
            let parent = crate::text_in(admission, format_args!("{}/{name}", root))?;
            if create && !Path::new(&parent).try_exists()? {
                create_dir(&parent, 0o755)?;
            }
            if !fs::symlink_metadata(&parent)?.is_dir() {
                return Err(io::Error::other("indirect GL merge directory"));
            }
            if !create {
                gl_directory(&parent, Some(name))?;
            }
        }
        if create {
            symlink(&target, &link)?;
        } else if fs::read_link(&link)? != Path::new(&target) {
            return Err(io::Error::other("wrong GL merge link"));
        }
    }
    Ok(())
}

fn mount_gl(admission: &impl crate::allocation::Reservations, files: &Path) -> io::Result<()> {
    let root = gl_anchor(admission, NEW_ROOT)?;
    let target = crate::text_in(
        admission,
        format_args!("{NEW_ROOT}{}", crate::flathub_app::GL_DEFAULT),
    )?;
    let flags = sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;
    mount_tmpfs(&root, flags, "mode=0755,size=64k,nr_inodes=32")?;
    create_dir(&target, 0o755)?;
    gl_links(admission, &root, true)?;
    mount_application_tree(files, &target)?;
    remount_read_only(&root, flags)
}

fn require_gl_mounts(mountinfo: &str, enabled: bool) -> io::Result<()> {
    use crate::flathub_app::{GL_DEFAULT, GL_ROOT};
    for target in mountinfo
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
    {
        if Path::new(target).starts_with(GL_ROOT)
            && (!enabled || !matches!(target, GL_ROOT | GL_DEFAULT))
        {
            return Err(io::Error::other("unexpected GL mount"));
        }
    }
    if enabled {
        require_mount(
            mountinfo,
            GL_ROOT,
            Some("tmpfs"),
            &["ro", "nosuid", "nodev", "noexec"],
            &["rw"],
        )?;
        require_mount_super_option(mountinfo, GL_ROOT, "size=64k")?;
        require_mount(
            mountinfo,
            GL_DEFAULT,
            None,
            &["ro", "nosuid", "nodev"],
            &["rw", "noexec"],
        )?;
    }
    Ok(())
}

fn install_runtime_aliases(aliases: &[(&str, &str)]) -> io::Result<()> {
    for (name, target) in aliases {
        symlink(target, format!("{NEW_ROOT}/{name}"))?;
    }
    Ok(())
}

fn mount_reaper_probe(executable: &Path) -> io::Result<()> {
    let target = format!("{NEW_ROOT}{REAPER_PROBE_PATH}");
    if fs::symlink_metadata(&target).is_ok() {
        return Err(io::Error::other("fresh reaper-probe path already exists"));
    }
    drop(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?,
    );
    mount_bind(executable, &target)?;
    remount_read_only(&target, sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV)?;
    let metadata = fs::metadata(&target)?;
    if !metadata.file_type().is_file() || metadata.mode() & 0o111 == 0 {
        return Err(io::Error::other(
            "reaper-probe mount is not an executable regular file",
        ));
    }
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_bind_source(&mountinfo, executable, Path::new(&target))
}

fn last_capability() -> io::Result<u32> {
    let last = fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse::<u32>()
        .map_err(|e| io::Error::other(format!("invalid kernel cap_last_cap: {e}")))?;
    if last > MAX_CAPABILITY {
        return Err(io::Error::other(format!(
            "kernel capability {last} exceeds td-jail's 64-bit capability ABI"
        )));
    }
    Ok(last)
}

fn require_ambient(last: u32, expected: u64) -> io::Result<()> {
    for capability in 0..=last {
        let mask = 1_u64 << capability;
        if sys::ambient_capability(capability)? != (expected & mask != 0) {
            return Err(io::Error::other(format!(
                "ambient capability {capability} did not match the compiled set"
            )));
        }
    }
    Ok(())
}

fn require_empty_bounding(last: u32) -> io::Result<()> {
    for capability in 0..=last {
        if sys::bounding_capability(capability)? {
            return Err(io::Error::other(format!(
                "bounding capability {capability} survived the stage-1 drop"
            )));
        }
    }
    Ok(())
}

fn require_capability_rows(
    status: &str,
    sets: sys::CapabilitySets,
    ambient: u64,
    bounding: u64,
) -> io::Result<()> {
    for (key, expected) in [
        ("CapEff:", sets.effective),
        ("CapPrm:", sets.permitted),
        ("CapInh:", sets.inheritable),
        ("CapAmb:", ambient),
        ("CapBnd:", bounding),
    ] {
        if capability_row(status, key)? != expected {
            return Err(io::Error::other(format!(
                "/proc capability row {key} did not match its syscall readback"
            )));
        }
    }
    Ok(())
}

fn prepare_capability_bridge() -> io::Result<()> {
    let last = last_capability()?;
    let current = sys::capabilities()?;
    let required = SYS_ADMIN_MASK | SETPCAP_MASK;
    if current.effective & required != required || current.permitted & required != required {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "new user namespace did not grant CAP_SYS_ADMIN and CAP_SETPCAP",
        ));
    }

    sys::clear_ambient_capabilities()?;
    require_ambient(last, 0)?;
    let bridge = sys::CapabilitySets {
        effective: current.effective,
        permitted: current.permitted,
        inheritable: SYS_ADMIN_MASK,
    };
    sys::set_capabilities(bridge)?;
    if sys::capabilities()? != bridge {
        return Err(io::Error::other(
            "capset did not install the exact stage-1 inheritable bridge",
        ));
    }
    sys::raise_ambient_sys_admin()?;
    require_ambient(last, SYS_ADMIN_MASK)?;

    for capability in 0..=last {
        sys::drop_bounding_capability(capability)?;
        if sys::bounding_capability(capability)? {
            return Err(io::Error::other(format!(
                "bounding capability {capability} survived its drop"
            )));
        }
    }
    require_empty_bounding(last)?;
    let status = fs::read_to_string("/proc/self/status")?;
    require_capability_rows(&status, bridge, SYS_ADMIN_MASK, 0)
}

fn require_stage2_capabilities() -> io::Result<()> {
    let expected = sys::CapabilitySets {
        effective: SYS_ADMIN_MASK,
        permitted: SYS_ADMIN_MASK,
        inheritable: SYS_ADMIN_MASK,
    };
    let actual = sys::capabilities()?;
    if actual != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("stage 2 capability sets are {actual:?}, expected {expected:?}"),
        ));
    }
    let last = last_capability()?;
    require_ambient(last, SYS_ADMIN_MASK)?;
    require_empty_bounding(last)?;
    let status = fs::read_to_string("/proc/self/status")?;
    require_capability_rows(&status, expected, SYS_ADMIN_MASK, 0)
}

fn clear_and_require_empty_capabilities() -> io::Result<()> {
    let last = last_capability()?;
    sys::clear_ambient_capabilities()?;
    require_ambient(last, 0)?;
    let empty = sys::CapabilitySets {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    };
    sys::set_capabilities(empty)?;
    if sys::capabilities()? != empty {
        return Err(io::Error::other(
            "stage 2 retained a capability after the final capset",
        ));
    }
    require_ambient(last, 0)?;
    require_empty_bounding(last)?;
    let status = fs::read_to_string("/proc/self/status")?;
    require_capability_rows(&status, empty, 0, 0)
}

fn require_runtime_confinement() -> io::Result<()> {
    if !sys::no_new_privileges()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PR_GET_NO_NEW_PRIVS did not read back the installed restriction",
        ));
    }
    let status = fs::read_to_string("/proc/self/status")?;
    if decimal_status_row(&status, "NoNewPrivs:")? != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "/proc/self/status did not read back NoNewPrivs: 1",
        ));
    }
    if decimal_status_row(&status, "Seccomp:")? != 2 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "/proc/self/status did not read back seccomp filter mode",
        ));
    }
    Ok(())
}

fn install_application_seccomp_filter(
    filter: authority::ApplicationFilter,
    log_denials: bool,
    native_render: bool,
) -> io::Result<()> {
    let program = seccomp::launch_program(filter, native_render)?;
    sys::set_no_new_privileges()?;
    if !sys::no_new_privileges()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PR_SET_NO_NEW_PRIVS succeeded without changing its readback",
        ));
    }
    sys::install_seccomp_filter(&program, log_denials)?;
    require_runtime_confinement()
}

fn enter_mount_plan() -> io::Result<()> {
    let procfs = cstring("proc")?;
    let proc_directory = format!("{NEW_ROOT}/proc");
    let proc_target = cstring(&proc_directory)?;
    sys::mount(
        Some(&procfs),
        &proc_target,
        Some(&procfs),
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        None,
    )
    .map_err(|e| io::Error::other(format!("mount fresh PID-namespace procfs: {e}")))?;
    crate::ipc_namespace::isolate(Path::new(&proc_directory), sys::unshare_ipc)?;

    let new_root = cstring(NEW_ROOT)?;
    let put_old = cstring(PUT_OLD)?;
    sys::pivot_root(&new_root, &put_old)
        .map_err(|e| io::Error::other(format!("pivot into fresh root: {e}")))?;
    std::env::set_current_dir("/")?;
    let old_root = cstring(OLD_ROOT)?;
    sys::umount_detach(&old_root).map_err(|e| io::Error::other(format!("detach old root: {e}")))?;
    fs::remove_dir(OLD_ROOT)?;
    remount_read_only("/", sys::MS_NOSUID | sys::MS_NODEV)
}

fn read_dir_names(path: &str) -> io::Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(path)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other(format!("{path} contains a non-UTF-8 entry name")))?;
        names.insert(name);
    }
    Ok(names)
}

fn require_names(path: &str, expected: &[&str]) -> io::Result<()> {
    let expected = expected
        .iter()
        .map(|name| (*name).to_string())
        .collect::<BTreeSet<_>>();
    let actual = read_dir_names(path)?;
    if actual != expected {
        return Err(io::Error::other(format!(
            "{path} entries are {actual:?}, expected {expected:?}"
        )));
    }
    Ok(())
}

fn required_run_names(pulse: bool) -> &'static [&'static str] {
    if pulse {
        &["flatpak", "user"]
    } else {
        &["user"]
    }
}

fn require_mode(path: &str, expected: u32) -> io::Result<()> {
    let actual = fs::metadata(path)?.mode() & 0o7777;
    if actual != expected {
        return Err(io::Error::other(format!(
            "{path} mode is {actual:#o}, expected {expected:#o}"
        )));
    }
    Ok(())
}

fn device_numbers(raw: u64) -> (u64, u64) {
    let major = ((raw >> 8) & 0xfff) | ((raw >> 32) & 0xffff_f000);
    let minor = (raw & 0xff) | ((raw >> 12) & 0xffff_ff00);
    (major, minor)
}

#[derive(Clone, Copy)]
struct Devices<'a> {
    terminal: bool,
    render: Option<&'a RenderView>,
}

/// The mount, device readback and mountinfo checks share one list.
fn device_nodes(devices: Devices<'_>) -> impl Iterator<Item = (&str, u64, u64)> {
    DEVICE_NODES
        .iter()
        .copied()
        .chain(devices.terminal.then_some(TERMINAL_NODE))
        .chain(
            devices
                .render
                .map(|view| (view.device.as_str(), 226, u64::from(view.minor))),
        )
}

fn require_devices(
    admission: &impl crate::allocation::Reservations,
    devices: Devices<'_>,
    key_names: &[String],
    kvm: bool,
) -> io::Result<()> {
    const BASE: &[&str] = &[
        "fd", "full", "null", "ptmx", "pts", "random", "shm", "stderr", "stdin", "stdout",
        "urandom", "zero",
    ];
    let Devices { terminal, render } = devices;
    let extra = usize::from(terminal) + usize::from(kvm) + usize::from(render.is_some());
    let count = key_names
        .len()
        .checked_add(BASE.len() + extra)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let mut names = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    crate::allocation::extend_from_slice_in(admission, &mut names, BASE)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for name in terminal
        .then_some(TERMINAL_NODE.0)
        .into_iter()
        .chain(kvm.then_some("kvm"))
        .chain(render.map(|_| "dri"))
        .chain(key_names.iter().map(String::as_str))
    {
        crate::allocation::push_in(admission, &mut names, name)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    require_names("/dev", &names)?;
    if let Some(view) = render {
        require_drm_dir("/dev/dri", &[view.leaf()?])?;
    }
    for (name, expected_major, expected_minor) in device_nodes(devices) {
        let path = crate::text_in(admission, format_args!("/dev/{name}"))?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_char_device() {
            return Err(crate::error_in(
                admission,
                io::ErrorKind::Other,
                format_args!("{path} is not a character device"),
            ));
        }
        let (major, minor) = device_numbers(metadata.rdev());
        if (major, minor) != (expected_major, expected_minor) {
            return Err(crate::error_in(
                admission,
                io::ErrorKind::Other,
                format_args!(
                    "{path} is device {major}:{minor}, expected {expected_major}:{expected_minor}"
                ),
            ));
        }
    }
    for (path, target) in [
        ("/dev/ptmx", "pts/ptmx"),
        ("/dev/fd", "/proc/self/fd"),
        ("/dev/stdin", "/proc/self/fd/0"),
        ("/dev/stdout", "/proc/self/fd/1"),
        ("/dev/stderr", "/proc/self/fd/2"),
    ] {
        if fs::read_link(path)? != *target {
            return Err(crate::error_in(
                admission,
                io::ErrorKind::Other,
                format_args!("{path} does not target the compiled descriptor path"),
            ));
        }
    }
    OpenOptions::new()
        .write(true)
        .open("/dev/null")?
        .write_all(b"td-jail-device-probe")?;

    let ptmx = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ptmx")?;
    let slave = fs::metadata("/dev/pts/0")?;
    let identity = current_identity()?;
    if !slave.file_type().is_char_device()
        || slave.uid() != identity.uid
        || slave.gid() != identity.gid
        || slave.mode() & 0o7777 != 0o620
    {
        return Err(io::Error::other(
            "fresh devpts did not create the compiled 0620 application-owned slave",
        ));
    }
    drop(ptmx);
    Ok(())
}

fn require_mount(
    mountinfo: &str,
    target: &str,
    filesystem: Option<&str>,
    required: &[&str],
    forbidden: &[&str],
) -> io::Result<()> {
    let mut found = None;
    for line in mountinfo.lines() {
        let (left, right) = line
            .split_once(" - ")
            .ok_or_else(|| io::Error::other("mountinfo row has no separator"))?;
        let mut fields = left.split_whitespace();
        let mountpoint = fields
            .nth(4)
            .ok_or_else(|| io::Error::other("mountinfo row has no mount point"))?;
        let options = fields
            .next()
            .ok_or_else(|| io::Error::other("mountinfo row has no mount options"))?;
        if mountpoint != target {
            continue;
        }
        if found.is_some() {
            return Err(io::Error::other(format!(
                "mountinfo contains duplicate {target} mounts"
            )));
        }
        let actual_filesystem = right
            .split_whitespace()
            .next()
            .ok_or_else(|| io::Error::other("mountinfo row has no filesystem"))?;
        let options = options.split(',').collect::<BTreeSet<_>>();
        found = Some((actual_filesystem, options));
    }
    let (actual_filesystem, options) =
        found.ok_or_else(|| io::Error::other(format!("mountinfo contains no {target} mount")))?;
    if let Some(expected) = filesystem {
        if actual_filesystem != expected {
            return Err(io::Error::other(format!(
                "{target} uses {actual_filesystem}, expected {expected}"
            )));
        }
    }
    for option in required {
        if !options.contains(option) {
            return Err(io::Error::other(format!(
                "{target} mount lacks required option {option}"
            )));
        }
    }
    for option in forbidden {
        if options.contains(option) {
            return Err(io::Error::other(format!(
                "{target} mount carries forbidden option {option}"
            )));
        }
    }
    Ok(())
}

fn require_mount_super_option(mountinfo: &str, target: &str, required: &str) -> io::Result<()> {
    for line in mountinfo.lines() {
        let (left, right) = line
            .split_once(" - ")
            .ok_or_else(|| io::Error::other("mountinfo row has no separator"))?;
        let mountpoint = left
            .split_whitespace()
            .nth(4)
            .ok_or_else(|| io::Error::other("mountinfo row has no mount point"))?;
        if mountpoint != target {
            continue;
        }
        let super_options = right
            .split_whitespace()
            .nth(2)
            .ok_or_else(|| io::Error::other("mountinfo row has no superblock options"))?;
        if super_options.split(',').any(|option| option == required) {
            return Ok(());
        }
        return Err(io::Error::other(format!(
            "{target} mount lacks required superblock option {required}"
        )));
    }
    Err(io::Error::other(format!(
        "mountinfo contains no {target} mount"
    )))
}

fn require_bind_source(mountinfo: &str, source: &Path, target: &Path) -> io::Result<()> {
    let source_identity = mount_identity_for_path(mountinfo, source)?;
    let target_identity = mount_identity_for_path(mountinfo, target)?;
    if source_identity != target_identity {
        return Err(io::Error::other(format!(
            "{} binds {target_identity:?}, expected source {} as {source_identity:?}",
            target.display(),
            source.display()
        )));
    }
    Ok(())
}

fn writable_probe_path(path: &str, token: &[u8; TOKEN_LEN]) -> PathBuf {
    Path::new(path).join(format!("{WRITE_PROBE_PREFIX}{}", encode_token(token)))
}

fn require_writable_directory(path: &str, token: &[u8; TOKEN_LEN]) -> io::Result<()> {
    let probe = writable_probe_path(path, token);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("create writable probe {}: {error}", probe.display()),
            )
        })?;
    match fs::remove_file(&probe) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("unlink writable probe {}: {error}", probe.display()),
            ));
        }
    }
    file.write_all(b"ok").map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("write writable probe {}: {error}", probe.display()),
        )
    })
}

fn require_read_only_mount(path: &str, token: &[u8; TOKEN_LEN]) -> io::Result<()> {
    let probe = writable_probe_path(path, token);
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Err(error) if error.kind() == io::ErrorKind::ReadOnlyFilesystem => Ok(()),
        Err(error) => Err(io::Error::other(format!(
            "immutable jail tree refused {} for {error}, not read-only-filesystem",
            probe.display()
        ))),
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Err(io::Error::other(format!(
                "immutable jail tree accepted a write at {}",
                probe.display()
            )))
        }
    }
}

fn grant_scaffold_names(
    application: bool,
    runtime_aliases: bool,
    firefox_seccomp_probe: bool,
    filesystems: &[Stage2Filesystem],
) -> io::Result<BTreeMap<PathBuf, BTreeSet<String>>> {
    let mut root = if application {
        [
            "app", "dev", "etc", "home", "proc", "run", "tmp", "usr", "var",
        ]
        .into_iter()
        .chain(
            application_runtime_aliases(runtime_aliases)
                .iter()
                .map(|(name, _)| *name),
        )
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
    } else {
        ["dev", "proc", "tmp", "var"]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
    };
    if firefox_seccomp_probe {
        root.insert("opt".to_string());
    }
    let mut expected = BTreeMap::from([
        (PathBuf::from("/"), root),
        (PathBuf::from("/var"), BTreeSet::from(["tmp".to_string()])),
    ]);
    if application {
        expected.insert(PathBuf::from("/home"), BTreeSet::from(["td".to_string()]));
    }
    for filesystem in filesystems {
        let mut parent = PathBuf::from("/");
        for component in filesystem.target.components() {
            let name = component.as_os_str();
            if name == "/" {
                continue;
            }
            if path_is_same_or_child(&parent, Path::new("/home/td")) {
                break;
            }
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("filesystem target component is not UTF-8"))?;
            expected
                .entry(parent.clone())
                .or_default()
                .insert(name.to_string());
            parent.push(name);
            if parent == filesystem.target {
                break;
            }
            if parent == Path::new("/home/td") {
                break;
            }
            expected.entry(parent.clone()).or_default();
        }
    }
    Ok(expected)
}

/// Takes the binding whole rather than the three booleans inside it: adjacent
/// same-typed arguments at a CALL SITE are the transposition no callee-side
/// test can see.
fn expected_etc_names(
    runtime_etc: &[RuntimeEtcEntry],
    etc: EtcBinding<'_>,
) -> io::Result<BTreeSet<String>> {
    let mut expected = APPLICATION_RUNTIME_ETC
        .owned
        .iter()
        .filter(|name| etc.resolv_conf || **name != "resolv.conf")
        .filter(|name| etc.timezone.is_some() || **name != "localtime")
        .map(|name| (*name).to_string())
        .collect::<BTreeSet<_>>();
    if etc.firefox_autotest_policy && !expected.insert("firefox".to_string()) {
        return Err(io::Error::other(
            "Firefox autotest policy collides with selective /etc",
        ));
    }
    if etc.terminal.is_some() && !expected.insert("terminfo".to_string()) {
        return Err(io::Error::other(
            "terminal description collides with selective /etc",
        ));
    }
    for entry in runtime_etc {
        if !APPLICATION_RUNTIME_ETC.allowlist.contains(&entry.name)
            || !expected.insert(entry.name.to_string())
        {
            return Err(io::Error::other(
                "runtime configuration selection is not closed and unique",
            ));
        }
    }
    Ok(expected)
}

/// `/etc/localtime` is the runtime's OWN file for the zone this system names,
/// and not merely some TZif.
///
/// Identity is what makes it THE zone rather than A zone: two zones are two
/// files, so a bind of the wrong one has the wrong inode and this notices. The
/// source is read back through `/usr`, the same runtime tree stage 1 resolved
/// the zone in and `require_runtime_etc_source_identity` already pins, so the
/// question asked inside is the question answered outside.
///
/// The magic is checked again here, on the file the application will actually
/// open, because glibc reads a non-TZif `/etc/localtime` as UTC in silence:
/// the failure it guards has no symptom other than a wrong clock.
fn require_bound_zone(zone: &str) -> io::Result<()> {
    require_bound_zone_at(Path::new(LOCALTIME_PATH), Path::new(RUNTIME_ROOT), zone)
}

/// The grant's one description, exactly where `TERMINFO` says: the database
/// holds one letter, the letter holds one name, and the name is a bound
/// read-only nonempty regular file. More would be a database the application
/// was not granted; less is a `TERM` it cannot look up.
fn require_bound_terminfo(mountinfo: &str, name: &str) -> io::Result<()> {
    let entry = require_bound_terminfo_at(authority::APPLICATION_TERMINFO_PATH, name)?;
    require_mount(
        mountinfo,
        &entry,
        None,
        &["ro", "nosuid", "nodev", "noexec"],
        &["rw"],
    )
}

/// The readback's rules short of the mount table, over a database a test
/// can build; the entry's path comes back for the mount check.
///
/// Split out for the reason `require_bound_zone_at` is: the shipped caller
/// runs only inside a jail that has already pivoted, so nothing outside a
/// booted image executes it. The mode rule here was first executed by the
/// image's first boot with a terminal application, which refused every
/// launch because the entry had been packed at `0644` — and only the boot
/// could say so.
fn require_bound_terminfo_at(database: &str, name: &str) -> io::Result<String> {
    let relative = authority::terminfo_entry_relative(name)?;
    let (letter, _) = relative
        .split_once('/')
        .ok_or_else(|| io::Error::other("terminal description path has no letter"))?;
    let letter_directory = format!("{database}/{letter}");
    let entry = format!("{database}/{relative}");
    require_names(database, &[letter])?;
    require_names(&letter_directory, &[name])?;
    require_mode(database, 0o555)?;
    require_mode(&letter_directory, 0o555)?;
    require_mode(&entry, 0o444)?;
    let bound = fs::symlink_metadata(&entry)?;
    if !bound.file_type().is_file() || bound.len() == 0 {
        return Err(io::Error::other(
            "selective /etc terminal description is not a nonempty regular file",
        ));
    }
    Ok(entry)
}

/// The readback's rules, over paths a test can build.
///
/// Split out because the shipped caller only ever runs inside a jail that has
/// already pivoted, so nothing outside a booted image can execute it — and a
/// readback nothing has executed is a readback whose own bugs are invisible.
/// A hard link stands in for the bind here: a bind of a regular file and a
/// second link to it give the same `stat` and the same bytes, which is all
/// this function looks at.
///
/// It takes the RUNTIME root rather than the zoneinfo root so that the pair
/// of containment rules is the same pair stage 1 applies — canonical zoneinfo
/// inside the runtime, canonical zone inside that zoneinfo. Checking the zone
/// against an uncanonicalized `/usr/share/zoneinfo` instead would be a
/// DIFFERENT rule that neither implies nor is implied by stage 1's, and a
/// runtime whose `share` is a link to a sibling inside itself would pass
/// outside and abort a fully-built jail here.
fn require_bound_zone_at(localtime: &Path, runtime_root: &Path, zone: &str) -> io::Result<()> {
    if !authority::valid_timezone_name(zone) {
        return Err(io::Error::other(
            "stage-2 zone name is outside the compiled grammar",
        ));
    }
    let bound = fs::symlink_metadata(localtime)?;
    if !bound.file_type().is_file() {
        return Err(io::Error::other(
            "selective /etc localtime is not a regular file",
        ));
    }
    // Stage 1's pair, asked again of the same tree: the zoneinfo root stays
    // inside the runtime, and the zone stays inside that root. A rule proved
    // on one side of a bind only is a rule this readback is trusting stage 1
    // for rather than checking.
    let runtime = fs::canonicalize(runtime_root).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("resolve runtime root {}: {error}", runtime_root.display()),
        )
    })?;
    let zoneinfo = runtime.join(authority::ZONEINFO_SUBDIR);
    let root = fs::canonicalize(&zoneinfo).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("resolve runtime zoneinfo {}: {error}", zoneinfo.display()),
        )
    })?;
    if !root.starts_with(&runtime) {
        return Err(io::Error::other(
            "runtime zoneinfo resolves outside the runtime",
        ));
    }
    let source = root.join(zone);
    // Follows links, as the resolution outside did: a zone name is routinely
    // a symlink to another zone in the same tree.
    let canonical = fs::canonicalize(&source).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("resolve runtime zone {}: {error}", source.display()),
        )
    })?;
    if !canonical.starts_with(&root) {
        return Err(io::Error::other(
            "runtime zone resolves outside the runtime zoneinfo",
        ));
    }
    let expected = fs::symlink_metadata(&canonical).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("inspect runtime zone {}: {error}", canonical.display()),
        )
    })?;
    if bound.dev() != expected.dev() || bound.ino() != expected.ino() {
        return Err(io::Error::other(
            "selective /etc localtime is not the runtime's own file for the system zone",
        ));
    }
    let mut magic = [0u8; authority::TZIF_MAGIC.len()];
    fs::File::open(localtime)?.read_exact(&mut magic)?;
    if &magic != authority::TZIF_MAGIC {
        return Err(io::Error::other(
            "selective /etc localtime is not a compiled TZif zone",
        ));
    }
    Ok(())
}

fn require_etc_plan(
    mountinfo: &str,
    token: &[u8; TOKEN_LEN],
    etc: EtcBinding<'_>,
    identity: Identity,
) -> io::Result<()> {
    let EtcBinding {
        resolv_conf,
        timezone,
        firefox_autotest_policy,
        machine_id,
        terminal,
    } = etc;
    let expected_machine_id =
        machine_id.ok_or_else(|| io::Error::other("application mount plan has no machine id"))?;
    let runtime_etc = selected_runtime_etc(Path::new(RUNTIME_ROOT), &APPLICATION_RUNTIME_ETC)?;
    let expected = expected_etc_names(&runtime_etc, etc)?;
    let actual = read_dir_names("/etc")?;
    if actual != expected {
        return Err(io::Error::other(format!(
            "selective /etc entries are not exact: {actual:?}"
        )));
    }
    require_names("/etc/ssl", &["certs"])?;
    require_names("/etc/ssl/certs", &["ca-certificates.crt"])?;
    require_mode("/etc", 0o755)?;
    require_mode("/etc/ssl", 0o555)?;
    require_mode("/etc/ssl/certs", 0o555)?;
    if firefox_autotest_policy {
        require_names("/etc/firefox", &["policies"])?;
        require_names(
            "/etc/firefox/policies",
            &["policies.json", "td-firefox-autotest-ca.pem"],
        )?;
        require_mode("/etc/firefox", 0o555)?;
        require_mode("/etc/firefox/policies", 0o555)?;
        require_mode("/etc/firefox/policies/policies.json", 0o444)?;
        require_mode("/etc/firefox/policies/td-firefox-autotest-ca.pem", 0o444)?;
        if read_bounded_text(Path::new("/etc/firefox/policies/policies.json"), 1024)?
            != authority::FIREFOX_AUTOTEST_POLICY
        {
            return Err(io::Error::other(
                "Firefox autotest policy is not the compiled certificate policy",
            ));
        }
        let firefox_ca = read_bounded_text(
            Path::new("/etc/firefox/policies/td-firefox-autotest-ca.pem"),
            64 * 1024,
        )?;
        if !firefox_ca.starts_with("-----BEGIN CERTIFICATE-----\n")
            || !firefox_ca.ends_with("-----END CERTIFICATE-----\n")
            || firefox_ca.matches("-----BEGIN CERTIFICATE-----").count() != 1
        {
            return Err(io::Error::other(
                "Firefox autotest CA is not one bounded PEM certificate",
            ));
        }
    }
    for path in [
        "/etc/passwd",
        "/etc/group",
        "/etc/nsswitch.conf",
        "/etc/machine-id",
        "/etc/hostname",
        "/etc/hosts",
    ] {
        require_mode(path, 0o444)?;
    }
    if read_bounded_text(Path::new("/etc/passwd"), 4096)? != passwd(identity)
        || read_bounded_text(Path::new("/etc/group"), 4096)? != group(identity)
        || read_bounded_text(Path::new("/etc/nsswitch.conf"), 4096)? != NSSWITCH_CONF
    {
        return Err(io::Error::other(
            "selective /etc identity databases are not canonical",
        ));
    }
    let hostname = inherited_hostname()?;
    if read_bounded_text(Path::new("/etc/hostname"), 65)? != format!("{hostname}\n")
        || read_bounded_text(Path::new("/etc/hosts"), 4096)? != hosts(&hostname)
    {
        return Err(io::Error::other(
            "selective /etc hostname files do not match the UTS namespace",
        ));
    }
    let machine_id = read_bounded_text(Path::new("/etc/machine-id"), 33)?;
    if !authority::valid_machine_id(&machine_id) || machine_id != expected_machine_id {
        return Err(io::Error::other(
            "selective /etc machine-id does not match application state",
        ));
    }
    let ca_bundle = read_bounded_text(
        Path::new("/etc/ssl/certs/ca-certificates.crt"),
        authority::MAX_CA_BUNDLE_BYTES,
    )?;
    if !ca_bundle.contains("-----BEGIN CERTIFICATE-----") {
        return Err(io::Error::other(
            "selective /etc CA bundle has no PEM certificate",
        ));
    }

    require_mount(
        mountinfo,
        "/etc",
        Some("tmpfs"),
        &["ro", "nosuid", "nodev", "noexec"],
        &["rw"],
    )?;
    require_mount_super_option(mountinfo, "/etc", "size=8192k")?;
    require_mount(
        mountinfo,
        "/etc/ssl/certs/ca-certificates.crt",
        None,
        &["ro", "nosuid", "nodev", "noexec"],
        &["rw"],
    )?;
    if firefox_autotest_policy {
        for path in [
            "/etc/firefox/policies/policies.json",
            "/etc/firefox/policies/td-firefox-autotest-ca.pem",
        ] {
            require_mount(
                mountinfo,
                path,
                None,
                &["ro", "nosuid", "nodev", "noexec"],
                &["rw"],
            )?;
        }
    }
    if resolv_conf {
        if read_bounded_text(
            Path::new("/etc/resolv.conf"),
            authority::MAX_RESOLV_CONF_BYTES,
        )?
        .is_empty()
        {
            return Err(io::Error::other(
                "selective /etc resolver configuration is empty",
            ));
        }
        require_mount(
            mountinfo,
            "/etc/resolv.conf",
            None,
            &["ro", "nosuid", "nodev", "noexec"],
            &["rw"],
        )?;
    }
    if let Some(zone) = timezone {
        require_bound_zone(zone)?;
        require_mount(
            mountinfo,
            "/etc/localtime",
            None,
            &["ro", "nosuid", "nodev", "noexec"],
            &["rw"],
        )?;
    }
    if let Some(name) = terminal {
        require_bound_terminfo(mountinfo, name)?;
    }
    require_runtime_etc_binds(mountinfo, &runtime_etc)?;
    require_read_only_mount("/etc", token)
}

/// Each selected runtime entry is bound at `/etc/<name>` from the runtime
/// at `/usr`, the same file or directory, read-only, `nosuid`, `nodev` and
/// `noexec`.
fn require_runtime_etc_binds(mountinfo: &str, runtime_etc: &[RuntimeEtcEntry]) -> io::Result<()> {
    for entry in runtime_etc {
        require_runtime_etc_source_identity(entry)?;
        let target = PathBuf::from("/etc").join(entry.name);
        let metadata = fs::symlink_metadata(&target)?;
        if metadata.dev() != entry.source_device
            || metadata.ino() != entry.source_inode
            || (metadata.file_type().is_dir()
                != (entry.source_kind == FilesystemSourceKind::Directory))
            || (metadata.file_type().is_file() != (entry.source_kind == FilesystemSourceKind::File))
        {
            return Err(io::Error::other(format!(
                "runtime configuration {} does not retain its source identity",
                target.display()
            )));
        }
        require_bind_source(mountinfo, &entry.source, &target)?;
        require_grant_mount_policy(
            mountinfo,
            &Stage2Filesystem {
                target,
                read_only: true,
                source_kind: entry.source_kind,
            },
        )?;
    }
    Ok(())
}

struct Stage2MountExpectation<'a> {
    render: Option<&'a RenderView>,
    security_keys: &'a [u8],
    filesystems: Option<&'a [Stage2Filesystem]>,
    etc: EtcBinding<'a>,
    runtime_aliases: bool,
    pulse: bool,
    pulse_socket_mode: Option<u32>,
    firefox_seccomp_probe: bool,
    fetch_socket: bool,
    terminal: bool,
}

/// The readback of what `prepare_base_mounts` and `enter_mount_plan` made:
/// the read-only root, `/dev` and its nodes, the fresh procfs holding only
/// PID 1, and the writable scratch trees; returns the mountinfo it read.
fn require_base_plan(
    admission: &impl crate::allocation::Reservations,
    key_names: &[String],
    kvm: bool,
    token: &[u8; TOKEN_LEN],
    devices: Devices<'_>,
    executable_scratch: bool,
    scratch: ScratchMounts,
) -> io::Result<String> {
    require_mode("/", 0o755)?;
    require_mode("/dev", 0o755)?;
    require_mode("/dev/shm", 0o1777)?;
    require_mode("/tmp", 0o1777)?;
    require_mode("/var/tmp", 0o1777)?;
    require_devices(admission, devices, key_names, kvm)?;

    let numeric = read_dir_names("/proc")?
        .into_iter()
        .filter(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
        .collect::<BTreeSet<_>>();
    if numeric != BTreeSet::from(["1".to_string()]) {
        return Err(io::Error::other(format!(
            "fresh procfs exposes PIDs {numeric:?}, expected only PID 1"
        )));
    }
    if fs::read_link("/proc/self")?.as_os_str() != "1" {
        return Err(io::Error::other(
            "fresh procfs does not resolve self to PID 1",
        ));
    }

    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_mount(
        &mountinfo,
        "/",
        Some("tmpfs"),
        &["ro", "nosuid", "nodev"],
        &["rw"],
    )?;
    require_mount(
        &mountinfo,
        "/proc",
        Some("proc"),
        &["rw", "nosuid", "nodev", "noexec"],
        &["ro"],
    )?;
    require_mount(
        &mountinfo,
        "/dev",
        Some("tmpfs"),
        &["ro", "nosuid", "noexec"],
        &["rw", "nodev"],
    )?;
    let (scratch_flags, not_scratch): (&[&str], &[&str]) = if executable_scratch {
        (&["rw", "nosuid", "nodev"], &["ro", "noexec"])
    } else {
        (&["rw", "nosuid", "nodev", "noexec"], &["ro"])
    };
    for path in ["/tmp", "/var/tmp"] {
        require_mount(
            &mountinfo,
            path,
            (scratch == ScratchMounts::Ephemeral).then_some("tmpfs"),
            scratch_flags,
            not_scratch,
        )?;
        if scratch == ScratchMounts::Ephemeral {
            require_mount_super_option(&mountinfo, path, "size=262144k")?;
        }
        require_writable_directory(path, token)?;
    }
    require_mount(
        &mountinfo,
        "/dev/shm",
        (scratch != ScratchMounts::Workspace).then_some("tmpfs"),
        &["rw", "nosuid", "nodev", "noexec"],
        &["ro"],
    )?;
    if scratch != ScratchMounts::Workspace {
        require_mount_super_option(&mountinfo, "/dev/shm", "size=524288k")?;
    } else {
        require_mount(
            &mountinfo,
            "/run",
            None,
            &["rw", "nosuid", "nodev"],
            &["ro", "noexec"],
        )?;
        require_writable_directory("/run", token)?;
    }
    require_mount(
        &mountinfo,
        "/dev/pts",
        Some("devpts"),
        &["rw", "nosuid", "noexec"],
        &["ro", "nodev"],
    )?;
    for (name, _, _) in device_nodes(devices) {
        let path = crate::text_in(admission, format_args!("/dev/{name}"))?;
        require_mount(
            &mountinfo,
            &path,
            name.starts_with("dri/").then_some("devtmpfs"),
            &["ro", "nosuid", "noexec"],
            &["rw", "nodev"],
        )?;
        if name.starts_with("dri/")
            && mount_identity_for_path(&mountinfo, Path::new(&path))?
                .root
                .as_os_str()
                .to_str()
                .and_then(|value| value.strip_prefix('/'))
                != Some(name)
        {
            return Err(io::Error::other("unexpected render bind source"));
        }
    }
    Ok(mountinfo)
}

fn require_mount_plan(
    expected: Stage2MountExpectation<'_>,
    token: &[u8; TOKEN_LEN],
    identity: Identity,
) -> io::Result<()> {
    let admission = crate::allocation::Alloc::UNLIMITED;
    let Stage2MountExpectation {
        render,
        security_keys,
        filesystems,
        etc,
        runtime_aliases,
        pulse,
        pulse_socket_mode,
        firefox_seccomp_probe,
        fetch_socket,
        terminal,
    } = expected;
    let application = filesystems.is_some();
    if fs::symlink_metadata(OLD_ROOT).is_ok()
        || (!application && fs::symlink_metadata("/etc").is_ok())
    {
        return Err(io::Error::other(
            "detached host root remains reachable in the fresh root",
        ));
    }
    for (path, mut expected) in grant_scaffold_names(
        application,
        runtime_aliases,
        firefox_seccomp_probe,
        filesystems.unwrap_or_default(),
    )? {
        if (!security_keys.is_empty() || render.is_some_and(|v| v.slot.is_some()))
            && path == Path::new("/")
        {
            expected.insert(crate::text_in(&admission, format_args!("sys"))?);
        }
        let path_text = path
            .to_str()
            .ok_or_else(|| io::Error::other("filesystem scaffold path is not UTF-8"))?;
        if read_dir_names(path_text)? != expected {
            return Err(io::Error::other(format!(
                "fresh scaffold {} entries do not match the mount plan",
                path.display()
            )));
        }
    }
    let mut key_names = Vec::new();
    let mut class_names = Vec::new();
    for index in security_keys {
        let name = crate::text_in(&admission, format_args!("hidraw{index}"))?;
        crate::allocation::push_in(&admission, &mut key_names, name)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    let mountinfo = require_base_plan(
        &admission,
        &key_names,
        false,
        token,
        Devices { terminal, render },
        false,
        ScratchMounts::Ephemeral,
    )?;
    let gl = render.is_some_and(|v| v.slot.is_some());
    if let Some(view) = render.filter(|_| gl) {
        view.sysfs("", !key_names.is_empty(), SysfsStep::Verify(&mountinfo))?;
    } else if !key_names.is_empty() {
        require_names("/sys", &["bus", "class", "devices"])?;
        require_names("/sys/bus", &[])?;
    }
    if !key_names.is_empty() {
        require_names("/sys/class", &["hidraw"])?;
        for name in &key_names {
            crate::allocation::push_in(&admission, &mut class_names, name.as_str())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        require_names("/sys/class/hidraw", &class_names)?;
    }
    let mut key_leaves = Vec::new();
    for (index, name) in security_keys.iter().zip(&key_names) {
        let path = crate::text_in(&admission, format_args!("/dev/{name}"))?;
        let meta = fs::symlink_metadata(&path)?;
        if !meta.file_type().is_char_device() || device_numbers(meta.rdev()).1 != u64::from(*index)
        {
            return Err(io::Error::other("security key device mismatch"));
        }
        require_mount(
            &mountinfo,
            &path,
            Some("devtmpfs"),
            &["ro", "nosuid", "noexec"],
            &["rw", "nodev"],
        )?;
        let leaf = fs::read_link(crate::text_in(
            &admission,
            format_args!("/sys/class/hidraw/{name}"),
        )?)?;
        if !crate::security_key::physical_leaf(&leaf, name) {
            return Err(io::Error::other("invalid security key sysfs leaf"));
        }
        require_mount(
            &mountinfo,
            leaf.to_str()
                .ok_or_else(|| io::Error::other("invalid HID sysfs path"))?,
            Some("sysfs"),
            &["ro", "nosuid", "nodev", "noexec"],
            &["rw"],
        )?;
        if gl {
            crate::allocation::push_in(&admission, &mut key_leaves, leaf)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
    }
    if let Some(view) = render.filter(|_| gl && !key_leaves.is_empty()) {
        view.require_shared_devices(Path::new("/sys/devices"), &key_leaves)?;
    }
    require_device_mount_counts(&mountinfo, render.is_some(), gl, key_names.len())?;

    if application {
        let filesystems = filesystems.unwrap_or_default();
        require_runtime_tree(
            &mountinfo,
            token,
            application_runtime_aliases(runtime_aliases),
        )?;
        require_gl_mounts(&mountinfo, gl)?;
        if gl {
            gl_links(&admission, crate::flathub_app::GL_ROOT, false)?;
            require_read_only_mount(crate::flathub_app::GL_ROOT, token)?;
            require_read_only_mount(crate::flathub_app::GL_DEFAULT, token)?;
        }
        require_etc_plan(&mountinfo, token, etc, identity)?;
        require_names("/run", required_run_names(pulse))?;
        let user_runtime = format!("/run/user/{}", identity.uid);
        require_mode(&user_runtime, 0o700)?;
        require_names("/run/user", &[&identity.uid.to_string()])?;
        let mut user_runtime_names = vec![crate::authority::RUNTIME_ROOT_NAME, "bus", "wayland-0"];
        if fetch_socket {
            user_runtime_names.push(crate::authority::FETCH_RUNTIME_NAME);
        }
        require_names(&user_runtime, &user_runtime_names)?;
        require_mount(
            &mountinfo,
            "/app",
            None,
            &["ro", "nosuid", "nodev"],
            &["rw", "noexec"],
        )?;
        if firefox_seccomp_probe {
            require_names("/opt", &["td-firefox-seccomp-probe"])?;
            require_mode(seccomp::FIREFOX_PROBE_PATH, 0o555)?;
            let metadata = fs::symlink_metadata(seccomp::FIREFOX_PROBE_PATH)?;
            if !metadata.file_type().is_file() {
                return Err(io::Error::other(
                    "Firefox outer-filter probe is not a regular file",
                ));
            }
            require_mount(
                &mountinfo,
                seccomp::FIREFOX_PROBE_PATH,
                None,
                &["ro", "nosuid", "nodev"],
                &["rw", "noexec"],
            )?;
        } else if fs::symlink_metadata("/opt").is_ok() {
            return Err(io::Error::other(
                "ordinary application mount plan unexpectedly exposes /opt",
            ));
        }
        require_mount(
            &mountinfo,
            "/run",
            Some("tmpfs"),
            &["rw", "nosuid", "nodev", "noexec"],
            &["ro"],
        )?;
        require_mount(
            &mountinfo,
            "/home/td",
            None,
            &["rw", "nosuid", "nodev", "noexec"],
            &["ro"],
        )?;
        for path in [
            "/home/td/.config",
            "/home/td/.cache",
            "/home/td/.local/share",
            "/home/td/.local/state",
        ] {
            require_mount(
                &mountinfo,
                path,
                None,
                &["rw", "nosuid", "nodev", "noexec"],
                &["ro"],
            )?;
            require_writable_directory(path, token)?;
        }
        require_mode("/home/td/.cache/tmp", 0o700)?;
        require_writable_directory("/home/td/.cache/tmp", token)?;
        require_mount(
            &mountinfo,
            &format!("{user_runtime}/wayland-0"),
            None,
            &["ro", "nosuid", "nodev", "noexec"],
            &["rw"],
        )?;
        require_mount(
            &mountinfo,
            &format!("{user_runtime}/bus"),
            None,
            &["ro", "nosuid", "nodev", "noexec"],
            &["rw"],
        )?;
        if fetch_socket {
            let fetch = format!("{user_runtime}/{}", crate::authority::FETCH_RUNTIME_NAME);
            require_mount(
                &mountinfo,
                &fetch,
                None,
                &["ro", "nosuid", "nodev", "noexec"],
                &["rw"],
            )?;
            require_mode(&fetch, 0o700)?;
            let socket = format!("{fetch}/{}", crate::authority::FETCH_SOCKET_FILE);
            if !fs::metadata(&socket)?.file_type().is_socket() {
                return Err(io::Error::other("fetch service endpoint is not a socket"));
            }
            require_mode(&socket, 0o600)?;
        }
        if pulse {
            require_names("/run/flatpak", &["pulse"])?;
            require_names("/run/flatpak/pulse", &["config", "native", "server"])?;
            require_mode("/run/flatpak", 0o755)?;
            require_mode("/run/flatpak/pulse", 0o755)?;
            require_mode(crate::permissions::APPLICATION_PULSE_CONFIG_PATH, 0o444)?;
            if fs::read_to_string(crate::permissions::APPLICATION_PULSE_CONFIG_PATH)?
                != crate::permissions::APPLICATION_PULSE_CONFIG
            {
                return Err(io::Error::other(
                    "private PulseAudio client configuration changed after mounting",
                ));
            }
            if fs::read_link(crate::permissions::APPLICATION_PULSE_SOCKET_PATH)?
                != Path::new("server/native")
            {
                return Err(io::Error::other(
                    "private PulseAudio endpoint alias changed after mounting",
                ));
            }
            let socket = fs::metadata(crate::permissions::APPLICATION_PULSE_SOCKET_PATH)?;
            if !socket.file_type().is_socket() {
                return Err(io::Error::other(
                    "private PulseAudio endpoint is not a socket",
                ));
            }
            if let Some(mode) = pulse_socket_mode {
                require_mode(crate::permissions::APPLICATION_PULSE_SOCKET_PATH, mode)?;
            }
            require_mount(
                &mountinfo,
                "/run/flatpak/pulse/server",
                None,
                &["ro", "nosuid", "nodev", "noexec"],
                &["rw"],
            )?;
            require_mount(
                &mountinfo,
                "/run/flatpak",
                None,
                &["ro", "nosuid", "nodev", "noexec"],
                &["rw"],
            )?;
            require_read_only_mount("/run/flatpak", token)?;
            require_read_only_mount("/run/flatpak/pulse", token)?;
        }
        let application_runtime = format!("{user_runtime}/{}", crate::authority::RUNTIME_ROOT_NAME);
        require_mode(&application_runtime, 0o700)?;
        require_mode("/home/td", 0o700)?;
        require_mount(
            &mountinfo,
            &application_runtime,
            None,
            &["rw", "nosuid", "nodev", "noexec"],
            &["ro"],
        )?;
        require_mount_super_option(&mountinfo, "/run", "size=65536k")?;
        require_writable_directory(&application_runtime, token)?;
        require_writable_directory("/home/td", token)?;
        require_read_only_mount("/app", token)?;
        for filesystem in filesystems {
            require_grant_mount_policy(&mountinfo, filesystem)?;
            match (filesystem.source_kind, filesystem.read_only) {
                (FilesystemSourceKind::Directory, true) => {
                    require_read_only_mount(
                        filesystem
                            .target
                            .to_str()
                            .ok_or_else(|| io::Error::other("filesystem target is not UTF-8"))?,
                        token,
                    )?;
                }
                (FilesystemSourceKind::Directory, false) => {
                    require_writable_directory(
                        filesystem
                            .target
                            .to_str()
                            .ok_or_else(|| io::Error::other("filesystem target is not UTF-8"))?,
                        token,
                    )?;
                }
                (FilesystemSourceKind::File, true) => {}
                (FilesystemSourceKind::File, false) => {
                    require_writable_file(&filesystem.target)?;
                }
            }
        }
    } else {
        require_names("/tmp", &["td-jail-reaper-probe"])?;
        require_mount(
            &mountinfo,
            REAPER_PROBE_PATH,
            None,
            &["ro", "nosuid", "nodev"],
            &["rw", "noexec"],
        )?;
    }

    if OpenOptions::new()
        .write(true)
        .create_new(true)
        .open("/root-write-probe")
        .is_ok()
    {
        return Err(io::Error::other("fresh root remained writable"));
    }
    if OpenOptions::new()
        .write(true)
        .create_new(true)
        .open("/dev/write-probe")
        .is_ok()
    {
        return Err(io::Error::other("fresh /dev remained mutable"));
    }
    require_stage2_capabilities()
}

/// The readback of [`mount_runtime_tree`].
fn require_runtime_tree(
    mountinfo: &str,
    token: &[u8; TOKEN_LEN],
    aliases: &[(&str, &str)],
) -> io::Result<()> {
    require_runtime_aliases(aliases)?;
    require_mount(
        mountinfo,
        RUNTIME_ROOT,
        None,
        &["ro", "nosuid", "nodev"],
        &["rw", "noexec"],
    )?;
    require_read_only_mount(RUNTIME_ROOT, token)
}

fn require_runtime_aliases(aliases: &[(&str, &str)]) -> io::Result<()> {
    for (name, expected_target) in aliases {
        let alias = PathBuf::from("/").join(name);
        let alias_error = |action: &str, error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "{action} runtime alias {} to {expected_target}: {error}",
                    alias.display()
                ),
            )
        };
        let metadata =
            fs::symlink_metadata(&alias).map_err(|error| alias_error("inspect", error))?;
        if !metadata.file_type().is_symlink() {
            return Err(io::Error::other(format!(
                "runtime alias {} is not a symbolic link to {expected_target}",
                alias.display()
            )));
        }
        let actual_target = fs::read_link(&alias).map_err(|error| alias_error("read", error))?;
        if actual_target.as_os_str() != OsStr::new(expected_target) {
            return Err(io::Error::other(format!(
                "runtime alias {} points to {}, expected {expected_target}",
                alias.display(),
                actual_target.display()
            )));
        }
        let target_metadata = fs::metadata(expected_target)
            .map_err(|error| alias_error("inspect target for", error))?;
        if !target_metadata.file_type().is_dir() {
            return Err(io::Error::other(format!(
                "runtime alias {} target {expected_target} is not a directory",
                alias.display()
            )));
        }
    }
    Ok(())
}

fn require_empty_child_capabilities() -> io::Result<()> {
    let empty = sys::CapabilitySets {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    };
    let last = last_capability()?;
    if sys::capabilities()? != empty {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "reaper probe inherited a live capability",
        ));
    }
    require_ambient(last, 0)?;
    require_empty_bounding(last)?;
    let status = fs::read_to_string("/proc/self/status")?;
    require_capability_rows(&status, empty, 0, 0)?;
    require_runtime_confinement()
}

pub fn run_reaper_child() -> io::Result<()> {
    run_descendant_parent(REAPER_ORPHAN_ARG)
}

pub fn run_survivor_child() -> io::Result<()> {
    run_descendant_parent(SURVIVOR_ORPHAN_ARG)
}

fn run_descendant_parent(orphan_argument: &str) -> io::Result<()> {
    if std::process::id() == 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "reaper child unexpectedly became PID 1",
        ));
    }
    require_empty_child_capabilities()?;
    let child = Command::new(REAPER_PROBE_PATH)
        .arg(orphan_argument)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| io::Error::other(format!("spawn zero-capability reaper orphan: {e}")))?;
    writeln!(io::stdout(), "{}", child.id())?;
    // Return without waiting so the grandchild reparents to PID 1.
    drop(child);
    Ok(())
}

pub fn run_reaper_orphan() -> io::Result<()> {
    run_descendant_orphan(Duration::from_millis(100))
}

pub fn run_survivor_orphan() -> io::Result<()> {
    run_descendant_orphan(SURVIVOR_PROBE_LIFETIME)
}

fn run_descendant_orphan(lifetime: Duration) -> io::Result<()> {
    if std::process::id() == 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "reaper orphan unexpectedly became PID 1",
        ));
    }
    require_empty_child_capabilities()?;
    std::thread::sleep(lifetime);
    Ok(())
}

fn read_reported_pid(reader: impl Read, role: &str) -> io::Result<i32> {
    let mut report = String::new();
    reader.take(33).read_to_string(&mut report)?;
    let encoded = report
        .strip_suffix('\n')
        .ok_or_else(|| io::Error::other(format!("{role} report lacks its line terminator")))?;
    if encoded.is_empty() || !encoded.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(io::Error::other(format!(
            "{role} returned an invalid PID: {report:?}"
        )));
    }
    encoded
        .parse::<i32>()
        .map_err(|e| io::Error::other(format!("{role} PID is invalid: {e}")))
}

fn probe_pid1_lifecycle() -> io::Result<()> {
    let mut child = Command::new(REAPER_PROBE_PATH)
        .arg(REAPER_CHILD_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| io::Error::other(format!("spawn zero-capability reaper child: {e}")))?;
    let deadline = Instant::now() + REAPER_TIMEOUT;
    let direct_pid = i32::try_from(child.id())
        .map_err(|e| io::Error::other(format!("reaper child PID is invalid: {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("reaper child stdout pipe was not created"))?;
    // The oracle must collect both descendants through wait4(-1).
    drop(child);

    let mut reaped = BTreeSet::new();
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "PID 1 did not empty the probe child table before the deadline: {reaped:?}"
            )));
        }
        match sys::wait_any(true)? {
            sys::Reaped::Child { pid, status } => {
                if status != 0 {
                    return Err(io::Error::other(format!(
                        "reaper probe child {pid} returned raw status {status:#x}"
                    )));
                }
                if !reaped.insert(pid) || reaped.len() > 2 {
                    return Err(io::Error::other(format!(
                        "PID 1 reaped an invalid initial child set {reaped:?}"
                    )));
                }
            }
            sys::Reaped::NotYet => std::thread::sleep(REAPER_POLL),
            sys::Reaped::NoChildren => break,
        }
    }

    // ECHILD guarantees no descendant can retain the report pipe writer.
    let orphan_pid = read_reported_pid(stdout, "reaper orphan")?;
    if direct_pid <= 1 || orphan_pid <= 1 || direct_pid == orphan_pid {
        return Err(io::Error::other(format!(
            "reaper probe PIDs are direct={direct_pid}, orphan={orphan_pid}"
        )));
    }
    let expected = BTreeSet::from([direct_pid, orphan_pid]);
    if reaped != expected {
        return Err(io::Error::other(format!(
            "PID 1 reaped {reaped:?}, expected {expected:?}"
        )));
    }
    probe_pid1_survivor_cleanup()
}

fn probe_pid1_survivor_cleanup() -> io::Result<()> {
    let term_pid = spawn_survivor_orphan("TERM survivor")?;
    let term_reaped = terminate_and_reap_survivors()?;
    require_single_survivor_signal(&term_reaped, term_pid, sys::SIGTERM, "TERM cleanup")?;

    let kill_pid = spawn_survivor_orphan("KILL survivor")?;
    let mut kill_reaped = SurvivorReap::default();
    let outcome = reap_survivors_until(
        Instant::now() + SURVIVOR_KILL_TIMEOUT,
        &mut kill_reaped,
        true,
    )?;
    if outcome != DrainOutcome::Drained {
        return Err(io::Error::other(format!(
            "survivor KILL probe missed ECHILD before its deadline: {kill_reaped:?}"
        )));
    }
    require_single_survivor_signal(&kill_reaped, kill_pid, sys::SIGKILL, "KILL cleanup")
}

fn spawn_survivor_orphan(role: &str) -> io::Result<i32> {
    let mut child = Command::new(REAPER_PROBE_PATH)
        .arg(SURVIVOR_CHILD_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| io::Error::other(format!("spawn {role} parent: {e}")))?;
    let deadline = Instant::now() + REAPER_TIMEOUT;
    let direct_pid = i32::try_from(child.id())
        .map_err(|e| io::Error::other(format!("survivor child PID is invalid: {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("survivor child stdout pipe was not created"))?;
    drop(child);

    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "PID 1 did not reap the {role} parent before the deadline"
            )));
        }
        match sys::wait_any(true)? {
            sys::Reaped::Child { pid, status } if pid == direct_pid && status == 0 => break,
            sys::Reaped::Child { pid, status } => {
                return Err(io::Error::other(format!(
                    "{role} probe reaped unexpected child {pid} with raw status {status:#x}"
                )));
            }
            sys::Reaped::NotYet => std::thread::sleep(REAPER_POLL),
            sys::Reaped::NoChildren => {
                return Err(io::Error::other(format!(
                    "{role} parent disappeared without a wait status"
                )));
            }
        }
    }

    // run_descendant_parent gives the orphan /dev/null, so the reaped parent
    // was the report pipe's only writer.
    let orphan_pid = read_reported_pid(stdout, role)?;
    if direct_pid <= 1 || orphan_pid <= 1 || direct_pid == orphan_pid {
        return Err(io::Error::other(format!(
            "{role} PIDs are direct={direct_pid}, orphan={orphan_pid}"
        )));
    }
    Ok(orphan_pid)
}

fn require_single_survivor_signal(
    reaped: &SurvivorReap,
    expected_pid: i32,
    expected_signal: i32,
    role: &str,
) -> io::Result<()> {
    let observed = reaped
        .sole_child
        .and_then(|(pid, status)| sys::wait_signal(status).map(|signal| (pid, signal)));
    if reaped.count != 1 || observed != Some((expected_pid, expected_signal)) {
        return Err(io::Error::other(format!(
            "{role} reaped {reaped:?}, expected PID {expected_pid} by signal {expected_signal}"
        )));
    }
    Ok(())
}

pub fn spawn_application_session<I>(argv0: OsString, arguments: I) -> io::Result<()>
where
    I: IntoIterator<Item = OsString>,
{
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command
        .arg(APPLICATION_SESSION_ARG)
        .arg(std::process::id().to_string())
        .arg(argv0)
        .args(arguments);
    let status = command.status().map_err(|error| {
        io::Error::other(format!("spawn application containment bootstrap: {error}"))
    })?;
    if status.success() {
        Ok(())
    } else if let Some(code) = status.code() {
        std::process::exit(code)
    } else if let Some(signal) = status.signal() {
        std::process::exit(128_i32.saturating_add(signal))
    } else {
        Err(io::Error::other(format!(
            "application launch ended without an exit status: {status}"
        )))
    }
}

pub fn contain_application_session(expected_parent: u32) -> io::Result<()> {
    sys::set_parent_death_signal()?;
    let before = fs::read_to_string("/proc/self/stat")?;
    require_direct_parent(expected_parent, &before)?;
    let containment = process_containment(&before)?;
    // A fresh slave needs this child to lead its own session before TIOCSCTTY.
    if containment.terminal == 0
        && containment.process_group == expected_parent
        && !std::io::IsTerminal::is_terminal(&std::io::stdin())
    {
        let after = fs::read_to_string("/proc/self/stat")?;
        return require_supervised_group("application launcher", expected_parent, &after);
    }
    let session = sys::start_new_session()?;
    let after = fs::read_to_string("/proc/self/stat")?;
    require_detached_session("application launcher", session, &after)
}

/// One live stage-1/stage-2 pair and the handles stage 1 must keep to hold it
/// that way.
struct ProbeInstance {
    child: Child,
    /// The proof pipe's write end (applications/jail.md). Stage 2's liveness watcher reads the
    /// other end, so CLOSING this is how stage 1 says "I am gone" — and applications/testing.md
    /// the stage-1 teardown check is the proof that stage 1 dying says it too. A role that
    /// drops this has ended its own instance.
    proof_writer: io::PipeWriter,
    stage2_output: io::PipeReader,
}

/// The namespace transition `--probe-transition` and applications/testing.md stage-1 teardown check
/// share.
///
/// One function rather than two because the stage-1 teardown check's whole claim is about what
/// stage 1's death does to a REAL transition: a kill-reaps role that built
/// its instance a little differently would be proving the property about
/// something the production path does not have.
///
/// Returns with the token already through the pipe, so stage 2 is released
/// and running. The caller decides what to do with the write end, which is
/// the only thing the two roles disagree about.
fn start_probe_instance(
    stage2_action: &str,
    application_cgroup: &ManagedCgroup,
) -> io::Result<ProbeInstance> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail requires the nonzero application identity",
        ));
    }
    let before = NamespaceSnapshot::read()?;
    let token = random_token()?;
    let executable = std::env::current_exe()?;
    let cleanup_descriptor = application_cgroup.keepalive_descriptor()?;
    let stage2_cgroup = match stage2_action {
        STAGE2_PROBE_ARG => None,
        STAGE2_KILL_HOLD_ARG => Some(application_cgroup.membership()?.to_string()),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported probe stage-2 action",
            ));
        }
    };

    sys::unshare_namespaces(true)?;
    install_identity_maps(identity, identity)?;
    NamespaceSnapshot::read()?.require_application_change(&before, true)?;
    sys::bring_up_loopback()
        .map_err(|e| io::Error::other(format!("bring up isolated loopback: {e}")))?;
    let test_leak = install_test_leak_if_requested()?;
    close_inherited_descriptors(cleanup_descriptor.as_slice())?;
    if let Some(descriptor) = test_leak {
        require_descriptor_closed(descriptor)?;
    }
    let admission = crate::allocation::Alloc::UNLIMITED;
    prepare_mount_plan(&admission, identity, &executable, None, &[], None)?;
    prepare_capability_bridge()?;

    let (proof_reader, mut proof_writer) = io::pipe()?;
    let (stage2_output, stage2_writer) = io::pipe()?;
    let stage2_error_writer = stage2_writer.try_clone()?;
    let mut command = Command::new(executable);
    command
        .arg(STAGE2_ARG)
        .arg(encode_token(&token))
        .arg(identity.uid.to_string())
        .arg(identity.gid.to_string())
        .arg(identity.uid.to_string())
        .arg(identity.gid.to_string())
        .arg(stage2_action);
    if let Some(membership) = &stage2_cgroup {
        command.arg(membership);
    }
    command
        .stdin(Stdio::from(proof_reader))
        .stdout(Stdio::from(stage2_writer))
        .stderr(Stdio::from(stage2_error_writer));
    let mut child = command.spawn()?;
    drop(command);

    if let Err(error) = require_child_pid_namespace_changed(&before, child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    if let Err(error) = application_cgroup.attach(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::new(
            error.kind(),
            format!("attach probe stage 2 to its application cgroup: {error}"),
        ));
    }

    if let Err(error) = proof_writer.write_all(&token) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(ProbeInstance {
        child,
        proof_writer,
        stage2_output,
    })
}

pub fn probe_transition() -> io::Result<()> {
    let application_cgroup = ManagedCgroup::disabled();
    let ProbeInstance {
        mut child,
        proof_writer,
        stage2_output,
    } = start_probe_instance(STAGE2_PROBE_ARG, &application_cgroup)?;
    // This action's stage 2 runs to completion and is read to EOF, so the
    // proof pipe has done its whole job once the token is through. The
    // kill-reaps role is the one for which holding it open is the point.
    drop(proof_writer);

    let expected = format!("{STAGE2_MARKER} pid=1\n");
    let mut response = Vec::new();
    if let Err(error) = stage2_output
        .take((STAGE2_OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut response)
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    if response.len() > STAGE2_OUTPUT_LIMIT {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("stage-2 output exceeded 4096 bytes"));
    }
    let status = child.wait()?;
    let response = String::from_utf8(response)
        .map_err(|e| io::Error::other(format!("stage-2 output is not UTF-8: {e}")))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "stage 2 refused the namespace transition: {}: {}",
            status,
            response.trim()
        )));
    }
    if response != expected {
        return Err(io::Error::other(format!(
            "stage 2 returned an unexpected transition response: {response:?}"
        )));
    }
    writeln!(io::stdout(), "{TRANSITION_MARKER} pid=1")
}

/// What the applications/testing.md stage-1 teardown check driver saw, so its diagnostic can name
/// it.
struct KillReapsObservation {
    stage1: u32,
    stage2: u32,
    descendant: u32,
    descendant_namespace_pid: u32,
    waited: Duration,
    cgroup_membership: String,
}

/// applications/testing.md stage-1 teardown check: `kill -KILL` of stage 1 reaps the whole
/// instance.
///
/// The driver spawns the stage-1 role, learns stage 2's host pid from it,
/// resolves the descendant's host pid itself by walking its own `/proc`,
/// SIGKILLs stage 1, and then waits for BOTH to stop executing. The only
/// signal it sends goes to stage 1, so what happens to the other two is a
/// consequence of the teardown rather than of anything the driver did.
///
/// Note the verb, because an earlier version of this paragraph got it
/// wrong twice. The claim is NOT that the driver could not signal them:
/// a process in an ancestor pid namespace with a matching uid can signal
/// by host pid, and the driver holds both pids precisely so it can watch
/// them. The claim is that this code does not.
///
/// The descendant is what makes it "the whole instance" rather than
/// "stage 2": the driver never spawned it, stage 2 did, inside the
/// namespace.
///
/// The instance uses the production detached cleanup watcher and a dedicated
/// `td-jail-cleanup-*` leaf. That avoids Firefox's one-active-instance rule
/// while proving applications/jail.md's other teardown sentence: both stage 2 and its child are
/// observed in the leaf before the kill, and success waits for the watcher to
/// remove that populated leaf after the keepalive dies with stage 1.
pub fn probe_kill_reaps() -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the kill-reaps probe requires the nonzero application identity",
        ));
    }
    let watchdog = start_probe_watchdog("the kill-reaps driver")?;
    let executable = std::env::current_exe()?;
    let instance = instance_name(KILL_REAPS_APPLICATION)?;
    let membership = cgroup::membership_for_instance(&instance, identity.uid)?;
    let mut stage1 = Command::new(executable)
        .arg(KILL_REAPS_STAGE1_ARG)
        .arg(std::process::id().to_string())
        .arg(&instance)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| io::Error::other(format!("spawn the kill-reaps stage-1 role: {e}")))?;
    // Taken before anything can fail, so the cleanup below covers every
    // path out of this function. As a `?` after the spawn this was the one
    // early return that left a held stage 1 running for its whole ceiling.
    let Some(mut reports) = stage1.stdout.take() else {
        let _ = stage1.kill();
        let _ = stage1.wait();
        return Err(io::Error::other(
            "kill-reaps stage-1 stdout pipe was not created",
        ));
    };
    let observed = observe_kill_reaps(&mut stage1, &mut reports, &membership, &watchdog);
    // For the paths that failed BEFORE the kill: the stage-1 role holds its
    // instance open on purpose, so an early return that left it running
    // would leak a held jail into the rest of the boot. `Child::kill` after
    // a successful observation is a no-op that reports an error, which is
    // why this discards the result rather than reading it.
    let _ = stage1.kill();
    let _ = stage1.wait();
    let observed = observed?;
    drop(watchdog);
    writeln!(
        io::stdout(),
        "TD-JAIL-KILL-REAPS stage-1={} stage-2={} descendant={} \
         descendant-namespace-pid={} cgroup={} waited-ms={}",
        observed.stage1,
        observed.stage2,
        observed.descendant,
        observed.descendant_namespace_pid,
        observed.cgroup_membership,
        observed.waited.as_millis()
    )?;
    writeln!(io::stdout(), "{KILL_REAPS_MARKER}")
}

/// Takes the report stream separately from the process rather than reading
/// `stage1.stdout` itself, so a caller can drive it over a helper reporting
/// on a different descriptor.
///
/// No host test does: one was written and could not survive libtest, which
/// runs tests off the main thread while `CLONE_NEWUSER` demands a
/// single-threaded caller. So this function's own composition -- that it
/// calls the shape check and the signal check at all -- is pinned in the
/// td-jail recipe's source assertions rather than by a test, the same way
/// the crate pins its other orderings the compiler cannot express.
fn observe_kill_reaps(
    stage1: &mut Child,
    reports: &mut impl Read,
    cgroup_membership: &str,
    watchdog: &ProbeWatchdog,
) -> io::Result<KillReapsObservation> {
    let report = read_report_line(reports, "the kill-reaps stage-1 role")?;
    let (stage2, namespace_pid) = parse_kill_reaps_report(&report)?;
    // Resolved HERE, not in stage 1. The driver never unshares, so this is
    // the last process in the chain that still sees the host's `/proc`.
    let descendant = find_jailed_descendant(stage2, namespace_pid)?;
    // Everything up to the kill runs first, so a failure here reports what
    // the probe could not establish rather than blaming the teardown for it.
    let before_stage2 = require_live("stage 2", stage2)?;
    let before_descendant = require_live("the jailed descendant", descendant)?;
    require_instance_shape(stage2, descendant, before_stage2, before_descendant)?;
    cgroup::require_process_membership(stage2, cgroup_membership)?;
    cgroup::require_process_membership(descendant, cgroup_membership)?;

    // Read both witnesses again, as late as possible. An instance that
    // ended ITSELF between the reads above and the kill below would leave
    // exactly the evidence a successful teardown leaves, and the probe
    // would credit the kill for it. This does not close that window --
    // nothing available here can, since the two events are only ordered in
    // time and not causally observable -- but it shrinks it to the gap
    // between two adjacent statements, from a gap that had the whole shape
    // check in it.
    let confirm_stage2 = require_live("stage 2", stage2)?;
    let confirm_descendant = require_live("the jailed descendant", descendant)?;
    require_instance_shape(stage2, descendant, confirm_stage2, confirm_descendant)?;
    cgroup::require_process_membership(stage2, cgroup_membership)?;
    cgroup::require_process_membership(descendant, cgroup_membership)?;
    if confirm_stage2.starttime != before_stage2.starttime
        || confirm_descendant.starttime != before_descendant.starttime
    {
        return Err(io::Error::other(
            "the instance's pids were reused between the two readings, so the processes about \
             to be measured are not the ones that were checked",
        ));
    }

    watchdog.begin_teardown()?;
    let stage1_pid = stage1.id();
    // The one kill, and the reason this probe spawns stage 1 rather than
    // finding one: `Child::kill` is safe std and sends exactly SIGKILL.
    stage1.kill()?;
    require_killed_by_signal(stage1.wait()?)?;

    let started = Instant::now();
    let deadline = started + KILL_REAPS_TIMEOUT;
    loop {
        let stage2_gone = is_gone(stage2, before_stage2.starttime)?;
        let descendant_gone = is_gone(descendant, before_descendant.starttime)?;
        if stage2_gone && descendant_gone {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "SIGKILL of stage 1 ({stage1_pid}) did not reap the whole instance within \
                 {KILL_REAPS_TIMEOUT:?}: stage 2 ({stage2}) is {}, its jailed descendant \
                 ({descendant}) is {}",
                if stage2_gone { "gone" } else { "still live" },
                if descendant_gone {
                    "gone"
                } else {
                    "still live"
                },
            )));
        }
        std::thread::sleep(KILL_REAPS_POLL);
    }
    cgroup::wait_until_removed(cgroup_membership, KILL_REAPS_CGROUP_TIMEOUT)?;
    Ok(KillReapsObservation {
        stage1: stage1_pid,
        stage2,
        descendant,
        descendant_namespace_pid: before_descendant.namespace_pid,
        waited: started.elapsed(),
        cgroup_membership: cgroup_membership.to_string(),
    })
}

/// What the two readings must say before killing stage 1 means anything.
///
/// Separate from the driver because a namespace the host cannot create is
/// exactly the thing these branches are about: `--probe-transition` cannot
/// run outside the target either, so without this every one of these
/// rejections would first be exercised by a td-vmm boot, and would show up
/// there as a boot failure rather than as a named wrong assumption.
fn require_instance_shape(
    stage2: u32,
    descendant: u32,
    stage2_process: cgroup::HostProcess,
    descendant_process: cgroup::HostProcess,
) -> io::Result<()> {
    // Alive, not merely present. A process that has already exited still
    // has a `/proc` entry until someone waits for it, and watching such a
    // one "go" proves nothing about the kill -- it was gone before it.
    for (role, pid, process) in [
        ("stage 2", stage2, stage2_process),
        ("the jailed descendant", descendant, descendant_process),
    ] {
        if process.state == 'Z' {
            return Err(io::Error::other(format!(
                "{role} ({pid}) had already exited before the kill, so its disappearance \
                 would not be evidence about one"
            )));
        }
    }
    if descendant_process.parent != stage2 {
        return Err(io::Error::other(format!(
            "the reported descendant {descendant} is a child of {}, not of stage 2 ({stage2})",
            descendant_process.parent
        )));
    }
    if stage2_process.namespace_pid != 1 {
        return Err(io::Error::other(format!(
            "the reported stage 2 ({stage2}) answers to pid {} inside its own namespace, not 1",
            stage2_process.namespace_pid
        )));
    }
    // A descendant whose innermost pid is its host pid is in no namespace of
    // its own, so its death would prove nothing about namespace teardown —
    // and this is the check that fails if the whole instance was built
    // outside a pid namespace by mistake.
    if descendant_process.namespace_pid == descendant || descendant_process.namespace_pid <= 1 {
        return Err(io::Error::other(format!(
            "the reported descendant {descendant} answers to pid {} inside its own namespace, \
             so it is not inside the jail's",
            descendant_process.namespace_pid
        )));
    }
    Ok(())
}

/// Stage 1 must have died BY the probe's signal, not on its own.
///
/// A stage 1 that was already leaving proves nothing about killing one, and
/// without this the probe would count it: the pids vanish either way, so
/// every check after it would pass on evidence about the wrong event.
///
/// Its own function because reaching this line for real needs an instance
/// the host cannot build, while an `ExitStatus` from a killed child is
/// something the host can produce exactly.
fn require_killed_by_signal(status: ExitStatus) -> io::Result<()> {
    if status.signal() == Some(sys::SIGKILL) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "the kill-reaps stage-1 role ended as {status}, not by SIGKILL — it exited on its \
         own, so nothing measured after it would be about what killing it does"
    )))
}

/// Whether the process this pid named at `starttime` is gone.
///
/// Three ways, and the probe needs all three because only the first is the
/// obvious one:
///
/// - its `/proc` entry is gone;
/// - the pid came back with a different start time, so it is a DIFFERENT
///   process and the one being measured is gone. Without this the probe
///   would wait out its deadline on pid reuse in a busy boot and report a
///   teardown that never failed;
/// - it is a ZOMBIE. Stage 2 is orphaned the moment stage 1 dies, so
///   whether it lingers in `Z` depends on how quickly whichever process
///   adopts it gets round to waiting — which is not a property of the
///   teardown under test. A zombie has exited and holds nothing, so
///   counting it as live would fail this probe for someone else's
///   scheduling. `killing_the_waiting_parent_kills_the_detached_application_session`
///   reads the same field for the same reason.
fn is_gone(pid: u32, starttime: u64) -> io::Result<bool> {
    Ok(cgroup::host_process(pid)?
        .is_none_or(|process| process.starttime != starttime || process.state == 'Z'))
}

fn require_live(role: &str, pid: u32) -> io::Result<cgroup::HostProcess> {
    if pid <= 1 {
        return Err(io::Error::other(format!(
            "the kill-reaps stage-1 role reported {pid} for {role}"
        )));
    }
    cgroup::host_process(pid)?
        .ok_or_else(|| io::Error::other(format!("{role} ({pid}) was already gone before the kill")))
}

/// Parse stage 1's report: stage 2's HOST pid, then the descendant's
/// NAMESPACE pid.
///
/// The two are not interchangeable and the second is not a host pid at all.
/// Stage 1 cannot supply a host pid for the descendant -- see the comment in
/// `run_kill_reaps_stage_1` -- so the driver resolves that itself, using this
/// namespace pid as the cross-check.
fn parse_kill_reaps_report(report: &str) -> io::Result<(u32, u32)> {
    let mut fields = report.split(' ');
    let stage2 = parse_reported_pid(fields.next(), "stage 2")?;
    let namespace_pid = parse_reported_pid(fields.next(), "the jailed descendant's namespace")?;
    if fields.next().is_some() {
        return Err(io::Error::other(format!(
            "the kill-reaps stage-1 role reported more than two values: {report:?}"
        )));
    }
    // Pid 1 of the jail is stage 2. A descendant reported as pid 1 is stage 2
    // named twice, and the whole point of the descendant is that it is a
    // SECOND process, so this is refused rather than measured.
    if namespace_pid <= 1 {
        return Err(io::Error::other(format!(
            "the kill-reaps stage-1 role reported the descendant as namespace pid \
             {namespace_pid}, which is stage 2 itself rather than a process it spawned: \
             {report:?}"
        )));
    }
    Ok((stage2, namespace_pid))
}

fn parse_reported_pid(field: Option<&str>, role: &str) -> io::Result<u32> {
    let field = field
        .ok_or_else(|| io::Error::other(format!("the kill-reaps report has no pid for {role}")))?;
    if field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(io::Error::other(format!(
            "the kill-reaps report gave {role} an invalid pid: {field:?}"
        )));
    }
    field
        .parse::<u32>()
        .map_err(|error| io::Error::other(format!("the kill-reaps {role} pid is invalid: {error}")))
}

/// Read one newline-terminated report from a writer that stays alive after it.
///
/// A byte at a time, because both usual shapes are wrong here: `read_to_end`
/// waits for an EOF that arrives only when the process being measured dies,
/// and a buffered fill blocks for bytes that are not coming.
fn read_report_line(reader: &mut impl Read, role: &str) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::other(format!(
                    "{role} closed its report without a line terminator"
                )));
            }
            Ok(_) if byte[0] == b'\n' => {
                return String::from_utf8(line).map_err(|error| {
                    io::Error::other(format!("{role} report is not UTF-8: {error}"))
                });
            }
            Ok(_) => {
                if line.len() as u64 >= KILL_REAPS_REPORT_LIMIT {
                    return Err(io::Error::other(format!(
                        "{role} report exceeded {KILL_REAPS_REPORT_LIMIT} bytes"
                    )));
                }
                line.push(byte[0]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// applications/testing.md stage-1 teardown check's stage 1: build a real instance, name it to the
/// driver, then hold the proof pipe open and wait to be killed.
///
/// It reports ONE host pid and ONE namespace pid, and the asymmetry is the
/// whole point. Stage 2's host pid is usable because
/// `unshare(CLONE_NEWPID)` does not move the caller: stage 1 stays in the
/// outer namespace, so the pid `Command::spawn` handed it is one the driver
/// can look up in `/proc`. applications/jail.md says the same thing about the pid stage 1
/// registers with the broker.
///
/// The descendant's is a NAMESPACE pid, because stage 1 has no way to learn
/// its host one. By the time stage 2 reports, stage 2 has pivoted -- in the
/// mount namespace stage 1 created and shares -- and `pivot_root(2)` re-roots
/// every process in it, so stage 1's `/proc` is the jail's. The driver
/// resolves the host pid itself, and this is the cross-check it resolves it
/// against.
pub fn run_kill_reaps_stage_1(expected_parent: u32, instance: &str) -> io::Result<()> {
    // Before anything else, and this is not only tidiness. Stage 1 inherits
    // the driver's stderr, which under the boot leg is the pipe a `$(...)`
    // substitution is reading -- so a stage 1 that outlives the driver
    // holds that substitution open on a probe that has already finished.
    // The driver's watchdog exits without killing anything, which is
    // exactly the path that would do it.
    //
    // It is also the ONLY bound this role has, and it has to be, because
    // stage 1 cannot run a watchdog thread at all. `CLONE_NEWUSER` refuses a
    // multi-threaded caller, so no thread may exist BEFORE the unshare; and
    // after `unshare(CLONE_NEWPID)` the kernel refuses `CLONE_THREAD` while
    // a task's `pid_ns_for_children` differs from its active pid namespace,
    // which for an unshared-but-not-yet-forked task it always does. There is
    // no moment in between. So the driver holds the only deadline and this
    // signal carries it here: when the driver's watchdog exits, stage 1 dies
    // with it, and stage 1 dying is what tears the instance down.
    sys::set_parent_death_signal()?;
    // Armed, then CHECKED, because `PR_SET_PDEATHSIG` is not retroactive: a
    // driver that died between this process's exec and the line above sends
    // nothing, and an orphaned stage 1 holds the boot leg's command
    // substitution open for the rest of its life -- the exact hang the
    // signal was added to prevent. This is the same arm-then-check the
    // application launcher does. Read before the unshare, while `/proc` is
    // still the host's and this pid still means what the driver meant.
    let stat = fs::read_to_string("/proc/self/stat")?;
    let observed = process_containment(&stat)?.parent;
    if observed != expected_parent {
        return Err(io::Error::other(format!(
            "the kill-reaps stage-1 role expected the driver ({expected_parent}) as its \
             parent and read {observed}, so the driver is already gone and nothing is \
             waiting for the instance this would build"
        )));
    }
    cgroup::validate_instance_for_application(instance, KILL_REAPS_APPLICATION)?;
    let identity = current_identity()?;
    let executable = std::env::current_exe()?;
    let limits = ResolvedResourceLimits::from_stage2(
        crate::permissions::DEFAULT_MEMORY_HIGH_BYTES,
        crate::permissions::DEFAULT_MEMORY_MAX_BYTES,
        crate::permissions::DEFAULT_PIDS_MAX,
        crate::permissions::DEFAULT_CPU_QUOTA_USEC,
        crate::permissions::DEFAULT_CPU_PERIOD_USEC,
    )?;
    let application_cgroup = ManagedCgroup::create(&executable, instance, limits, identity, false)?;
    let ProbeInstance {
        child,
        proof_writer,
        mut stage2_output,
    } = start_probe_instance(STAGE2_KILL_HOLD_ARG, &application_cgroup)?;
    let stage2 = child.id();
    let hold = read_report_line(&mut stage2_output, "the held stage 2")?;
    let namespace_pid = parse_stage2_hold(&hold)?;
    // Report, do not resolve. Stage 1 shares the mount namespace that stage
    // 2 pivots in -- stage 2 unshares nothing -- and `pivot_root(2)` re-roots
    // EVERY process in that namespace, stage 1 included. So by the time this
    // hold line arrives, stage 1's `/proc` is no longer the host's: it is the
    // jail's procfs, bound to the new pid namespace, holding stage 2 as pid 1
    // and the descendant and nothing else.
    //
    // An earlier version walked `/proc` HERE for a host pid. A host run of it
    // read exactly those two namespace entries, found nothing whose parent
    // was stage 2's host pid, and reported that stage 2 had never spawned a
    // descendant. The driver never unshares and still holds the host view, so
    // that walk belongs there; stage 1 forwards only what it alone knows --
    // stage 2's host pid, and the namespace pid stage 2 named itself.
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{stage2} {namespace_pid}")?;
    stdout.flush()?;
    drop(stdout);
    // Held to the end of the process on purpose: `proof_writer` is the pipe
    // whose closing tears the instance down, `child` is the stage 2 this role
    // must not reap, and `application_cgroup` owns the real cleanup keepalive.
    // Dying is what releases them, which is the whole experiment.
    let held = (child, proof_writer, application_cgroup);
    let outcome = hold_until_reaped("the kill-reaps stage-1 role");
    drop(held);
    outcome
}

fn parse_stage2_hold(line: &str) -> io::Result<u32> {
    let prefix = format!("{STAGE2_HOLD_MARKER} descendant=");
    let namespace_pid = line.strip_prefix(&prefix).ok_or_else(|| {
        io::Error::other(format!(
            "the held stage 2 reported {line:?}, not {prefix:?}"
        ))
    })?;
    if namespace_pid.is_empty() || !namespace_pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(io::Error::other(format!(
            "the held stage 2 reported an invalid descendant pid: {namespace_pid:?}"
        )));
    }
    namespace_pid.parse::<u32>().map_err(|error| {
        io::Error::other(format!(
            "the held stage 2 descendant pid is invalid: {error}"
        ))
    })
}

/// The host pid of stage 2's one child, cross-checked against the pid stage 2
/// knows it by.
///
/// The `NSpid` check is what makes this an identification rather than a
/// guess: stage 2 reported a number from inside the namespace and this
/// resolves a number outside it, so a walk that landed on the wrong process
/// fails here instead of being killed and counted.
///
/// A `/proc` entry that cannot be read is skipped rather than refused,
/// which is safe for the case this probe actually has: stage 2 spawns
/// exactly one child, so missing it leaves none and the probe fails. It is
/// NOT safe in general -- were stage 2 ever to have two children and one of
/// them unreadable, this would find the other and accept it. The
/// exactly-one requirement below is what would otherwise have caught that,
/// so the two are load-bearing together rather than separately.
fn find_jailed_descendant(stage2: u32, namespace_pid: u32) -> io::Result<u32> {
    let mut children = Vec::new();
    let mut seen = 0usize;
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        seen = seen.saturating_add(1);
        if seen > MAX_PROC_SCAN {
            return Err(io::Error::other(format!(
                "/proc holds more than {MAX_PROC_SCAN} entries"
            )));
        }
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(Some(process)) = cgroup::host_process(pid) else {
            continue;
        };
        if process.parent == stage2 {
            children.push((pid, process.namespace_pid));
        }
    }
    let (pid, found_namespace_pid) = match children.as_slice() {
        [] => {
            return Err(io::Error::other(format!(
                "stage 2 ({stage2}) has no child in the host /proc: either it never spawned \
                 the descendant this probe measures, or the walk could not read the entry \
                 that is it"
            )));
        }
        [only] => *only,
        many => {
            return Err(io::Error::other(format!(
                "stage 2 ({stage2}) has {} children in the host /proc, so the descendant is \
                 ambiguous; this probe's stage 2 spawns exactly one",
                many.len()
            )));
        }
    };
    if found_namespace_pid != namespace_pid {
        return Err(io::Error::other(format!(
            "stage 2's child {pid} answers to pid {found_namespace_pid} inside the namespace, \
             but stage 2 reported spawning {namespace_pid}"
        )));
    }
    Ok(pid)
}

/// Stage 2's applications/testing.md stage-1 teardown check role: become the instance a `kill
/// -KILL` of stage 1 must reap, then wait to be reaped.
///
/// It starts the SAME liveness watcher `Launch` does rather than a
/// probe-shaped imitation, because that watcher is the mechanism under test:
/// stage 1's death closes fd 0, the watcher's read returns, and PID 1 exits,
/// which is what makes the kernel tear the namespace down. `PR_SET_PDEATHSIG`
/// was armed at the top of `run_stage2` and races it to the same end; the
/// driver observes the OUTCOME, so which one wins does not matter and is not
/// claimed either way.
fn run_stage2_kill_hold() -> io::Result<()> {
    start_stage1_liveness_watcher()?;
    let child = Command::new(REAPER_PROBE_PATH)
        .arg(KILL_HOLD_CHILD_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| io::Error::other(format!("spawn the kill-hold descendant: {e}")))?;
    let descendant = child.id();
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{STAGE2_HOLD_MARKER} descendant={descendant}")?;
    stdout.flush()?;
    drop(stdout);
    // Held, never waited for: PID 1 reaping it would remove the very process
    // whose disappearance is the evidence.
    let outcome = hold_until_reaped("the held stage 2");
    drop(child);
    outcome
}

pub fn run_kill_hold_child() -> io::Result<()> {
    hold_until_reaped("the kill-hold descendant")
}

/// Bound a role that is about to block on a read nothing may ever answer.
///
/// Exits the process rather than unwinding: the point is that the caller is
/// stuck inside a blocking read and cannot be returned to. A non-zero exit
/// is what the boot leg reads as the probe having failed, which is what it
/// is -- and the diagnostic says which role gave up, because "the probe
/// timed out" without that is three different faults spelled the same way.
///
/// Only the driver may arm this, and that is a kernel constraint rather than
/// a choice. `CLONE_NEWUSER` refuses a multi-threaded caller, so a role that
/// unshares may hold no thread beforehand; and after `unshare(CLONE_NEWPID)`
/// the kernel refuses `CLONE_THREAD` outright while `pid_ns_for_children`
/// differs from the active pid namespace, which is exactly the state an
/// unshared-but-not-yet-forked task is in. An earlier version of this
/// function was armed by stage 1 "after the unshare"; a host run of that
/// role reds `clone(CLONE_THREAD...) = EINVAL`, surfacing through musl as
/// EAGAIN, on every attempt. Stage 1 is bounded by this deadline reaching it
/// through `PR_SET_PDEATHSIG` instead of by a watchdog of its own.
struct ProbeWatchdog {
    begin: Sender<()>,
}

impl ProbeWatchdog {
    fn begin_teardown(&self) -> io::Result<()> {
        self.begin
            .send(())
            .map_err(|_| io::Error::other("the kill-reaps watchdog ended before teardown began"))
    }
}

fn start_probe_watchdog(role: &'static str) -> io::Result<ProbeWatchdog> {
    let (begin, phases) = mpsc::channel();
    let watchdog = std::thread::Builder::new()
        .name("td-jail-kill-reaps-watchdog".to_string())
        .spawn(move || {
            match phases.recv_timeout(KILL_REAPS_CEILING) {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = crate::write_stderr_line(&format!(
                        "{role} gave up after {KILL_REAPS_CEILING:?} before teardown"
                    ));
                    std::process::exit(126);
                }
            }
            match phases.recv_timeout(KILL_REAPS_POST_CEILING) {
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = crate::write_stderr_line(&format!(
                        "{role} gave up after {KILL_REAPS_POST_CEILING:?} during teardown"
                    ));
                    std::process::exit(126);
                }
            }
        })?;
    drop(watchdog);
    Ok(ProbeWatchdog { begin })
}

/// Block until something else ends this process.
///
/// The ceiling is not a timeout on anything: the driver's own deadline is far
/// shorter, so no passing run reaches it. It bounds a role that has REPORTED
/// and is now waiting to be torn down -- and only that. A role that hangs
/// before reporting never arrives here, which is what the DRIVER's
/// `start_probe_watchdog` is for -- reaching stage 2 through stage 1's
/// `PR_SET_PDEATHSIG` and the proof pipe, since neither stage may hold a
/// watchdog thread of its own. An earlier version of this comment credited
/// this ceiling with covering both, and was wrong about the half that
/// matters more: a hang before the report is the one that blocks the boot
/// leg's command substitution.
fn hold_until_reaped(role: &str) -> io::Result<()> {
    let deadline = Instant::now() + KILL_HOLD_CEILING;
    while Instant::now() < deadline {
        std::thread::sleep(KILL_HOLD_POLL);
    }
    Err(io::Error::other(format!(
        "{role} was still alive after the {KILL_HOLD_CEILING:?} kill-reaps hold ceiling"
    )))
}

pub fn probe_resource_caps(application: &str) -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail requires the nonzero application identity",
        ));
    }
    let limits = authority::resolve_resource_limits(application)?;
    let diagnostic = cgroup::probe_active(application, limits, identity.uid, identity.gid)?;
    writeln!(io::stdout(), "{diagnostic}")
}

pub fn probe_process_token(application: &str, token: &str) -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail requires the nonzero application identity",
        ));
    }
    let limits = authority::resolve_resource_limits(application)?;
    let diagnostic =
        cgroup::probe_process_token(application, token, limits, identity.uid, identity.gid)?;
    writeln!(io::stdout(), "{diagnostic}")
}

pub fn probe_application_filter(
    application: &str,
    filter: authority::ApplicationFilter,
) -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail requires the nonzero application identity",
        ));
    }
    let limits = authority::resolve_resource_limits(application)?;
    let diagnostic = cgroup::probe_application_filter(
        application,
        filter.wire(),
        limits,
        identity.uid,
        identity.gid,
    )?;
    writeln!(io::stdout(), "{diagnostic}")
}

pub fn probe_firefox_support() -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Firefox support probe requires the nonzero application identity",
        ));
    }
    let report = firefox::probe_support()?;
    let limits = authority::resolve_resource_limits("firefox")?;
    let sandboxes = cgroup::process_sandboxes(
        "firefox",
        &firefox::namespace_pids(&report),
        limits,
        identity.uid,
        identity.gid,
    )?;
    let diagnostic = firefox::validate_and_render(&report, &sandboxes)?;
    writeln!(io::stdout(), "{diagnostic}")
}

pub fn probe_firefox_network() -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Firefox network probe requires the nonzero application identity",
        ));
    }
    writeln!(io::stdout(), "{}", firefox::probe_network()?)
}

pub fn probe_firefox_soak() -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Firefox soak probe requires the nonzero application identity",
        ));
    }
    writeln!(io::stdout(), "{}", firefox::probe_soak()?)
}

pub fn probe_firefox_seccomp_audit(firefox_pid: u32) -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid != 0 || identity.gid != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Firefox seccomp-audit probe requires root",
        ));
    }
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(FIREFOX_SECCOMP_AUDIT_LIMIT.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > FIREFOX_SECCOMP_AUDIT_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Firefox seccomp audit exceeds 32 MiB",
        ));
    }
    let log = String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Firefox seccomp audit is not UTF-8",
        )
    })?;
    let policy = crate::app_policy::load().map_err(io::Error::other)?;
    let firefox = policy.for_name("firefox").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Firefox has no application assignment",
        )
    })?;
    seccomp::verify_firefox_audit(&log, firefox_pid, firefox.uid)?;
    writeln!(io::stdout(), "{}", seccomp::FIREFOX_AUDIT_MARKER)
}

pub fn probe_firefox_input(stage: firefox::InputStage) -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Firefox input probe requires the nonzero application identity",
        ));
    }
    let mut stdout = io::stdout().lock();
    let marker = firefox::probe_input(stage, &mut stdout)?;
    writeln!(stdout, "{marker}")
}

pub fn probe_firefox_download() -> io::Result<()> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Firefox download probe requires the nonzero application identity",
        ));
    }
    writeln!(io::stdout(), "{}", firefox::probe_download()?)
}

pub fn run_cgroup_cleanup_bootstrap(membership: &str) -> io::Result<()> {
    let _identity = cleanup_identity()?;
    cgroup::validate_expected_membership(membership)?;
    let session = sys::start_new_session()?;
    require_detached_session(
        "cgroup cleanup bootstrap",
        session,
        &fs::read_to_string("/proc/self/stat")?,
    )?;

    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command
        .arg(CGROUP_CLEANUP_WATCH_ARG)
        .arg(membership)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut watcher = command
        .spawn()
        .map_err(|error| io::Error::other(format!("spawn cgroup cleanup watcher: {error}")))?;
    drop(command);
    let status = loop {
        match watcher.wait() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => break result?,
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "cgroup cleanup watcher exited unsuccessfully: {status}"
        )))
    }
}

pub fn run_cgroup_cleanup_watcher(membership: &str) -> io::Result<()> {
    let identity = cleanup_identity()?;
    cgroup::validate_expected_membership(membership)?;
    let session = sys::start_new_session()?;
    require_detached_session(
        "cgroup cleanup watcher",
        session,
        &fs::read_to_string("/proc/self/stat")?,
    )?;
    {
        let mut readiness = io::stdout().lock();
        readiness.write_all(&CGROUP_CLEANUP_READY)?;
        readiness.flush()?;
    }
    wait_for_parent_end(&mut io::stdin())?;
    cgroup::remove_abandoned(membership, identity.uid, identity.gid)
}

fn cleanup_identity() -> io::Result<Identity> {
    let identity = current_identity()?;
    if identity.uid == 0 || identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail cgroup cleanup requires the nonzero application identity",
        ));
    }
    Ok(identity)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProcessContainment {
    parent: u32,
    process_group: u32,
    session: u32,
    terminal: i64,
}

fn process_containment(stat: &str) -> io::Result<ProcessContainment> {
    let (_, fields) = stat
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::other("/proc/self/stat has no command-field terminator"))?;
    let mut fields = fields.split_whitespace();
    let _state = fields
        .next()
        .ok_or_else(|| io::Error::other("/proc/self/stat has no state field"))?;
    let parent = parse_proc_stat_u32(&mut fields, "parent")?;
    let process_group = parse_proc_stat_u32(&mut fields, "process group")?;
    let session = parse_proc_stat_u32(&mut fields, "session")?;
    let terminal = fields
        .next()
        .ok_or_else(|| io::Error::other("/proc/self/stat has no controlling-terminal field"))?
        .parse::<i64>()
        .map_err(|error| {
            io::Error::other(format!(
                "invalid /proc/self/stat controlling-terminal field: {error}"
            ))
        })?;
    Ok(ProcessContainment {
        parent,
        process_group,
        session,
        terminal,
    })
}

fn require_direct_parent(expected: u32, stat: &str) -> io::Result<()> {
    let observed = process_containment(stat)?.parent;
    if observed != expected {
        return Err(io::Error::other(format!(
            "application launch parent changed from {expected} to {observed} before containment"
        )));
    }
    Ok(())
}

fn require_detached_session(role: &str, expected: u32, stat: &str) -> io::Result<()> {
    let containment = process_containment(stat)?;
    if containment.process_group != expected
        || containment.session != expected
        || containment.terminal != 0
    {
        return Err(io::Error::other(format!(
            "{role} containment read back as process-group={}, session={}, \
             controlling-terminal={}; expected detached session {expected}",
            containment.process_group, containment.session, containment.terminal
        )));
    }
    Ok(())
}

fn require_supervised_group(role: &str, expected: u32, stat: &str) -> io::Result<()> {
    let containment = process_containment(stat)?;
    if containment.process_group != expected || containment.terminal != 0 {
        return Err(io::Error::other(format!(
            "{role} containment read back as process-group={}, controlling-terminal={}; \
             expected no-terminal supervisor group {expected}",
            containment.process_group, containment.terminal
        )));
    }
    Ok(())
}

fn parse_proc_stat_u32<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    name: &str,
) -> io::Result<u32> {
    fields
        .next()
        .ok_or_else(|| io::Error::other(format!("/proc/self/stat has no {name} field")))?
        .parse()
        .map_err(|error| io::Error::other(format!("invalid /proc/self/stat {name}: {error}")))
}

fn wait_for_parent_end(reader: &mut impl Read) -> io::Result<()> {
    let mut byte = [0_u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cgroup cleanup keepalive carried unexpected data",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

pub fn run_stage2(
    expected: [u8; TOKEN_LEN],
    expected_identity: Identity,
    expected_outside_identity: Identity,
    action: Stage2Action,
) -> io::Result<()> {
    if std::process::id() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "internal stage 2 is not PID 1 of a new namespace",
        ));
    }

    let mut actual = [0_u8; TOKEN_LEN];
    let mut stdin = io::stdin().lock();
    stdin.read_exact(&mut actual)?;
    if !tokens_equal(&actual, &expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "internal stage-2 proof does not match",
        ));
    }
    drop(stdin);
    sys::set_parent_death_signal()?;
    require_only_stdio_descriptors()?;
    let terminal = matches!(&action, Stage2Action::Launch(launch) if launch.terminal);
    require_stage2_terminal(terminal, matches!(&action, Stage2Action::Launch(_)))?;
    if matches!(&action, Stage2Action::Workspace(_)) {
        require_stage2_channel()?;
    }

    let status = fs::read_to_string("/proc/self/status")?;
    let identity = Identity {
        uid: effective_id(&status, "Uid:")?,
        gid: effective_id(&status, "Gid:")?,
    };
    if identity != expected_identity {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "stage-2 credentials do not match stage 1",
        ));
    }
    require_single_map(
        "/proc/self/uid_map",
        identity.uid,
        Some(expected_outside_identity.uid),
    )?;
    require_single_map(
        "/proc/self/gid_map",
        identity.gid,
        Some(expected_outside_identity.gid),
    )?;
    require_stage2_capabilities()?;
    enter_mount_plan()?;
    let mount_probe_token = random_token()?;
    if let Stage2Action::Workspace(plan) = action {
        return run_stage2_workspace(&plan, &mount_probe_token, identity);
    }
    let host_mode = matches!(
        &action,
        Stage2Action::Launch(launch) if launch.cgroup_membership == NO_CGROUP_MEMBERSHIP
    );
    let application_filter = action.application_filter();
    let (filesystems, etc, runtime_aliases, pulse, firefox_seccomp_probe, fetch_socket) =
        match &action {
            // Its own plan, returned to above.
            Stage2Action::Workspace(_) => return Err(usage_error()),
            Stage2Action::Probe | Stage2Action::KillHold { .. } => (
                None,
                EtcBinding {
                    resolv_conf: false,
                    timezone: None,
                    firefox_autotest_policy: false,
                    machine_id: None,
                    terminal: None,
                },
                false,
                false,
                false,
                false,
            ),
            Stage2Action::Launch(launch) => (
                Some(launch.filesystems.as_slice()),
                EtcBinding {
                    resolv_conf: launch.resolv_conf,
                    timezone: launch.timezone.as_deref(),
                    firefox_autotest_policy: launch.firefox_autotest_policy,
                    machine_id: Some(launch.machine_id.as_str()),
                    // The wire-format validator required this name under the
                    // grant, so its absence here is the grant's absence.
                    terminal: launch
                        .terminal
                        .then(|| environment_value(&launch.environment, "TERM"))
                        .flatten(),
                },
                launch.runtime_aliases,
                // Stage 1 already authenticated the permission-to-environment
                // derivation. This bit checks only that the corresponding private
                // mount survived the stage-2 transition.
                launch
                    .environment
                    .iter()
                    .any(|(key, _)| key == "PULSE_SERVER"),
                launch.firefox_seccomp_probe,
                launch.fetch_socket,
            ),
        };
    require_mount_plan(
        Stage2MountExpectation {
            render: match &action {
                Stage2Action::Launch(launch) => launch.render.as_ref(),
                _ => None,
            },
            security_keys: match &action {
                Stage2Action::Launch(launch) => &launch.security_keys,
                _ => &[],
            },
            filesystems,
            etc,
            runtime_aliases,
            pulse,
            pulse_socket_mode: pulse_socket_mode(pulse, host_mode),
            firefox_seccomp_probe,
            fetch_socket,
            terminal,
        },
        &mount_probe_token,
        identity,
    )?;
    clear_and_require_empty_capabilities()?;
    let native_render = matches!(&action, Stage2Action::Launch(launch)
        if launch.render.as_ref().is_some_and(|view| view.slot.is_none()));
    install_application_seccomp_filter(application_filter, firefox_seccomp_probe, native_render)
        .map_err(|error| {
            if host_mode {
                io::Error::new(
                    error.kind(),
                    format!("host mode requires the standard seccomp filter: {error}"),
                )
            } else {
                error
            }
        })?;
    match action {
        Stage2Action::Workspace(_) => Err(usage_error()),
        Stage2Action::Probe => {
            probe_pid1_lifecycle()?;
            writeln!(io::stdout(), "{STAGE2_MARKER} pid=1")
        }
        Stage2Action::KillHold { cgroup_membership } => {
            cgroup::require_current_membership(&cgroup_membership)?;
            run_stage2_kill_hold()
        }
        Stage2Action::Launch(launch) => {
            // Every field named, none elided. The mount-plan facts are
            // already spent above, but a `..` here would let the NEXT field
            // be added and silently never reach this frame — which is the
            // mistake this very commit had to be threaded through twice to
            // avoid making.
            let Stage2Launch {
                render: _,
                security_keys: _,
                entry,
                resolv_conf: _,
                machine_id: _,
                timezone: _,
                firefox_autotest_policy,
                firefox_seccomp_probe,
                application_filter: _,
                fetch_socket: _,
                runtime_aliases: _,
                terminal,
                working_directory,
                environment,
                filesystems: _,
                resources,
                cgroup_membership,
                arguments,
            } = *launch;
            if cgroup_membership != NO_CGROUP_MEMBERSHIP {
                cgroup::require_current_membership(&cgroup_membership)?;
            }
            sys::set_and_require_data_limit(resources.memory_max_bytes)?;
            sys::set_dumpable(false)?;
            if sys::dumpable()? {
                return Err(io::Error::other("PID 1 remained dumpable"));
            }
            start_stage1_liveness_watcher()?;
            run_application(
                &entry,
                &environment,
                &arguments,
                firefox_seccomp_probe,
                terminal,
                working_directory.as_deref(),
                firefox_autotest_policy,
            )
        }
    }
}

/// One open terminal: its device numbers, and the filesystem and inode that
/// say WHICH devpts instance's terminal that is. Instances number their
/// slaves independently, so two of them can hand out the same `136:N`, and
/// a check on numbers alone would let a launcher pair a fresh slave on stdin
/// with somebody else's on stdout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TerminalDescriptor {
    device: (u64, u64),
    filesystem: u64,
    inode: u64,
}

/// The character device behind a descriptor, refusing anything else. A clone
/// is fstat'ed so no raw descriptor is adopted.
fn descriptor_terminal(descriptor: BorrowedFd<'_>) -> io::Result<TerminalDescriptor> {
    let metadata = fs::File::from(descriptor.try_clone_to_owned()?).metadata()?;
    if !metadata.file_type().is_char_device() {
        return Err(io::Error::other("not a character device"));
    }
    Ok(TerminalDescriptor {
        device: device_numbers(metadata.rdev()),
        filesystem: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn environment_value<'a>(environment: &'a [(OsString, OsString)], key: &str) -> Option<&'a str> {
    environment
        .iter()
        .find(|(candidate, _)| candidate == key)
        .and_then(|(_, value)| value.to_str())
}

/// procfs reports the controlling terminal in the old `dev_t` encoding. For
/// the pseudo-terminal majors that encoding and `st_rdev`'s decode to the
/// same pair, so one decoder serves both and a mismatch is a real one.
/// procfs's controlling-terminal field as `major:minor` for a diagnostic;
/// a negative field, which no pseudo-terminal produces, is shown as is.
fn terminal_field(tty_nr: i64) -> String {
    match u64::try_from(tty_nr) {
        Ok(raw) => {
            let (major, minor) = device_numbers(raw);
            format!("{major}:{minor}")
        }
        Err(_) => tty_nr.to_string(),
    }
}

fn require_terminal_numbers(what: &str, device: (u64, u64), tty_nr: i64) -> io::Result<()> {
    let raw = u64::try_from(tty_nr)
        .map_err(|_| io::Error::other("procfs controlling-terminal field is negative"))?;
    let (major, minor) = device;
    if !PTY_SLAVE_MAJORS.contains(&major) {
        return Err(io::Error::other(format!(
            "{what} is device {major}:{minor}, not a pseudo-terminal slave"
        )));
    }
    if raw == 0 {
        return Err(io::Error::other(format!(
            "{what} is device {major}:{minor} but the session has no controlling terminal"
        )));
    }
    let (read_major, read_minor) = device_numbers(raw);
    if (read_major, read_minor) != device {
        return Err(io::Error::other(format!(
            "{what} is device {major}:{minor} but the session's controlling terminal \
             read back as {read_major}:{read_minor}"
        )));
    }
    Ok(())
}

/// Stage 2 inherits stage 1's session, so its controlling terminal is the one
/// stage 1 acquired, or none. Under the grant, stdout must be that very
/// device. A launch without the grant must show no terminal, and its stdout
/// is the null device stage 1 gave it. The transition probe asserts nothing
/// here: it runs in its caller's session, terminal and all, and its stdout is
/// its result pipe.
fn require_stage2_terminal(terminal: bool, launch: bool) -> io::Result<()> {
    if !terminal && !launch {
        return Ok(());
    }
    let containment = process_containment(&fs::read_to_string("/proc/self/stat")?)?;
    if terminal {
        let device = descriptor_terminal(io::stdout().as_fd())
            .map_err(|error| io::Error::other(format!("stage 2 stdout: {error}")))?
            .device;
        return require_terminal_numbers("stage 2 stdout", device, containment.terminal);
    }
    if containment.terminal != 0 {
        return Err(io::Error::other(format!(
            "stage 2 has controlling terminal {} without a terminal grant",
            terminal_field(containment.terminal)
        )));
    }
    let device = descriptor_terminal(io::stdout().as_fd())
        .map_err(|error| io::Error::other(format!("stage 2 stdout: {error}")))?
        .device;
    if device != (1, 3) {
        return Err(io::Error::other(format!(
            "stage 2 stdout is device {}:{}, expected the null device",
            device.0, device.1
        )));
    }
    Ok(())
}

/// A fresh descriptor on the acquired terminal for stage 2's stdout: stage
/// 1's stdin, the very descriptor `TIOCSCTTY` acted on, so the terminal the
/// entry writes is the one the session owns and not a neighbour with the
/// same numbers.
fn clone_terminal_descriptor() -> io::Result<std::os::fd::OwnedFd> {
    io::stdin().as_fd().try_clone_to_owned()
}

/// The `devices=tty` grant, stage 1 side. The launcher's three stdio
/// descriptors must be one pseudo-terminal slave; stage 1, already the leader
/// of the detached session the containment bootstrap proved, makes it that
/// session's controlling terminal and reads the result back from procfs. The
/// kernel refuses a terminal another session already owns, which is the
/// operator's-terminal case applications/jail.md excludes, and it refuses a caller that is not
/// a session leader, which is the supervised-group path; both are named in
/// the diagnostic rather than worked around.
fn acquire_fresh_terminal() -> io::Result<()> {
    let stdin = descriptor_terminal(io::stdin().as_fd())
        .map_err(|error| io::Error::other(format!("terminal grant: launcher stdin: {error}")))?;
    for (name, descriptor) in [
        ("stdout", io::stdout().as_fd()),
        ("stderr", io::stderr().as_fd()),
    ] {
        let terminal = descriptor_terminal(descriptor).map_err(|error| {
            io::Error::other(format!("terminal grant: launcher {name}: {error}"))
        })?;
        if terminal != stdin {
            return Err(io::Error::other(format!(
                "terminal grant: launcher {name} is device {}:{} (inode {} on filesystem {}) \
                 but stdin is {}:{} (inode {} on filesystem {})",
                terminal.device.0,
                terminal.device.1,
                terminal.inode,
                terminal.filesystem,
                stdin.device.0,
                stdin.device.1,
                stdin.inode,
                stdin.filesystem
            )));
        }
    }
    if !PTY_SLAVE_MAJORS.contains(&stdin.device.0) {
        return Err(io::Error::other(format!(
            "terminal grant: launcher stdio is device {}:{}, not a pseudo-terminal slave",
            stdin.device.0, stdin.device.1
        )));
    }
    let before = process_containment(&fs::read_to_string("/proc/self/stat")?)?;
    if before.terminal != 0 {
        return Err(io::Error::other(format!(
            "terminal grant: stage 1 already has controlling terminal {}",
            terminal_field(before.terminal)
        )));
    }
    // The bootstrap's precondition, asserted rather than left to the
    // kernel's EPERM: only a session leader may acquire.
    if before.session != std::process::id() {
        return Err(io::Error::other(format!(
            "terminal grant: stage 1 is in session {} and does not lead it",
            before.session
        )));
    }
    sys::acquire_controlling_terminal().map_err(|error| {
        io::Error::other(format!(
            "terminal grant: acquire controlling terminal: {error}; a jailed terminal \
             application needs a fresh terminal such as td-term --command, not one a \
             shell's session already owns"
        ))
    })?;
    let after = process_containment(&fs::read_to_string("/proc/self/stat")?)?;
    if after.session != before.session || after.process_group != before.process_group {
        return Err(io::Error::other(
            "terminal grant: session or process group changed while acquiring the terminal",
        ));
    }
    require_terminal_numbers("launcher stdin", stdin.device, after.terminal)
}

fn start_stage1_liveness_watcher() -> io::Result<()> {
    let watcher = std::thread::Builder::new()
        .name("td-jail-stage1-liveness".to_string())
        .spawn(|| {
            wait_for_stage1_end(&mut io::stdin());
            std::process::exit(125);
        })?;
    drop(watcher);
    Ok(())
}

fn wait_for_stage1_end(reader: &mut impl Read) {
    let mut unexpected = [0_u8; 1];
    loop {
        match reader.read(&mut unexpected) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}

/// One attempt in the caller's directory, then one without it.
///
/// The caller's directory is a request and not a promise, and a readback
/// cannot make it one: `stat` succeeds without the search bit that `chdir`
/// needs, so a directory the entry's identity cannot enter passes every
/// check and then fails the spawn, and the directory can be replaced
/// between the two calls anyway. So the attempt IS the check. A spawn that
/// fails reports before the entry ever execs — the child writes its errno
/// back and is reaped — so falling back costs one fork and can never run
/// the entry twice.
///
/// A launch must not fail over where the operator started it, so ANY
/// failure of the first attempt is answered by one from stage 2's own `/`,
/// and its error is the one the caller sees.
fn spawn_entry<T, E, F>(working_directory: Option<&Path>, spawn: &mut F) -> Result<T, E>
where
    F: FnMut(Option<&Path>) -> Result<T, E>,
{
    match working_directory {
        None => spawn(None),
        Some(directory) => match spawn(Some(directory)) {
            Ok(started) => Ok(started),
            Err(_) => spawn(None),
        },
    }
}

fn run_application(
    entry: &str,
    environment: &[(OsString, OsString)],
    arguments: &[OsString],
    firefox_seccomp_probe: bool,
    terminal: bool,
    working_directory: Option<&Path>,
    firefox_autotest_policy: bool,
) -> io::Result<()> {
    // Under the grant, stage 2's stdout IS the controlling terminal
    // (`require_stage2_terminal` proved it), and the entry gets three
    // clones of it; otherwise three null devices, as before. Built per
    // attempt, since the descriptors are consumed by the command.
    let mut start = |directory: Option<&Path>| -> io::Result<Child> {
        let (input, output, error) = if terminal {
            let stdout = io::stdout();
            let terminal = stdout.as_fd();
            (
                Stdio::from(terminal.try_clone_to_owned()?),
                Stdio::from(terminal.try_clone_to_owned()?),
                Stdio::from(terminal.try_clone_to_owned()?),
            )
        } else {
            (
                Stdio::from(fs::File::open("/dev/null")?),
                Stdio::from(OpenOptions::new().write(true).open("/dev/null")?),
                Stdio::from(OpenOptions::new().write(true).open("/dev/null")?),
            )
        };
        let mut command = application_command(entry, arguments, firefox_seccomp_probe);
        set_application_environment(
            &mut command,
            environment,
            arguments,
            firefox_autotest_policy,
        );
        command.stdin(input).stdout(output).stderr(error);
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        let child = command.spawn();
        drop(command);
        child
    };
    let child = spawn_entry(working_directory, &mut start)
        .map_err(|e| io::Error::other(format!("launch application entry {entry}: {e}")))?;
    reap_entry(child)
}

/// Waits as PID 1 for the entry, reaping whatever else ends meanwhile,
/// then terminates and reaps the survivors; the entry's status decides.
fn reap_entry(child: Child) -> io::Result<()> {
    let application_pid = i32::try_from(child.id())
        .map_err(|e| io::Error::other(format!("application PID is invalid: {e}")))?;
    drop(child);

    let mut application_status = None;
    loop {
        match sys::wait_any(false)? {
            sys::Reaped::Child { pid, status } => {
                if pid == application_pid {
                    application_status = Some(status);
                    break;
                }
            }
            sys::Reaped::NotYet => continue,
            sys::Reaped::NoChildren => break,
        }
    }
    let cleanup_error = match application_status {
        Some(_) => terminate_and_reap_survivors().err(),
        None => None,
    };
    match (application_status, cleanup_error) {
        (Some(0), None) => Ok(()),
        (Some(status), None) => Err(io::Error::other(format!(
            "application entry returned raw status {status:#x}"
        ))),
        (Some(status), Some(error)) => Err(io::Error::other(format!(
            "application entry returned raw status {status:#x}; survivor cleanup failed: {error}"
        ))),
        (None, _) => Err(io::Error::other(
            "application entry disappeared without a wait status",
        )),
    }
}

/// Firefox's opt-in to Marionette's privileged commands, which it reads only
/// from the environment.
const AUTOMATION_SYSTEM_ACCESS: &str = "MOZ_REMOTE_ALLOW_SYSTEM_ACCESS";

/// The entry's whole environment. The opt-in is added to the validated list
/// only for Firefox's resolved autotest policy and that launch's own
/// `--marionette`, so no other launch carries it (APPLICATIONS.md).
fn set_application_environment(
    command: &mut Command,
    environment: &[(OsString, OsString)],
    arguments: &[OsString],
    firefox_autotest_policy: bool,
) {
    command
        .env_clear()
        .envs(environment.iter().map(|(key, value)| (key, value)));
    if firefox_autotest_policy && arguments.iter().any(|argument| argument == "--marionette") {
        command.env(AUTOMATION_SYSTEM_ACCESS, "1");
    }
}

fn application_command(
    entry: &str,
    arguments: &[OsString],
    firefox_seccomp_probe: bool,
) -> Command {
    if firefox_seccomp_probe {
        let mut command = Command::new(seccomp::FIREFOX_PROBE_PATH);
        command
            .arg("--probe-inherited-exec")
            .arg(entry)
            .args(arguments);
        command
    } else {
        let mut command = Command::new(entry);
        command.args(arguments);
        command
    }
}

fn terminate_and_reap_survivors() -> io::Result<SurvivorReap> {
    terminate_and_reap_survivors_with(sys::terminate_namespace, |timeout, reaped, force_kill| {
        reap_survivors_until(Instant::now() + timeout, reaped, force_kill)
    })
}

fn terminate_and_reap_survivors_with<T, D>(
    mut terminate: T,
    mut drain: D,
) -> io::Result<SurvivorReap>
where
    T: FnMut() -> io::Result<()>,
    D: FnMut(Duration, &mut SurvivorReap, bool) -> io::Result<DrainOutcome>,
{
    let mut reaped = SurvivorReap::default();
    terminate()?;
    if drain(SURVIVOR_TERM_TIMEOUT, &mut reaped, false)? == DrainOutcome::Drained {
        return Ok(reaped);
    }

    if drain(SURVIVOR_KILL_TIMEOUT, &mut reaped, true)? == DrainOutcome::Drained {
        return Ok(reaped);
    }
    Err(io::Error::other(format!(
        "survivor cleanup reached the SIGKILL deadline before PID 1 observed ECHILD: {reaped:?}"
    )))
}

fn reap_survivors_until(
    deadline: Instant,
    reaped: &mut SurvivorReap,
    force_kill: bool,
) -> io::Result<DrainOutcome> {
    loop {
        if force_kill {
            sys::kill_namespace()?;
        }
        match sys::wait_any(true)? {
            sys::Reaped::Child { pid, status } => {
                reaped.record(pid, status);
                if Instant::now() >= deadline {
                    return match sys::wait_any(true)? {
                        sys::Reaped::Child { pid, status } => {
                            reaped.record(pid, status);
                            Ok(DrainOutcome::DeadlineExpired)
                        }
                        sys::Reaped::NotYet => Ok(DrainOutcome::DeadlineExpired),
                        sys::Reaped::NoChildren => Ok(DrainOutcome::Drained),
                    };
                }
            }
            sys::Reaped::NotYet => {
                if Instant::now() >= deadline {
                    return Ok(DrainOutcome::DeadlineExpired);
                }
                std::thread::sleep(REAPER_POLL);
            }
            sys::Reaped::NoChildren => return Ok(DrainOutcome::Drained),
        }
    }
}

impl CgroupCleanup {
    fn spawn(executable: &Path, membership: &str, terminal: bool) -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        let (mut ready_reader, ready_writer) = io::pipe()?;
        let mut command = Command::new(executable);
        // Under the grant stage 1's stderr IS the application's terminal.
        // The cleanup tree outlives the jail, so a duplicate there would
        // hold the slave open past the application's exit and put cleanup
        // diagnostics on a screen a full-screen program is drawing.
        let diagnostics = if terminal {
            Stdio::null()
        } else {
            Stdio::inherit()
        };
        command
            .arg(CGROUP_CLEANUP_ARG)
            .arg(membership)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(reader))
            .stdout(Stdio::from(ready_writer))
            .stderr(diagnostics);
        let mut child = command
            .spawn()
            .map_err(|error| io::Error::other(format!("spawn cgroup cleanup helper: {error}")))?;
        drop(command);
        let mut readiness = [0_u8; 1];
        let armed = ready_reader.read_exact(&mut readiness).and_then(|()| {
            if readiness == CGROUP_CLEANUP_READY {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cgroup cleanup helper returned an invalid readiness byte",
                ))
            }
        });
        drop(ready_reader);
        if let Err(error) = armed {
            drop(writer);
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                error.kind(),
                format!("arm cgroup cleanup helper: {error}"),
            ));
        }
        Ok(Self {
            child: Some(child),
            keepalive: Some(writer),
        })
    }

    fn keepalive_descriptor(&self) -> io::Result<u32> {
        let descriptor = self
            .keepalive
            .as_ref()
            .ok_or_else(|| io::Error::other("cgroup cleanup keepalive is already closed"))?
            .as_raw_fd();
        u32::try_from(descriptor)
            .map_err(|error| io::Error::other(format!("invalid cleanup descriptor: {error}")))
    }

    fn close_and_wait(&mut self) -> io::Result<()> {
        drop(self.keepalive.take());
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let status = loop {
            match child.wait() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => break result?,
            }
        };
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "cgroup cleanup helper exited unsuccessfully: {status}"
            )))
        }
    }

    fn finish(mut self) -> io::Result<()> {
        self.close_and_wait()
    }
}

impl Drop for CgroupCleanup {
    fn drop(&mut self) {
        let _ = self.close_and_wait();
    }
}

impl ManagedCgroup {
    fn disabled() -> Self {
        Self {
            instance: None,
            cleanup: None,
        }
    }

    fn create(
        executable: &Path,
        instance: &str,
        limits: ResolvedResourceLimits,
        identity: Identity,
        terminal: bool,
    ) -> io::Result<Self> {
        let membership = cgroup::membership_for_instance(instance, identity.uid)?;
        let cleanup = CgroupCleanup::spawn(executable, &membership, terminal)?;
        match cgroup::Instance::create(instance, limits, identity.uid, identity.gid) {
            Ok(instance) => Ok(Self {
                instance: Some(instance),
                cleanup: Some(cleanup),
            }),
            Err(error) => match cleanup.finish() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!(
                    "{error}; cgroup cleanup helper: {cleanup}"
                ))),
            },
        }
    }

    fn membership(&self) -> io::Result<&str> {
        if self.instance.is_none() && self.cleanup.is_none() {
            return Ok(NO_CGROUP_MEMBERSHIP);
        }
        self.instance
            .as_ref()
            .map(cgroup::Instance::membership)
            .ok_or_else(|| io::Error::other("application cgroup is already finished"))
    }

    fn keepalive_descriptor(&self) -> io::Result<Option<u32>> {
        match self.cleanup.as_ref() {
            Some(cleanup) => cleanup.keepalive_descriptor().map(Some),
            None if self.instance.is_none() => Ok(None),
            None => Err(io::Error::other(
                "cgroup cleanup helper is already finished",
            )),
        }
    }

    fn attach(&self, pid: u32) -> io::Result<()> {
        if self.instance.is_none() && self.cleanup.is_none() {
            return Ok(());
        }
        self.instance
            .as_ref()
            .ok_or_else(|| io::Error::other("application cgroup is already finished"))?
            .attach(pid)
    }

    fn finish(mut self) -> io::Result<Option<cgroup::Report>> {
        if self.instance.is_none() && self.cleanup.is_none() {
            return Ok(None);
        }
        let cgroup_result = self
            .instance
            .take()
            .ok_or_else(|| io::Error::other("application cgroup is already finished"))?
            .report_and_release();
        let cleanup_result = self
            .cleanup
            .take()
            .ok_or_else(|| io::Error::other("cgroup cleanup helper is already finished"))?
            .finish();
        match (cgroup_result, cleanup_result) {
            (Ok(report), Ok(())) => Ok(report),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(cgroup), Err(cleanup)) => Err(io::Error::other(format!(
                "{cgroup}; cgroup cleanup helper: {cleanup}"
            ))),
        }
    }
}

impl Drop for ManagedCgroup {
    fn drop(&mut self) {
        drop(self.instance.take());
        drop(self.cleanup.take());
    }
}

/// The caller's own directory as the jail spells it, or None.
///
/// The operator runs the launcher from somewhere and expects the entry to
/// start in that same place. This widens nothing: the directory is mapped
/// through a grant the policy already resolved, so it can only ever name a
/// path the mount plan itself places, and a caller standing outside every
/// grant gets None and the entry keeps stage 2's `/` — which is where
/// every launch started before this.
///
/// Only a directory grant can hold a working directory, and at most one
/// admitted grant can contain the caller: `authority` merges an exact
/// duplicate and otherwise REFUSES a policy whose grants overlap in
/// source or target, so two admitted sources can never both be ancestors
/// of one path, and no admitted target can nest inside another's. The
/// deepest match is nonetheless taken rather than the first, so that a
/// set handed straight to this function — a test's, or a resolver that
/// later admits nesting — resolves to the innermost binding, which is the
/// one that would have placed the caller's directory, instead of whichever
/// happened to be listed first.
///
/// A caller whose directory cannot be read at all — it was removed under
/// them, or is unreachable — is treated as one standing outside, because a
/// launch that would otherwise succeed should not fail over where it was
/// started from.
fn caller_working_directory(grants: &[FilesystemGrant]) -> Option<PathBuf> {
    mapped_caller_directory(&std::env::current_dir().ok()?, grants)
}

/// The mapping itself, apart from the process's own directory so the rule
/// can be pinned without moving a shared cwd under the other tests.
fn mapped_caller_directory(caller: &Path, grants: &[FilesystemGrant]) -> Option<PathBuf> {
    let directory = grants
        .iter()
        .filter(|grant| matches!(grant.source_kind, FilesystemSourceKind::Directory))
        .filter_map(|grant| {
            let relative = caller.strip_prefix(&grant.source).ok()?;
            // A caller standing at the grant's own root has nothing to
            // append, and joining an empty path appends a SEPARATOR rather
            // than nothing — a trailing slash stage 2 refuses as
            // uncanonical, which would have made a launch from the grant's
            // own root fail. Path equality normalizes that away, so only a
            // byte-exact test sees it.
            let directory = if relative.as_os_str().is_empty() {
                grant.target.clone()
            } else {
                grant.target.join(relative)
            };
            Some((grant.source.components().count(), directory))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, directory)| directory)?;
    // A directory the word cannot carry is no directory at all. A name
    // outside the wire format — not UTF-8, or past the length bound — would
    // be refused by stage 2 and take the launch down with it, and where the
    // operator happened to stand must never do that. Stage 1 therefore
    // holds itself to the same readback stage 2 will apply.
    authority::validate_stage2_working_directory(&directory).ok()?;
    Some(directory)
}

pub fn launch_application(
    admission: &impl crate::allocation::Reservations,
    application: LaunchPlan,
) -> io::Result<()> {
    let outside_identity = current_identity()?;
    if outside_identity.uid == 0 || outside_identity.gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail requires the nonzero application identity",
        ));
    }
    if outside_identity.uid != application.outside_uid
        || outside_identity.gid != application.outside_gid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail launch identity changed after authority resolution",
        ));
    }
    // Before any namespace, registration or cgroup exists: a refused
    // terminal then costs nothing to unwind, and the readback below is the
    // only proof stage 2 will inherit.
    if application.terminal {
        acquire_fresh_terminal()?;
    }
    if let Some(socket) = &application.pulse_socket {
        let what = if application.host_mode {
            "host PulseAudio authority"
        } else {
            "td-audio authority"
        };
        crate::bus::require_accepting_endpoint(socket, PULSE_CONNECT_TIMEOUT, what)?;
    }
    if let Some(socket) = &application.fetch_socket {
        let what = if application.host_mode {
            "host td-fetch authority"
        } else {
            "td-fetch authority"
        };
        crate::bus::require_accepting_endpoint(socket, FETCH_CONNECT_TIMEOUT, what)?;
    }
    let security_keys = SecurityKey::acquire(admission, &application)?;
    let render = if application.web_render {
        RenderBind::acquire(admission).ok().map(|mut bind| {
            bind.view.slot = None;
            bind
        })
    } else {
        application
            .gl
            .as_ref()
            .map(|_| RenderBind::acquire(admission))
            .transpose()?
    };
    let mut storage = [0; crate::workload_accounts::RENDER_PROBE_BYTES];
    let current = match (&render, &application.gl) {
        (Some(bind), Some(gl)) => {
            let node = bind.check_node("")?;
            require_render_owner(node.uid(), node.gid())?;
            Some(render_snapshot(
                &mut storage,
                &node,
                &application.runtime_files,
                &gl.files,
            )?)
        }
        (Some(bind), None) if application.web_render && bind.view.slot.is_none() => None,
        (None, None) => None,
        _ => return Err(io::Error::other("unpaired render node and GL driver")),
    };
    require_render_match(application.render_probe.as_deref(), current)?;
    let inside_identity = Identity {
        uid: application.inside_uid,
        gid: application.inside_gid,
    };
    let before = NamespaceSnapshot::read()?;
    let token = random_token()?;
    let executable = std::env::current_exe()?;
    // Read while this process still stands in the caller's own directory:
    // the unshare below and the mount plan after it are what make the
    // answer unreadable, so it is taken first and carried, like the
    // executable above.
    let working_directory = caller_working_directory(&application.filesystems);

    let instance = instance_name(&application.name)?;
    let application_cgroup = if application.enforce_cgroup {
        ManagedCgroup::create(
            &executable,
            &instance,
            application.resources,
            outside_identity,
            application.terminal,
        )?
    } else {
        ManagedCgroup::disabled()
    };
    let cleanup_descriptor = application_cgroup.keepalive_descriptor()?;

    // Phase one. What is load-bearing is that it precedes the SPAWN: the
    // pending registration has to exist before any process that could connect
    // from inside the jail does. Before the unshare as well, which applications/bus.md
    // specifies and which buys the cheap half — a refused registration costs
    // no namespaces, no mounts and no child to reap.
    //
    // It is NOT because the broker would otherwise fail to see this pid. A
    // draft of this comment said so and it is false: `unshare(CLONE_NEWPID)`
    // does not move the caller, the identity map keeps this process at uid
    // 1000, a pathname AF_UNIX socket is indifferent to a new network
    // namespace, and stage 1 keeps the old root — only stage 2 pivots. A
    // registration opened after the unshare would name exactly the same pid,
    // which is also why phase two below can open a fresh connection at all.
    // Recorded because two reviewers had to find it.
    //
    // The connection is opened and dropped rather than held. The descriptor
    // sweep preserves only the cleanup keepalive and a Flathub launch's
    // generation and runtime locks, so no connection survives into phase
    // two. That is the real reason applications/bus.md compares the same PROCESS across the
    // phases rather than the same connection.
    //
    // No predeclared service names yet. applications/bus.md carries them for app-local
    // activation, which lands with the activation listener; an empty list is
    // the honest statement that this instance activates none.
    //
    // The names it may OWN are not empty and are not this crate's to choose:
    // they are the permission file's `own` entries, which reach the broker
    // here because phase one is the only place a jail speaks to it about the
    // instance rather than on the instance's behalf.
    let registration = crate::bus::register(
        &application.bus_socket,
        outside_identity.uid,
        crate::bus::Registration {
            instance: &instance,
            app_id: &application.name,
            services: &[],
            owned: &application.owned_names,
        },
    )
    .map_err(|e| io::Error::other(format!("register jail instance {instance:?}: {e}")))?;

    if application.host_mode {
        crate::write_stderr_line(HOST_DEGRADATION_CGROUP)?;
        crate::write_stderr_line(HOST_DEGRADATION_WAYLAND)?;
    }

    let launch_result = (|| -> io::Result<()> {
        sys::unshare_namespaces(application.isolate_network).map_err(|error| {
            if application.host_mode {
                io::Error::new(
                    error.kind(),
                    format!("host mode requires namespace confinement: {error}"),
                )
            } else {
                error
            }
        })?;
        install_launch_identity_maps(inside_identity, outside_identity, application.host_mode)?;
        NamespaceSnapshot::read()?
            .require_application_change(&before, application.isolate_network)?;
        if application.isolate_network {
            sys::bring_up_loopback()
                .map_err(|e| io::Error::other(format!("bring up isolated loopback: {e}")))?;
        }
        // The generation's and the runtime's locks stay with stage 1, which
        // outlives the application: td-app collects no generation a launch
        // holds.
        let generation_descriptors = application
            .generation
            .iter()
            .chain(application.gl.iter().map(|gl| &gl.hold))
            .map(|file| u32::try_from(file.as_raw_fd()))
            .collect::<Result<Vec<u32>, _>>()
            .map_err(|e| io::Error::other(format!("generation lock descriptor: {e}")))?;
        let preserved: Vec<u32> = cleanup_descriptor
            .into_iter()
            .chain(generation_descriptors)
            .chain(
                security_keys
                    .iter()
                    .flat_map(|key| [key.node.as_raw_fd() as u32, key.sysfs.as_raw_fd() as u32]),
            )
            .collect();
        close_inherited_descriptors(&preserved)?;
        prepare_mount_plan(
            admission,
            inside_identity,
            &executable,
            Some(&application),
            &security_keys,
            render.as_ref(),
        )?;
        prepare_capability_bridge()?;

        let (proof_reader, mut proof_writer) = io::pipe()?;
        let (mut stage2_error, stage2_error_writer) = io::pipe()?;
        let stage2_arguments = stage2_launch_arguments(
            admission,
            &token,
            LaunchIdentityMap {
                inside: inside_identity,
                outside: outside_identity,
            },
            Stage2Invocation {
                entry: &application.entry,
                environment: &application.environment,
                arguments: &application.arguments,
            },
            Stage2MountBinding {
                render: render.as_ref().map(|bind| &bind.view),
                security_keys: &security_keys,
                filesystems: &application.filesystems,
                resolv_conf: application.resolv_conf.is_some(),
                machine_id: &application.state.machine_id,
                timezone: application.timezone.as_ref().map(|zone| zone.name.as_str()),
                firefox_autotest_policy: application.firefox_autotest_policy.is_some(),
                firefox_seccomp_probe: application.firefox_seccomp_probe.is_some(),
                application_filter: application.application_filter,
                fetch_socket: application.fetch_socket.is_some(),
                loader_library_path: application.loader_library_path.as_deref(),
                runtime_aliases: application.runtime_aliases,
                terminal: application.terminal,
                working_directory: working_directory.as_deref(),
            },
            Stage2ResourceBinding {
                limits: application.resources,
                membership: application_cgroup.membership()?,
            },
        )?;
        // The acquired terminal travels as stage 2's stdout, cloned only
        // now, after the descriptor sweep, so the sweep has nothing to
        // exempt and stage 2 still sees exactly three descriptors.
        let stage2_output = if application.terminal {
            Stdio::from(clone_terminal_descriptor()?)
        } else {
            Stdio::null()
        };
        let mut command = Command::new(executable);
        command
            .args(stage2_arguments.iter())
            .env_clear()
            .stdin(Stdio::from(proof_reader))
            .stdout(stage2_output)
            .stderr(Stdio::from(stage2_error_writer));
        let mut child = command.spawn()?;
        drop(command);

        if let Err(error) = require_child_pid_namespace_changed(&before, child.id()) {
            let _ = child.kill();
            let status = child.wait();
            drop(proof_writer);
            let diagnostic = match read_launch_diagnostic(&mut stage2_error) {
                Ok(response) if response.trim().is_empty() => String::new(),
                Ok(response) => format!("; diagnostic: {}", response.trim()),
                Err(read_error) => format!("; diagnostic unavailable: {read_error}"),
            };
            let status = match status {
                Ok(status) => status.to_string(),
                Err(wait_error) => format!("wait failed: {wait_error}"),
            };
            return Err(io::Error::other(format!(
                "verify launch-stage PID namespace: {error}; stage 2 {status}{diagnostic}"
            )));
        }
        if let Err(error) = application_cgroup.attach(child.id()) {
            let _ = child.kill();
            let status = child.wait();
            drop(proof_writer);
            let diagnostic = match read_launch_diagnostic(&mut stage2_error) {
                Ok(response) if response.trim().is_empty() => String::new(),
                Ok(response) => format!("; diagnostic: {}", response.trim()),
                Err(read_error) => format!("; diagnostic unavailable: {read_error}"),
            };
            let status = match status {
                Ok(status) => status.to_string(),
                Err(wait_error) => format!("wait failed: {wait_error}"),
            };
            return Err(io::Error::other(format!(
                "attach launch-stage PID to application cgroup: {error}; stage 2 {status}{diagnostic}"
            )));
        }
        // Phase two, and it comes BEFORE the proof write on purpose. That write is
        // what releases stage 2, and `Command::spawn` has already returned with
        // stage 2 runnable — so completing afterwards would leave a window in
        // which the application connects while its registration is still pending.
        // The broker refuses a strict descendant of a pending registrant, which is
        // right, and it fixes identity AT ACCEPT, so such a connection is denied
        // for its whole life however quickly the registration then completes.
        //
        // A failed completion kills the jail rather than launching one the broker
        // has no record of: an unregistered application resolves `Unconfined`,
        // which is full portal access for the one process that is certainly
        // confined. This is applications/bus.md's "stage 1 refuses to proceed without the token",
        // placed where it is actually enforceable.
        // Phase two runs after installing the user namespace map. EXTERNAL
        // must claim our inside UID; the broker retains its outside credential.
        if let Err(error) = crate::bus::complete(
            &application.bus_socket,
            inside_identity.uid,
            &registration,
            child.id(),
        ) {
            let _ = child.kill();
            let status = child.wait();
            drop(proof_writer);
            let diagnostic = match read_launch_diagnostic(&mut stage2_error) {
                Ok(response) if response.trim().is_empty() => String::new(),
                Ok(response) => format!("; diagnostic: {}", response.trim()),
                Err(read_error) => format!("; diagnostic unavailable: {read_error}"),
            };
            let status = match status {
                Ok(status) => status.to_string(),
                Err(wait_error) => format!("wait failed: {wait_error}"),
            };
            return Err(io::Error::other(format!(
                "complete jail instance {instance:?}: {error}; stage 2 {status}{diagnostic}"
            )));
        }

        if let Err(error) = proof_writer.write_all(&token) {
            let _ = child.kill();
            let status = child.wait();
            drop(proof_writer);
            let diagnostic = match read_launch_diagnostic(&mut stage2_error) {
                Ok(response) if response.trim().is_empty() => String::new(),
                Ok(response) => format!("; diagnostic: {}", response.trim()),
                Err(read_error) => format!("; diagnostic unavailable: {read_error}"),
            };
            let status = match status {
                Ok(status) => status.to_string(),
                Err(wait_error) => format!("wait failed: {wait_error}"),
            };
            return Err(io::Error::other(format!(
                "write launch-stage proof: {error}; stage 2 {status}{diagnostic}"
            )));
        }
        let response = match read_launch_diagnostic(&mut stage2_error) {
            Ok(response) => response,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let status = child.wait()?;
        drop(proof_writer);
        if !status.success() {
            let detail = response.trim();
            if !detail.is_empty() {
                return Err(io::Error::other(format!(
                    "application jail exited unsuccessfully: {status}: {detail}"
                )));
            }
            return Err(io::Error::other(format!(
                "application jail exited unsuccessfully: {status}"
            )));
        }
        if !response.is_empty() {
            return Err(io::Error::other(format!(
                "successful application jail returned a diagnostic: {:?}",
                response.trim()
            )));
        }
        Ok(())
    })();
    let cgroup_result = application_cgroup.finish();
    match (launch_result, cgroup_result) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(error), Ok(Some(report))) => Err(io::Error::other(format!(
            "{error}; application cgroup diagnostics: {}",
            report.diagnostic()
        ))),
        (Err(error), Ok(None)) => Err(error),
        (Ok(()), Err(error)) => Err(io::Error::other(format!(
            "application exited successfully but cgroup cleanup failed: {error}"
        ))),
        (Err(launch), Err(cgroup)) => Err(io::Error::other(format!(
            "{launch}; application cgroup cleanup: {cgroup}"
        ))),
    }
}

fn read_launch_diagnostic(reader: &mut impl Read) -> io::Result<String> {
    let mut response = Vec::new();
    reader
        .take((STAGE2_OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut response)?;
    if response.len() > STAGE2_OUTPUT_LIMIT {
        return Err(io::Error::other(
            "launch-stage diagnostic exceeded 4096 bytes",
        ));
    }
    String::from_utf8(response)
        .map_err(|e| io::Error::other(format!("launch-stage diagnostic is not UTF-8: {e}")))
}

pub fn write_filter(filter: authority::ApplicationFilter) -> io::Result<()> {
    seccomp::write_filter(filter, io::stdout().lock())
}

// The `workspace` kind (applications/jail.md). Its stages are the
// application launch's, with three differences: a plan of the host's own
// system trees and the spec's directories at their real paths rather than
// a package; its own seccomp program; and stdio that is one stream socket,
// the launcher's channel to the entry, rather than null devices.

/// The outer process, before it starts the session bootstrap: it dies with
/// the program that launched it, as stage 1 dies with it, so killing or
/// losing the launcher ends the instance. The launcher names its own pid,
/// which the direct parent must be once the signal is armed: a launcher
/// that ended first has left td-jail some other parent, and is refused.
pub fn tie_workspace_to_launcher(launcher: Option<&OsString>) -> io::Result<()> {
    let launcher = parse_launcher(launcher)?;
    sys::set_parent_death_signal()?;
    require_direct_parent(launcher, &fs::read_to_string("/proc/self/stat")?)
}

fn parse_launcher(launcher: Option<&OsString>) -> io::Result<u32> {
    launcher
        .and_then(|pid| pid.to_str())
        .filter(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|pid| pid.parse::<u32>().ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace usage: td-jail --workspace LAUNCHER-PID SPEC [ARG...]",
            )
        })
}

/// The launcher's channel: standard input and output are one stream socket,
/// a connection root's intake accepted when the caller is a ledger
/// account's (`intake`).
fn require_workspace_channel(intake: bool) -> io::Result<()> {
    let input = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?).metadata()?;
    let output = fs::File::from(io::stdout().as_fd().try_clone_to_owned()?).metadata()?;
    if !input.file_type().is_socket() || (input.dev(), input.ino()) != (output.dev(), output.ino())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a workspace launch's standard input and output must be one socket, its channel",
        ));
    }
    // Read in the launcher's network namespace, before the unshare.
    workspace::require_stream_pair(&fs::read_to_string("/proc/net/unix")?, input.ino(), intake)
}

/// Stage 2's side of it: its stdout is the channel, and no terminal
/// controls it.
fn require_stage2_channel() -> io::Result<()> {
    let containment = process_containment(&fs::read_to_string("/proc/self/stat")?)?;
    if containment.terminal != 0 {
        return Err(io::Error::other(format!(
            "workspace stage 2 has controlling terminal {}",
            terminal_field(containment.terminal)
        )));
    }
    let output = fs::File::from(io::stdout().as_fd().try_clone_to_owned()?).metadata()?;
    if !output.file_type().is_socket() {
        return Err(io::Error::other(
            "workspace stage 2 stdout is not the channel socket",
        ));
    }
    Ok(())
}

pub fn launch_workspace(
    admission: &impl crate::allocation::Reservations,
    plan: WorkspacePlan,
) -> io::Result<()> {
    let outside_identity = current_identity()?;
    if outside_identity.uid == 0
        || outside_identity.gid == 0
        || outside_identity.uid != plan.uid
        || outside_identity.gid != plan.gid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace launch identity changed after admission",
        ));
    }
    require_workspace_channel(plan.intake)?;
    // The caller is itself inside: worktrees keep their owner, so git's
    // ownership check and a listing read as they do outside.
    let inside_identity = outside_identity;
    let before = NamespaceSnapshot::read()?;
    let token = random_token()?;
    let executable = std::env::current_exe()?;
    crate::write_stderr_line(WORKSPACE_DEGRADATION)?;
    sys::unshare_namespaces(!plan.shared_network).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("the workspace kind requires namespace confinement: {error}"),
        )
    })?;
    install_launch_identity_maps(inside_identity, outside_identity, true)?;
    NamespaceSnapshot::read()?.require_application_change(&before, !plan.shared_network)?;
    if !plan.shared_network {
        sys::bring_up_loopback()
            .map_err(|e| io::Error::other(format!("bring up isolated loopback: {e}")))?;
    }
    // The runtime's lock stays with stage 1, which outlives the entry:
    // td-app collects no generation a launch holds.
    let runtime_hold = plan
        .runtime
        .as_ref()
        .map(|runtime| u32::try_from(runtime.hold.as_raw_fd()))
        .transpose()
        .map_err(|e| io::Error::other(format!("runtime lock descriptor: {e}")))?;
    close_inherited_descriptors(runtime_hold.as_slice())?;
    prepare_workspace_mount_plan(admission, &plan, inside_identity)?;
    prepare_capability_bridge()?;

    let (proof_reader, mut proof_writer) = io::pipe()?;
    let (mut stage2_error, stage2_error_writer) = io::pipe()?;
    let arguments = stage2_workspace_arguments(
        admission,
        &token,
        LaunchIdentityMap {
            inside: inside_identity,
            outside: outside_identity,
        },
        &plan,
    )?;
    // The channel travels as stage 2's stdout, cloned after the sweep as
    // the terminal is.
    let channel = io::stdout().as_fd().try_clone_to_owned()?;
    let mut command = Command::new(executable);
    command
        .args(arguments.iter())
        .env_clear()
        .stdin(Stdio::from(proof_reader))
        .stdout(Stdio::from(channel))
        .stderr(Stdio::from(stage2_error_writer));
    let mut child = command.spawn()?;
    drop(command);
    let abandon = |child: &mut Child, stage2_error: &mut io::PipeReader, what: String| {
        let _ = child.kill();
        let status = match child.wait() {
            Ok(status) => status.to_string(),
            Err(wait_error) => format!("wait failed: {wait_error}"),
        };
        let diagnostic = match read_launch_diagnostic(stage2_error) {
            Ok(response) if response.trim().is_empty() => String::new(),
            Ok(response) => format!("; diagnostic: {}", response.trim()),
            Err(read_error) => format!("; diagnostic unavailable: {read_error}"),
        };
        io::Error::other(format!("{what}; stage 2 {status}{diagnostic}"))
    };
    if let Err(error) = require_child_pid_namespace_changed(&before, child.id()) {
        drop(proof_writer);
        return Err(abandon(
            &mut child,
            &mut stage2_error,
            format!("verify workspace stage PID namespace: {error}"),
        ));
    }
    if let Err(error) = proof_writer.write_all(&token) {
        drop(proof_writer);
        return Err(abandon(
            &mut child,
            &mut stage2_error,
            format!("write workspace stage proof: {error}"),
        ));
    }
    let response = match read_launch_diagnostic(&mut stage2_error) {
        Ok(response) => response,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let status = child.wait()?;
    drop(proof_writer);
    let detail = response.trim();
    match (status.success(), detail.is_empty()) {
        (true, true) => Ok(()),
        (true, false) => Err(io::Error::other(format!(
            "successful workspace jail returned a diagnostic: {detail:?}"
        ))),
        (false, true) => Err(io::Error::other(format!(
            "workspace jail exited unsuccessfully: {status}"
        ))),
        (false, false) => Err(io::Error::other(format!(
            "workspace jail exited unsuccessfully: {status}: {detail}"
        ))),
    }
}

fn stage2_workspace_arguments(
    admission: &impl crate::allocation::Reservations,
    token: &[u8; TOKEN_LEN],
    identity_map: LaunchIdentityMap,
    plan: &WorkspacePlan,
) -> io::Result<LaunchArguments> {
    let capacity = 29usize
        .saturating_add(plan.programs.len())
        .saturating_add(plan.aliases.len().saturating_mul(2))
        .saturating_add(plan.path.len())
        .saturating_add(plan.worktrees.len())
        .saturating_add(plan.repositories.len())
        .saturating_add(plan.chain.len().saturating_mul(3))
        .saturating_add(plan.shared.len().saturating_mul(2))
        .saturating_add(plan.arguments.len());
    let mut out = LaunchWords::new(admission, capacity)?;
    out.header(token, identity_map)?;
    out.word(STAGE2_WORKSPACE_ARG)?;
    out.word(if plan.development {
        "development"
    } else {
        "confined"
    })?;
    out.word(match ScratchMounts::for_workspace(plan) {
        ScratchMounts::Ephemeral => "ephemeral",
        ScratchMounts::Workspace => "persistent",
        ScratchMounts::Sandbox => "sandbox-tmp",
    })?;
    out.word(if plan.runtime.is_some() {
        "runtime"
    } else if plan.native_abi.is_some() {
        crate::flathub_app::NATIVE_GLIBC
    } else {
        "native"
    })?;
    out.word(STAGE2_PROGRAMS_ARG)?;
    out.number(plan.programs.len())?;
    for program in &plan.programs {
        out.word(&program.name)?;
    }
    out.word(STAGE2_ALIASES_ARG)?;
    out.number(plan.aliases.len())?;
    for alias in &plan.aliases {
        out.word(&alias.name)?;
        out.word(&alias.source)?;
    }
    out.word(STAGE2_PATH_ARG)?;
    out.number(plan.path.len())?;
    for directory in &plan.path {
        out.word(directory)?;
    }
    out.word(if plan.kvm.is_some() {
        "--sandbox-kvm-home"
    } else if plan.sandbox {
        "--sandbox-home"
    } else {
        STAGE2_HOME_ARG
    })?;
    out.word(&plan.home.target)?;
    for (name, trees) in [
        (STAGE2_WORKTREES_ARG, &plan.worktrees),
        (STAGE2_REPOSITORIES_ARG, &plan.repositories),
    ] {
        out.word(name)?;
        out.number(trees.len())?;
        for tree in trees {
            out.word(&tree.target)?;
        }
    }
    out.word(STAGE2_CHAIN_ARG)?;
    out.number(plan.chain.len())?;
    for entry in &plan.chain {
        out.word(&entry.target)?;
        out.word(if entry.read_only { "ro" } else { "rw" })?;
        out.word(if entry.source_kind == FilesystemSourceKind::File {
            "file"
        } else {
            "dir"
        })?;
    }
    out.word(STAGE2_SHARED_ARG)?;
    out.number(plan.shared.len())?;
    for grant in &plan.shared {
        out.word(&grant.target)?;
        out.word(if grant.read_only { "ro" } else { "rw" })?;
    }
    out.word(STAGE2_WORKING_DIRECTORY_ARG)?;
    out.word(plan.working_directory())?;
    out.word(STAGE2_ARGUMENTS_ARG)?;
    for argument in &plan.arguments {
        out.word(argument)?;
    }
    Ok(out.arguments)
}

fn parse_stage2_workspace<I>(
    admission: &impl crate::allocation::Reservations,
    args: &mut I,
) -> io::Result<Stage2Workspace>
where
    I: Iterator<Item = OsString>,
{
    let expect = |flag: &str, args: &mut I| {
        if args.next().as_deref() == Some(OsStr::new(flag)) {
            Ok(())
        } else {
            Err(usage_error())
        }
    };
    let tree = |value: Option<OsString>| -> io::Result<PathBuf> {
        let path = PathBuf::from(value.ok_or_else(usage_error)?);
        authority::validate_filesystem_target(&path)?;
        Ok(path)
    };
    let development = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("development") => true,
        Some("confined") => false,
        _ => return Err(usage_error()),
    };
    let scratch = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("persistent") if development => ScratchMounts::Workspace,
        Some("sandbox-tmp") if development => ScratchMounts::Sandbox,
        Some("ephemeral") => ScratchMounts::Ephemeral,
        _ => return Err(usage_error()),
    };
    let (runtime, native) = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("runtime") => (true, false),
        Some("native") => (false, false),
        Some(word) if word == crate::flathub_app::NATIVE_GLIBC => (false, true),
        _ => return Err(usage_error()),
    };
    expect(STAGE2_PROGRAMS_ARG, args)?;
    let count = parse_count(args.next(), "program count")?;
    if count == 0 || count > workspace::MAX_PROGRAMS {
        return Err(usage_error());
    }
    let mut programs = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        let name = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        if !workspace::valid_program_name(&name) || programs.contains(&name) {
            return Err(usage_error());
        }
        programs.push(name);
    }
    expect(STAGE2_ALIASES_ARG, args)?;
    let count = parse_count(args.next(), "PATH alias count")?;
    if count > crate::host_path::MAX_ALIASES {
        return Err(usage_error());
    }
    let mut aliases: Vec<crate::host_path::Alias> =
        crate::allocation::with_capacity_in(admission, count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        let name = args
            .next()
            .ok_or_else(usage_error)?
            .into_string()
            .map_err(|_| usage_error())?;
        let source = tree(args.next())?;
        workspace::refuse_replaced_tree("PATH alias source", &source, runtime, native)?;
        let alias = crate::host_path::Alias { name, source };
        workspace::admit_alias(&alias)?;
        if aliases.iter().any(|known| known.name == alias.name) {
            return Err(usage_error());
        }
        aliases.push(alias);
    }
    expect(STAGE2_PATH_ARG, args)?;
    let count = parse_count(args.next(), "path count")?;
    if count > workspace::MAX_PATH_DIRECTORIES {
        return Err(usage_error());
    }
    let mut path: Vec<PathBuf> = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        let directory = PathBuf::from(args.next().ok_or_else(usage_error)?);
        if !workspace::path_directory_named(&directory)
            || path.contains(&directory)
            || workspace::in_replaced_tree(&directory, runtime, native)
        {
            return Err(usage_error());
        }
        path.push(directory);
    }
    let (sandbox_home, kvm) = match args.next().as_deref().and_then(OsStr::to_str) {
        Some(STAGE2_HOME_ARG) if scratch != ScratchMounts::Sandbox => (false, false),
        Some("--sandbox-home") if scratch == ScratchMounts::Sandbox => (true, false),
        Some("--sandbox-kvm-home") if scratch == ScratchMounts::Sandbox => (true, true),
        _ => return Err(usage_error()),
    };
    let home = tree(args.next())?;
    expect(STAGE2_WORKTREES_ARG, args)?;
    let count = parse_count(args.next(), "worktree count")?;
    if count > workspace::MAX_TREES {
        return Err(usage_error());
    }
    let mut worktrees = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        crate::allocation::push_in(admission, &mut worktrees, tree(args.next())?)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    expect(STAGE2_REPOSITORIES_ARG, args)?;
    let count = parse_count(args.next(), "repository count")?;
    if count.saturating_add(worktrees.len()) > workspace::MAX_TREES {
        return Err(usage_error());
    }
    let mut repositories = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        crate::allocation::push_in(admission, &mut repositories, tree(args.next())?)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    expect(STAGE2_CHAIN_ARG, args)?;
    let count = parse_count(args.next(), "git chain count")?;
    if count > workspace::MAX_CHAIN {
        return Err(usage_error());
    }
    let mut chain = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        let target = tree(args.next())?;
        let read_only = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("ro") => true,
            Some("rw") => false,
            _ => return Err(usage_error()),
        };
        let source_kind = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("dir") => FilesystemSourceKind::Directory,
            // Only a directory is ever a writable link of the chain.
            Some("file") if read_only => FilesystemSourceKind::File,
            _ => return Err(usage_error()),
        };
        // Each lies inside a repository, below its top, or is a
        // worktree's own `.git`, read-only; and is named once.
        let inside = repositories
            .iter()
            .any(|top| target != *top && path_is_same_or_child(&target, top))
            || (read_only
                && source_kind == FilesystemSourceKind::File
                && target.file_name() == Some(OsStr::new(".git"))
                && target
                    .parent()
                    .is_some_and(|parent| worktrees.iter().any(|top| parent == top)));
        if !inside
            || chain
                .iter()
                .any(|entry: &Stage2Filesystem| entry.target == target)
        {
            return Err(usage_error());
        }
        chain.push(Stage2Filesystem {
            target,
            read_only,
            source_kind,
        });
    }
    expect(STAGE2_SHARED_ARG, args)?;
    let count = parse_count(args.next(), "shared count")?;
    if count
        .saturating_add(worktrees.len())
        .saturating_add(repositories.len())
        > if sandbox_home {
            workspace::MAX_TREES * 2
        } else {
            workspace::MAX_TREES
        }
    {
        return Err(usage_error());
    }
    let mut shared = crate::allocation::with_capacity_in(admission, count)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for _ in 0..count {
        let target = tree(args.next())?;
        let read_only = match args.next().as_deref().and_then(OsStr::to_str) {
            Some("ro") => true,
            Some("rw") => false,
            _ => return Err(usage_error()),
        };
        shared.push(Stage2Filesystem {
            target,
            read_only,
            source_kind: FilesystemSourceKind::Directory,
        });
    }
    expect(STAGE2_WORKING_DIRECTORY_ARG, args)?;
    let working_directory = tree(args.next())?;
    if working_directory != worktrees.first().unwrap_or(&home).as_path() {
        return Err(usage_error());
    }
    expect(STAGE2_ARGUMENTS_ARG, args)?;
    let plan = Stage2Workspace {
        development,
        scratch,
        runtime,
        native,
        kvm,
        programs,
        aliases,
        path,
        home,
        worktrees,
        repositories,
        chain,
        shared,
        working_directory,
        arguments: authority::collect_arguments(admission, args)?,
    };
    if sandbox_home {
        let name = plan
            .home
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(usage_error)?;
        let valid_home = (plan.home.parent() == Some(Path::new("/var/home"))
            && crate::primary_account::validate_name(name).is_ok())
            || (name.parse::<u32>().ok().is_some_and(|uid| {
                crate::workload_accounts::WORKLOAD_UIDS.contains(&uid)
                    && crate::workload_accounts::Kind::Sandbox.home(uid) == plan.home
            }));
        if !valid_home
            || !plan.worktrees.is_empty()
            || !plan.repositories.is_empty()
            || !plan.chain.is_empty()
            || plan.shared.iter().any(|g| {
                plan.home.starts_with(&g.target)
                    || (!g.target.starts_with(&plan.home)
                        && workspace::require_view_target(&g.target).is_err())
            })
        {
            return Err(usage_error());
        }
    }
    let skip = usize::from(sandbox_home);
    for (index, tree) in plan.trees().enumerate().skip(skip) {
        if plan
            .trees()
            .skip(index + 1)
            .any(|other| paths_overlap(tree, other))
        {
            return Err(usage_error());
        }
    }
    Ok(plan)
}

/// Stage 1's plan for a workspace: the base trees, the host's system
/// trees, or with a runtime its tree at `/usr` and `/lib` and `/lib64`
/// links in place of the host's, and selective `/etc`, the programs, the
/// home, the worktrees, the
/// shared directories, the repositories, and the git chain over them in
/// its order, each link after the one it lies on.
fn refresh_workspace_run_link(target: &Path, resolved: &Path) -> io::Result<()> {
    match fs::read_link(target) {
        Ok(existing) if existing == resolved => return Ok(()),
        Ok(_) => match fs::remove_file(target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match symlink(resolved, target) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::read_link(target).is_ok_and(|current| current == resolved) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn mount_builder_join(
    admission: &impl crate::allocation::Reservations,
    uid: u32,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let source = crate::text_in(
        admission,
        format_args!("/sys/fs/cgroup/td-workload-{uid}/builders/cgroup.procs"),
    )?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(authority::O_PATH | crate::workload_accounts::O_NOFOLLOW)
        .open(source)?;
    let expected = file.metadata()?;
    if !expected.is_file()
        || expected.uid() != uid
        || expected.gid() != uid
        || expected.mode() & 0o7222 != 0o200
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let pinned = crate::text_in(
        admission,
        format_args!("/proc/self/fd/{}", file.as_raw_fd()),
    )?;
    let target = crate::text_in(admission, format_args!("{NEW_ROOT}{BUILDER_JOIN}"))?;
    fs::File::create_new(&target)?;
    mount_private_bind(Path::new(&pinned), &target, false)?;
    let actual = fs::symlink_metadata(&target)?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn prepare_workspace_mount_plan(
    admission: &impl crate::allocation::Reservations,
    plan: &WorkspacePlan,
    identity: Identity,
) -> io::Result<()> {
    let root = cstring("/")?;
    sys::mount(None, &root, None, sys::MS_REC | sys::MS_PRIVATE, None)
        .map_err(|e| io::Error::other(format!("make mount tree private: {e}")))?;
    mount_tmpfs(
        SCRATCH_ROOT,
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        "mode=0700",
    )?;
    create_dir(NEW_ROOT, 0o755)?;
    mount_tmpfs(NEW_ROOT, sys::MS_NOSUID | sys::MS_NODEV, "mode=0755")?;
    for (path, mode) in [
        (format!("{NEW_ROOT}/dev"), 0o755),
        (format!("{NEW_ROOT}/proc"), 0o555),
        (format!("{NEW_ROOT}/tmp"), 0o1777),
        (format!("{NEW_ROOT}/var"), 0o755),
        (format!("{NEW_ROOT}/etc"), 0o755),
        (format!("{NEW_ROOT}/opt"), 0o755),
        (format!("{NEW_ROOT}/run"), 0o755),
        (PUT_OLD.to_string(), 0o700),
    ] {
        create_dir(&path, mode)?;
    }
    create_dir(&format!("{NEW_ROOT}/var/tmp"), 0o1777)?;
    create_dir(&format!("{NEW_ROOT}/opt/workspace"), 0o755)?;
    create_dir(&format!("{NEW_ROOT}{}", workspace::PROGRAM_DIR), 0o755)?;
    create_dir(&format!("{NEW_ROOT}{}", workspace::ALIAS_DIR), 0o755)?;
    for alias in &plan.aliases {
        workspace::admit_alias(alias)?;
        symlink(
            &alias.source,
            format!("{NEW_ROOT}{}/{}", workspace::ALIAS_DIR, alias.name),
        )?;
    }
    let dev = prepare_base_mounts(
        identity,
        Devices {
            terminal: plan.development,
            render: None,
        },
        true,
        ScratchMounts::for_workspace(plan),
    )?;
    if let Some(source) = &plan.kvm {
        mount_sandbox_kvm(admission, source, identity.uid)?;
    }
    if ScratchMounts::for_workspace(plan).builder_join(plan.development, plan.runtime.is_some()) {
        mount_builder_join(admission, identity.uid)?;
    }
    for grant in &plan.scratch {
        mount_grant(grant, grant.target != Path::new("/dev/shm"))?;
    }
    // Each to where the host's link resolves, when that lies in a system
    // tree the plan binds; a chain through an unbound tree, such as Guix's
    // `/var/guix/profiles`, would otherwise dangle.
    for name in workspace::RUN_LINKS {
        let host = Path::new("/run").join(name);
        if !fs::symlink_metadata(&host).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            continue;
        }
        // A dangling link, or one leaving the bound trees, has nothing to
        // point the jail's at.
        let Ok(resolved) = fs::canonicalize(&host) else {
            continue;
        };
        if in_system_tree(&resolved, plan.runtime.is_some(), plan.native_abi.is_some()) {
            let target = format!("{NEW_ROOT}/run/{name}");
            refresh_workspace_run_link(Path::new(&target), &resolved)?;
        }
    }
    for name in workspace::SYSTEM_TREES {
        if !bind_workspace_system_tree(name, plan.runtime.is_some(), plan.native_abi.is_some()) {
            continue;
        }
        bind_system_tree(name)?;
    }
    if let Some(abi) = &plan.native_abi {
        install_native_abi(admission, abi)?;
    }
    if !workspace::PROGRAM_TREES.iter().any(|name| {
        fs::symlink_metadata(format!("{NEW_ROOT}/{name}")).is_ok_and(|tree| tree.is_dir())
    }) {
        return Err(io::Error::other(
            "the host has neither a /usr nor a /td directory for the workspace kind to bind",
        ));
    }
    if let Some(runtime) = &plan.runtime {
        let bin = crate::text_in(admission, format_args!("{NEW_ROOT}/bin"))?;
        create_dir(&bin, 0o755)?;
        install_workspace_bin_links(admission, Path::new("/bin"), Path::new(&bin))?;
        create_dir(&format!("{NEW_ROOT}{RUNTIME_ROOT}"), 0o555)?;
        mount_runtime_tree(&runtime.files, WORKSPACE_RUNTIME_ALIASES)?;
        let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
        require_bind_source(
            &mountinfo,
            &runtime.files,
            Path::new(&format!("{NEW_ROOT}{RUNTIME_ROOT}")),
        )?;
    }
    prepare_workspace_etc(plan, identity)?;
    for program in &plan.programs {
        mount_workspace_program(program)?;
    }
    mount_grant(&plan.home, plan.development)?;
    for tree in &plan.worktrees {
        mount_grant(tree, true)?;
    }
    for (index, grant) in plan.shared.iter().enumerate() {
        if plan.sandbox && grant.target.starts_with(&plan.home.target) {
            mount_home_view(admission, &plan.home.target, grant, index)?;
        } else {
            mount_grant(grant, plan.development)?;
        }
    }
    for repository in &plan.repositories {
        mount_grant(repository, false)?;
    }
    for entry in &plan.chain {
        mount_grant(entry, false)?;
    }
    remount_read_only(&dev, sys::MS_NOSUID | sys::MS_NOEXEC)
}

/// Prepare the policy in our private staging tmpfs. A concurrent sandbox can
/// rename entries in the private home, so no mount or remount follows those
/// pathnames. Only the final recursive bind uses the pinned destination.
fn mount_home_view(
    admission: &impl crate::allocation::Reservations,
    home: &Path,
    grant: &FilesystemGrant,
    index: usize,
) -> io::Result<()> {
    let relative = grant.target.strip_prefix(home).map_err(io::Error::other)?;
    let root = crate::text_in(admission, format_args!("{NEW_ROOT}{}", home.display()))?;
    let staging = crate::text_in(
        admission,
        format_args!("{SCRATCH_ROOT}/td-sandbox-grant-{index}"),
    )?;
    attach_home_view(admission, Path::new(&root), relative, staging, grant)
}

fn attach_home_view(
    admission: &impl crate::allocation::Reservations,
    home: &Path,
    relative: &Path,
    staging: String,
    grant: &FilesystemGrant,
) -> io::Result<()> {
    let target = home_mountpoint(admission, home, relative)?;
    create_dir(&staging, 0o700)?;
    require_filesystem_source_identity(grant)?;
    let staged = mount_grant_at(grant, true, PathBuf::from(staging))?;
    let pinned = crate::text_in(
        admission,
        format_args!("/proc/self/fd/{}", target.as_raw_fd()),
    )?;
    mount_bind_kind(
        &staged.target,
        Path::new(&pinned),
        FilesystemSourceKind::Directory,
        "sandbox home grant",
    )?;
    let attached = workspace::joined(admission, home, relative.as_os_str())?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    require_bind_source(&mountinfo, &grant.source, &attached)
}

fn home_mountpoint(
    admission: &impl crate::allocation::Reservations,
    home: &Path,
    relative: &Path,
) -> io::Result<fs::File> {
    use crate::workload_accounts::{O_DIRECTORY, O_NOFOLLOW};
    use std::os::unix::fs::OpenOptionsExt;
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(path)
    };
    let mut directory = open(home)?;
    if relative.as_os_str().is_empty() {
        return Err(io::Error::other("grant would cover the sandbox home"));
    }
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::other("invalid grant mountpoint"));
        };
        let parent = crate::text_in(
            admission,
            format_args!("/proc/self/fd/{}", directory.as_raw_fd()),
        )?;
        let child = workspace::joined(admission, Path::new(&parent), name)?;
        match fs::create_dir(&child) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        directory = open(&child)?;
    }
    Ok(directory)
}

fn bind_workspace_system_tree(name: &str, runtime: bool, native: bool) -> bool {
    !((runtime && name == "bin") || workspace::replaced_trees(runtime, native).contains(&name))
}

/// `native-glibc`'s `/lib`, a directory of links to td's glibc shared
/// objects and `libgcc_s.so.1`, and `/lib64`, a link to it, on the root
/// before it becomes read-only.
fn install_native_abi(
    admission: &impl crate::allocation::Reservations,
    abi: &workspace::NativeAbi,
) -> io::Result<()> {
    install_native_lib(
        admission,
        NEW_ROOT,
        &workspace::native_lib_links(admission, abi)?,
    )
}

/// `install_native_abi` below `base`, which holds no `lib` or `lib64`.
fn install_native_lib(
    admission: &impl crate::allocation::Reservations,
    base: &str,
    links: &[(String, PathBuf)],
) -> io::Result<()> {
    let lib = crate::text_in(admission, format_args!("{base}/lib"))?;
    create_dir(&lib, 0o755)?;
    for (name, target) in links {
        symlink(
            target,
            workspace::joined(admission, Path::new(&lib), OsStr::new(name))?,
        )?;
    }
    symlink(
        NATIVE_LIB64_TARGET,
        crate::text_in(admission, format_args!("{base}/lib64"))?,
    )
}

/// Stage 2's check of `install_native_abi`: `/lib` is a directory of the
/// root holding exactly the links the ABI derives, again, from td's glibc,
/// and `/lib64` is the link to it. `require_planned_rows` refuses a mount
/// at or below either.
fn require_native_abi(
    admission: &impl crate::allocation::Reservations,
    abi: &workspace::NativeAbi,
) -> io::Result<()> {
    require_native_lib(admission, "", &workspace::native_lib_links(admission, abi)?)
}

/// `require_native_abi` of the tree below `base`, `""` for `/`.
fn require_native_lib(
    admission: &impl crate::allocation::Reservations,
    base: &str,
    links: &[(String, PathBuf)],
) -> io::Result<()> {
    let lib = crate::text_in(admission, format_args!("{base}/lib"))?;
    let lib64 = crate::text_in(admission, format_args!("{base}/lib64"))?;
    let context = |what: &str, e: io::Error| {
        crate::error_in(
            admission,
            e.kind(),
            format_args!("native-glibc {what}: {e}"),
        )
    };
    if !fs::symlink_metadata(&lib)
        .map_err(|e| context("/lib", e))?
        .is_dir()
        || fs::read_link(&lib64).map_err(|e| context("/lib64", e))?
            != Path::new(NATIVE_LIB64_TARGET)
    {
        return Err(io::Error::other(
            "native-glibc /lib or /lib64 is not the plan's",
        ));
    }
    let count =
        fs::read_dir(&lib)?.try_fold(0usize, |n, entry| entry.map(|_| n.saturating_add(1)))?;
    if count != links.len() {
        return Err(io::Error::other(
            "native-glibc /lib does not hold exactly its planned links",
        ));
    }
    for (name, target) in links {
        let link = workspace::joined(admission, Path::new(&lib), OsStr::new(name))?;
        if fs::read_link(link).map_err(|e| context(name, e))? != *target {
            return Err(crate::error_in(
                admission,
                io::ErrorKind::Other,
                format_args!("native-glibc /lib/{name} is not its planned link"),
            ));
        }
    }
    Ok(())
}

// td's image provides a farm of links into its store. Recreate the farm
// on the new root before it becomes read-only so shebangs and PATH agree.
fn install_workspace_bin_links(
    admission: &impl crate::allocation::Reservations,
    host: &Path,
    bin: &Path,
) -> io::Result<()> {
    for entry in fs::read_dir(host)? {
        let entry = entry?;
        let name = entry.file_name();
        if RUNTIME_PATH_TOOLS.iter().any(|tool| name == *tool)
            || WORKSPACE_RUNTIME_TOOLS
                .iter()
                .any(|(tool, _)| name == *tool)
        {
            continue;
        }
        let target = fs::read_link(workspace::joined(admission, host, &name)?)?;
        symlink(target, workspace::joined(admission, bin, &name)?)?;
    }
    for (tool, target) in WORKSPACE_RUNTIME_TOOLS {
        symlink(target, workspace::joined(admission, bin, OsStr::new(tool))?)?;
    }
    Ok(())
}

/// The caller supplies a fixed /usr/bin path beneath the held mount.
/// Neither bin nor the executable may redirect through a writable tree.
fn require_runtime_tool(target: &Path) -> io::Result<()> {
    let bin = target
        .parent()
        .ok_or_else(|| io::Error::other("missing runtime bin directory"))?;
    let executable = fs::symlink_metadata(target)?;
    if !fs::symlink_metadata(bin)?.is_dir()
        || !executable.is_file()
        || executable.mode() & 0o111 == 0
    {
        return Err(io::Error::other(
            "runtime tool must be a direct executable in the runtime bin directory",
        ));
    }
    Ok(())
}

/// One host system tree as the host has it: a link is the same link, a
/// directory a read-only, executable recursive bind, and an absent tree
/// absent.
fn bind_system_tree(name: &str) -> io::Result<()> {
    let host = Path::new("/").join(name);
    let target = format!("{NEW_ROOT}/{name}");
    match fs::symlink_metadata(&host) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            symlink(fs::read_link(&host)?, &target)
        }
        Ok(metadata) if metadata.is_dir() => {
            workspace::refuse_pseudo_filesystems(
                &fs::read_to_string("/proc/self/mountinfo")?,
                &host,
            )?;
            create_dir(&target, 0o555)?;
            mount_bind_kind(
                &host,
                Path::new(&target),
                FilesystemSourceKind::Directory,
                "host system tree",
            )?;
            apply_grant_mount_policy(Path::new(&target), true, true)
        }
        Ok(_) => Err(io::Error::other(format!(
            "host system tree {} is neither a directory nor a link",
            host.display()
        ))),
    }
}

/// Whether `path` lies in a host system tree the plan binds: with a
/// `runtime` or `native-glibc`, not in one it replaces.
fn in_system_tree(path: &Path, runtime: bool, native: bool) -> bool {
    workspace::SYSTEM_TREES
        .iter()
        .any(|tree| path_is_same_or_child(path, &Path::new("/").join(tree)))
        && !workspace::in_replaced_tree(path, runtime, native)
}

/// What a host `/etc` link becomes in the jail: the host's own text when
/// that already names a bound tree, since tools read a zone's name from
/// `/etc/localtime`'s; else where it resolves when that is in one, since a
/// chain through an unbound tree (NixOS's `/etc/static`) would dangle;
/// else the host's text. With a `runtime` or `native-glibc`, none for a
/// link that names or resolves into a tree it replaces, which would be
/// another file there.
fn bound_link_target(host: &Path, runtime: bool, native: bool) -> io::Result<Option<PathBuf>> {
    let text = fs::read_link(host)?;
    let resolved = fs::canonicalize(host).ok();
    let replaced = |path: &Path| workspace::in_replaced_tree(path, runtime, native);
    if replaced(&text) || resolved.as_deref().is_some_and(replaced) {
        return Ok(None);
    }
    if text.is_absolute() && in_system_tree(&text, runtime, native) {
        return Ok(Some(text));
    }
    match resolved {
        Some(resolved) if in_system_tree(&resolved, runtime, native) => Ok(Some(resolved)),
        _ => Ok(Some(text)),
    }
}

/// The selective `/etc`: synthesized account, group and host files, and the
/// allowlisted host entries, each as the host has it, read-only; with a
/// runtime, the runtime's loader files in place of the host's.
fn prepare_workspace_etc(plan: &WorkspacePlan, identity: Identity) -> io::Result<()> {
    let etc = PathBuf::from(format!("{NEW_ROOT}/etc"));
    let etc_text = etc
        .to_str()
        .ok_or_else(|| io::Error::other("jail etc path is not UTF-8"))?;
    mount_tmpfs(
        etc_text,
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        &format!("mode=0755,size={ETC_SIZE_BYTES}"),
    )?;
    let hostname = inherited_hostname()?;
    for (name, contents) in [
        (
            "passwd",
            workspace::passwd(identity.uid, identity.gid, &plan.home.target),
        ),
        ("group", workspace::group(identity.gid)),
        ("nsswitch.conf", NSSWITCH_CONF.to_string()),
        ("hostname", format!("{hostname}\n")),
        ("hosts", hosts(&hostname)),
    ] {
        create_file(&etc.join(name), contents.as_bytes(), 0o444)?;
    }
    for name in workspace::HOST_ETC {
        // The runtime's loader files, below, not the host's; td's glibc
        // ABI takes none, since the host's would describe the host's /lib.
        if (plan.runtime.is_some() || plan.native_abi.is_some())
            && WORKSPACE_RUNTIME_ETC.allowlist.contains(name)
        {
            continue;
        }
        let host = Path::new("/etc").join(name);
        let target = etc.join(name);
        match fs::symlink_metadata(&host) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if let Some(link) =
                    bound_link_target(&host, plan.runtime.is_some(), plan.native_abi.is_some())?
                {
                    symlink(link, &target)?;
                }
            }
            Ok(metadata) if metadata.is_file() => {
                create_file(&target, b"", 0o444)?;
                mount_bind_kind(
                    &host,
                    &target,
                    FilesystemSourceKind::File,
                    "host /etc entry",
                )?;
                apply_grant_mount_policy(&target, true, false)?;
            }
            Ok(metadata) if metadata.is_dir() => {
                create_dir(
                    target
                        .to_str()
                        .ok_or_else(|| io::Error::other("jail etc entry is not UTF-8"))?,
                    0o555,
                )?;
                mount_bind_kind(
                    &host,
                    &target,
                    FilesystemSourceKind::Directory,
                    "host /etc entry",
                )?;
                apply_grant_mount_policy(&target, true, false)?;
            }
            // A device, socket or FIFO under /etc is no configuration.
            Ok(_) => {}
        }
    }
    if let Some(runtime) = &plan.runtime {
        for entry in selected_runtime_etc(&runtime.files, &WORKSPACE_RUNTIME_ETC)? {
            mount_runtime_etc_entry(&entry, &etc)?;
        }
    }
    if plan.development {
        let path = fs::canonicalize("/etc/resolv.conf")?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            return Err(io::Error::other(
                "host resolver configuration is not a bounded regular file",
            ));
        }
        mount_resolved_file(
            &ResolvedFile {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
                size: metadata.len(),
            },
            &etc.join("resolv.conf"),
            "workspace resolver configuration",
        )?;
    }
    remount_read_only(etc_text, sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC)
}

/// A program, read-only and executable at its file name under
/// `workspace::PROGRAM_DIR`, the same file it was admitted as.
fn mount_workspace_program(program: &workspace::Program) -> io::Result<()> {
    let metadata = fs::symlink_metadata(&program.source)?;
    if !metadata.is_file() || (metadata.dev(), metadata.ino()) != (program.device, program.inode) {
        return Err(io::Error::other(format!(
            "workspace program {} changed after admission",
            program.source.display()
        )));
    }
    let target = PathBuf::from(format!("{NEW_ROOT}{}", program.target().display()));
    drop(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?,
    );
    mount_bind_kind(
        &program.source,
        &target,
        FilesystemSourceKind::File,
        "workspace program",
    )?;
    apply_grant_mount_policy(&target, true, true)?;
    let bound = fs::symlink_metadata(&target)?;
    if (bound.dev(), bound.ino()) != (program.device, program.inode) {
        return Err(io::Error::other(format!(
            "workspace program target {} is not the admitted file",
            target.display()
        )));
    }
    Ok(())
}

/// Whether `name` may be in a workspace's `/etc`: a synthesized file,
/// development's resolver, and the allowlisted host entries, but with a
/// runtime its selected loader files in place of the host's.
fn workspace_etc_name(name: &str, development: bool, runtime: Option<&[RuntimeEtcEntry]>) -> bool {
    let host = workspace::HOST_ETC.contains(&name);
    workspace::SYNTHESIZED_ETC.contains(&name)
        || (development && name == "resolv.conf")
        || match runtime {
            None => host,
            Some(selected) => {
                selected.iter().any(|entry| entry.name == name)
                    || (host && !WORKSPACE_RUNTIME_ETC.allowlist.contains(&name))
            }
        }
}

/// Stage 2's readback of a workspace plan.
fn require_workspace_mount_plan(
    admission: &impl crate::allocation::Reservations,
    plan: &Stage2Workspace,
    token: &[u8; TOKEN_LEN],
) -> io::Result<()> {
    if fs::symlink_metadata(OLD_ROOT).is_ok() {
        return Err(io::Error::other(
            "detached host root remains reachable in the fresh root",
        ));
    }
    let mountinfo = require_base_plan(
        admission,
        &[],
        plan.kvm,
        token,
        Devices {
            terminal: plan.development,
            render: None,
        },
        true,
        plan.scratch,
    )?;
    if plan.kvm {
        require_mount(
            &mountinfo,
            KVM_DEVICE,
            Some("tmpfs"),
            &["ro", "nosuid", "noexec"],
            &["rw", "nodev"],
        )?;
    }
    // The root holds the fixed trees, the host's system trees and the
    // first component of each admitted directory, and nothing else.
    let mut fixed: BTreeSet<String> = ["dev", "etc", "opt", "proc", "run", "tmp", "var"]
        .into_iter()
        .map(String::from)
        .collect();
    for tree in plan.trees() {
        if let Some(first) = tree
            .components()
            .nth(1)
            .and_then(|component| component.as_os_str().to_str())
        {
            fixed.insert(first.to_string());
        }
    }
    let present = read_dir_names("/")?;
    if let Some(missing) = fixed.difference(&present).next() {
        return Err(io::Error::other(format!("workspace root lacks /{missing}")));
    }
    if plan.native
        && !workspace::NATIVE_ABI_TREES
            .iter()
            .all(|tree| present.contains(*tree))
    {
        return Err(io::Error::other(
            "native-glibc workspace root lacks /lib or /lib64",
        ));
    }
    if let Some(stray) = present
        .difference(&fixed)
        .find(|name| !workspace::SYSTEM_TREES.contains(&name.as_str()))
    {
        return Err(io::Error::other(format!(
            "workspace root holds /{stray}, which its plan does not"
        )));
    }
    require_workspace_scaffolds(plan)?;
    require_planned_rows(plan, &mountinfo)?;
    let mut programs = false;
    for name in workspace::SYSTEM_TREES {
        if !bind_workspace_system_tree(name, plan.runtime, plan.native) {
            continue;
        }
        let path = format!("/{name}");
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(metadata) if metadata.file_type().is_symlink() => {}
            Ok(metadata) if metadata.is_dir() => {
                programs |= workspace::PROGRAM_TREES.contains(name);
                for row in grant_mount_rows(&mountinfo, Path::new(&path))? {
                    for required in ["ro", "nosuid", "nodev"] {
                        if !row.options.contains(required) {
                            return Err(io::Error::other(format!(
                                "host system tree mount {} lacks {required}",
                                row.mountpoint.display()
                            )));
                        }
                    }
                }
            }
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "workspace {path} is neither the host's tree nor its link"
                )))
            }
        }
    }
    if !programs {
        return Err(io::Error::other(
            "workspace root binds neither the host's /usr nor its /td directory",
        ));
    }
    if plan.runtime {
        require_runtime_tree(&mountinfo, token, WORKSPACE_RUNTIME_ALIASES)?;
        for (tool, target) in WORKSPACE_RUNTIME_TOOLS {
            let link = workspace::joined(admission, Path::new("/bin"), OsStr::new(tool))?;
            if fs::read_link(link)? != Path::new(target) {
                return Err(io::Error::other(
                    "workspace tool link differs from the plan",
                ));
            }
            require_runtime_tool(Path::new(target))?;
        }
    }
    if plan.native {
        require_native_abi(admission, &workspace::native_abi(admission)?)?;
    }
    let join = plan.scratch.builder_join(plan.development, plan.runtime);
    if join && !builder_join_mount(&mountinfo, current_identity()?.uid) {
        return Err(io::Error::other("invalid sandbox builder membership mount"));
    }
    for name in if plan.scratch == ScratchMounts::Workspace {
        BTreeSet::new()
    } else {
        read_dir_names("/run")?
    } {
        if join && Some(name.as_str()) == BUILDER_JOIN.strip_prefix("/run/") {
            continue;
        }
        if !workspace::RUN_LINKS.contains(&name.as_str())
            || !fs::symlink_metadata(format!("/run/{name}"))?
                .file_type()
                .is_symlink()
        {
            return Err(io::Error::other(format!(
                "workspace /run holds {name}, which its plan does not"
            )));
        }
    }
    require_mount(
        &mountinfo,
        "/etc",
        Some("tmpfs"),
        &["ro", "nosuid", "nodev", "noexec"],
        &["rw"],
    )?;
    let etc = read_dir_names("/etc")?;
    // Selected again inside, from the runtime at `/usr`.
    let runtime_etc = if plan.runtime {
        Some(selected_runtime_etc(
            Path::new(RUNTIME_ROOT),
            &WORKSPACE_RUNTIME_ETC,
        )?)
    } else if plan.native {
        // td's glibc ABI takes no loader files, the host's included.
        Some(Vec::new())
    } else {
        None
    };
    for name in workspace::SYNTHESIZED_ETC
        .iter()
        .copied()
        .chain(runtime_etc.iter().flatten().map(|entry| entry.name))
    {
        if !etc.contains(name) {
            return Err(io::Error::other(format!("workspace /etc lacks {name}")));
        }
    }
    if let Some(stray) = etc
        .iter()
        .find(|name| !workspace_etc_name(name, plan.development, runtime_etc.as_deref()))
    {
        return Err(io::Error::other(format!(
            "workspace /etc holds {stray}, which its plan does not"
        )));
    }
    require_runtime_etc_binds(&mountinfo, runtime_etc.as_deref().unwrap_or_default())?;
    for row in grant_mount_rows(&mountinfo, Path::new("/etc"))? {
        for required in ["ro", "nosuid", "nodev", "noexec"] {
            if !row.options.contains(required) {
                return Err(io::Error::other(format!(
                    "workspace /etc mount {} lacks {required}",
                    row.mountpoint.display()
                )));
            }
        }
    }
    require_names("/opt", &["workspace"])?;
    require_names("/opt/workspace", &["bin", "path"])?;
    let alias_names: Vec<&str> = plan
        .aliases
        .iter()
        .map(|alias| alias.name.as_str())
        .collect();
    require_names(workspace::ALIAS_DIR, &alias_names)?;
    for alias in &plan.aliases {
        workspace::admit_alias(alias)?;
        let target = Path::new(workspace::ALIAS_DIR).join(&alias.name);
        if fs::read_link(&target)? != alias.source {
            return Err(io::Error::other(
                "workspace PATH alias is not its planned target",
            ));
        }
    }
    let names: Vec<&str> = plan.programs.iter().map(String::as_str).collect();
    require_names(workspace::PROGRAM_DIR, &names)?;
    for name in &names {
        let path = format!("{}/{name}", workspace::PROGRAM_DIR);
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(io::Error::other(format!(
                "workspace program {path} is not a regular file"
            )));
        }
        require_mount(
            &mountinfo,
            &path,
            None,
            &["ro", "nosuid", "nodev"],
            &["rw", "noexec"],
        )?;
    }
    let home = Stage2Filesystem {
        target: plan.home.clone(),
        read_only: false,
        source_kind: FilesystemSourceKind::Directory,
    };
    require_tree_mount_policy(&mountinfo, &home, plan.development)?;
    for tree in &plan.worktrees {
        let tree = Stage2Filesystem {
            target: tree.clone(),
            read_only: false,
            source_kind: FilesystemSourceKind::Directory,
        };
        require_tree_mount_policy(&mountinfo, &tree, true)?;
    }
    for grant in &plan.shared {
        require_tree_mount_policy(&mountinfo, grant, plan.development)?;
    }
    for repository in &plan.repositories {
        let repository = Stage2Filesystem {
            target: repository.clone(),
            read_only: false,
            source_kind: FilesystemSourceKind::Directory,
        };
        require_tree_mount_policy(&mountinfo, &repository, false)?;
    }
    require_git_chain(plan, &mountinfo, token)?;
    for writable in std::iter::once(&plan.home)
        .chain(plan.worktrees.iter())
        .chain(plan.repositories.iter())
        .chain(
            plan.shared
                .iter()
                .filter(|grant| !grant.read_only)
                .map(|grant| &grant.target),
        )
    {
        let text = writable
            .to_str()
            .ok_or_else(|| io::Error::other("workspace directory is not UTF-8"))?;
        require_writable_directory(text, token)?;
    }
    Ok(())
}

/// Each mount's id, its parent's, and where it is.
fn mount_parents(mountinfo: &str) -> io::Result<Vec<(u64, u64, PathBuf)>> {
    mountinfo
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next().and_then(|field| field.parse().ok());
            let parent = fields.next().and_then(|field| field.parse().ok());
            match (id, parent, fields.nth(2)) {
                (Some(id), Some(parent), Some(point)) => {
                    Ok((id, parent, decode_mountinfo_path(point)?))
                }
                _ => Err(io::Error::other(
                    "mountinfo row has no id, parent or mount point",
                )),
            }
        })
        .collect()
}

/// The links a repository's chain must have, derived here from its fixed
/// names and its read-only `worktrees/`, not taken from the plan.
/// Each with whether it is read-only: only `objects/` and each linked
/// worktree's directory are writable.
fn required_chain(repository: &Path) -> io::Result<BTreeMap<PathBuf, bool>> {
    let mut required: BTreeMap<PathBuf, bool> = ["objects/info", "worktrees"]
        .iter()
        .chain(workspace::REPOSITORY_FILES)
        .chain(workspace::REPOSITORY_DIRECTORIES)
        .map(|name| (repository.join(name), true))
        .collect();
    required.insert(repository.join("objects"), false);
    for entry in fs::read_dir(repository.join("worktrees"))?.take(workspace::MAX_TREES + 1) {
        let linked = repository.join("worktrees").join(entry?.file_name());
        for name in workspace::LINKED_FILES {
            required.insert(linked.join(name), true);
        }
        required.insert(linked, false);
    }
    Ok(required)
}

/// Each link is the one mount at its path, mounted on the deepest link
/// or top it lies in: mounted out of order, it would lie hidden under
/// that one, and the mount seen at its path would be another.
fn require_chain_stacking(plan: &Stage2Workspace, mountinfo: &str) -> io::Result<()> {
    let parents = mount_parents(mountinfo)?;
    let row_at = |path: &Path| -> io::Result<(u64, u64)> {
        let mut rows = parents.iter().filter(|(_, _, point)| point == path);
        match (rows.next(), rows.next()) {
            (Some((id, parent, _)), None) => Ok((*id, *parent)),
            _ => Err(io::Error::other(format!(
                "git chain mount {} is not one mount",
                path.display()
            ))),
        }
    };
    for entry in &plan.chain {
        let below = plan
            .chain
            .iter()
            .map(|other| &other.target)
            .chain(plan.repositories.iter())
            .chain(plan.worktrees.iter())
            .filter(|other| **other != entry.target && path_is_same_or_child(&entry.target, other))
            .max_by_key(|other| other.components().count())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "git chain link {} lies in no top",
                    entry.target.display()
                ))
            })?;
        let (_, parent) = row_at(&entry.target)?;
        let (on, _) = row_at(below)?;
        if parent != on {
            return Err(io::Error::other(format!(
                "git chain link {} is not mounted on {}",
                entry.target.display(),
                below.display()
            )));
        }
    }
    Ok(())
}

/// Each link of the git chain is its own mount, the only one at its
/// path, mounted on the link or top it lies in, so it is the one seen
/// there; `nosuid`, `nodev` and `noexec`; read-only or writable as
/// planned, each proved by a write; and of its kind. A repository's links
/// are exactly those its names require, and it holds no other mount
/// (td-agent/DESIGN.md §8).
fn require_git_chain(
    plan: &Stage2Workspace,
    mountinfo: &str,
    token: &[u8; TOKEN_LEN],
) -> io::Result<()> {
    for repository in &plan.repositories {
        let required = required_chain(repository)?;
        let planned: BTreeMap<PathBuf, bool> = plan
            .chain
            .iter()
            .filter(|entry| path_is_same_or_child(&entry.target, repository))
            .map(|entry| (entry.target.clone(), entry.read_only))
            .collect();
        if planned != required {
            return Err(io::Error::other(format!(
                "workspace repository {}'s chain is not the one its names require",
                repository.display()
            )));
        }
    }
    require_chain_stacking(plan, mountinfo)?;
    for entry in &plan.chain {
        let rows = grant_mount_rows(mountinfo, &entry.target)?;
        let row = rows
            .iter()
            .find(|row| row.mountpoint == entry.target)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "git chain link {} is not a mount",
                    entry.target.display()
                ))
            })?;
        for required in ["nosuid", "nodev", "noexec"] {
            if !row.options.contains(required) {
                return Err(io::Error::other(format!(
                    "git chain link {} lacks {required}",
                    entry.target.display()
                )));
            }
        }
        if row.read_only != entry.read_only {
            return Err(io::Error::other(format!(
                "git chain link {} is not {} as planned",
                entry.target.display(),
                if entry.read_only {
                    "read-only"
                } else {
                    "writable"
                }
            )));
        }
        let metadata = fs::symlink_metadata(&entry.target)?;
        let kind = match entry.source_kind {
            FilesystemSourceKind::Directory => metadata.file_type().is_dir(),
            FilesystemSourceKind::File => metadata.file_type().is_file(),
        };
        if !kind {
            return Err(io::Error::other(format!(
                "git chain link {} is not of its kind",
                entry.target.display()
            )));
        }
        let text = entry
            .target
            .to_str()
            .ok_or_else(|| io::Error::other("git chain link is not UTF-8"))?;
        match (entry.read_only, entry.source_kind) {
            (false, _) => require_writable_directory(text, token)?,
            (true, FilesystemSourceKind::Directory) => require_read_only_mount(text, token)?,
            (true, FilesystemSourceKind::File) => {
                match OpenOptions::new().write(true).open(&entry.target) {
                    Err(error) if error.kind() == io::ErrorKind::ReadOnlyFilesystem => {}
                    _ => {
                        return Err(io::Error::other(format!(
                            "git chain link {} is writable",
                            entry.target.display()
                        )))
                    }
                }
            }
        }
    }
    for repository in &plan.repositories {
        for row in grant_mount_rows(mountinfo, repository)? {
            if row.mountpoint != *repository
                && !plan
                    .chain
                    .iter()
                    .any(|entry| entry.target == row.mountpoint)
            {
                return Err(io::Error::other(format!(
                    "workspace repository mount {} is not one its chain made",
                    row.mountpoint.display()
                )));
            }
        }
    }
    Ok(())
}

/// Every directory between the root and an admitted tree holds exactly the
/// next component of the trees below it, and `/var` its `tmp` besides.
fn require_workspace_scaffolds(plan: &Stage2Workspace) -> io::Result<()> {
    let mut expected: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    expected
        .entry(PathBuf::from("/var"))
        .or_default()
        .insert("tmp".into());
    for tree in plan.trees() {
        let mut parent = PathBuf::from("/");
        for component in tree.components().skip(1) {
            if parent == plan.home {
                break;
            }
            let name = component
                .as_os_str()
                .to_str()
                .ok_or_else(|| io::Error::other("workspace directory is not UTF-8"))?;
            if parent != Path::new("/") {
                expected
                    .entry(parent.clone())
                    .or_default()
                    .insert(name.to_string());
            }
            parent.push(name);
        }
    }
    for (directory, names) in &expected {
        let present = read_dir_names(
            directory
                .to_str()
                .ok_or_else(|| io::Error::other("workspace scaffold is not UTF-8"))?,
        )?;
        if &present != names {
            return Err(io::Error::other(format!(
                "workspace scaffold {} holds {present:?}, its plan {names:?}",
                directory.display()
            )));
        }
    }
    Ok(())
}

/// Every mount in the instance is one the plan made: the root, the base
/// trees, `/etc`, the programs, the host's system trees and the admitted
/// directories, or one inside them.
fn require_planned_rows(plan: &Stage2Workspace, mountinfo: &str) -> io::Result<()> {
    let mut planned: Vec<PathBuf> = ["/dev", "/proc", "/tmp", "/var/tmp", "/etc"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if plan.scratch == ScratchMounts::Workspace {
        planned.push(PathBuf::from("/run"));
    }
    planned.push(PathBuf::from(workspace::PROGRAM_DIR));
    // A runtime's tree is one bind with nothing below it.
    planned.extend(
        workspace::SYSTEM_TREES
            .iter()
            .filter(|name| bind_workspace_system_tree(name, plan.runtime, plan.native))
            .map(|name| Path::new("/").join(name)),
    );
    planned.extend(plan.trees().map(Path::to_path_buf));
    for row in grant_mount_rows(mountinfo, Path::new("/"))? {
        if row.mountpoint == Path::new(BUILDER_JOIN)
            && plan.scratch.builder_join(plan.development, plan.runtime)
        {
            continue;
        }
        if row.mountpoint != Path::new("/")
            && !(plan.runtime && row.mountpoint == Path::new(RUNTIME_ROOT))
            && !planned
                .iter()
                .any(|root| path_is_same_or_child(&row.mountpoint, root))
        {
            return Err(io::Error::other(format!(
                "workspace mount {} is not one its plan made",
                row.mountpoint.display()
            )));
        }
    }
    Ok(())
}

fn install_workspace_seccomp_filter(development: bool) -> io::Result<()> {
    let program = if development {
        seccomp::development_program()?
    } else {
        seccomp::workspace_program()?.instructions().to_vec()
    };
    sys::set_no_new_privileges()?;
    if !sys::no_new_privileges()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PR_SET_NO_NEW_PRIVS succeeded without changing its readback",
        ));
    }
    sys::install_seccomp_filter(&program, false)?;
    require_runtime_confinement()
}

/// Stage 2 of a workspace launch after its mounts: the readback, the
/// filter, then the entry, given the channel as its standard input and
/// output. No data limit is set: an instance's limits are its launcher's
/// (td-agent/DESIGN.md §8).
fn run_stage2_workspace(
    plan: &Stage2Workspace,
    token: &[u8; TOKEN_LEN],
    identity: Identity,
) -> io::Result<()> {
    let admission = crate::allocation::Alloc::UNLIMITED;
    require_workspace_mount_plan(&admission, plan, token)?;
    if current_identity()? != identity {
        return Err(io::Error::other("workspace stage 2 identity changed"));
    }
    clear_and_require_empty_capabilities()?;
    install_workspace_seccomp_filter(plan.development)?;
    if plan.kvm {
        require_kvm_node(&admission, &fs::symlink_metadata(KVM_DEVICE)?, identity.uid)?;
        // Device I/O works through a read-only bind, which prevents metadata writes.
        drop(OpenOptions::new().read(true).write(true).open(KVM_DEVICE)?);
    }
    sys::set_dumpable(false)?;
    if sys::dumpable()? {
        return Err(io::Error::other("workspace PID 1 remained dumpable"));
    }
    start_stage1_liveness_watcher()?;
    let entry = plan.entry()?;
    let channel = io::stdout();
    let mut command = Command::new(&entry);
    command
        .args(&plan.arguments)
        .env_clear()
        .envs(workspace::environment(&plan.home, &plan.path, plan.runtime))
        .envs(
            workspace::ca_environment(Path::new(authority::CA_BUNDLE_PATH).is_file())
                .iter()
                .copied(),
        )
        .stdin(Stdio::from(channel.as_fd().try_clone_to_owned()?))
        .stdout(Stdio::from(channel.as_fd().try_clone_to_owned()?))
        .stderr(Stdio::from(
            OpenOptions::new().write(true).open("/dev/null")?,
        ))
        .current_dir(&plan.working_directory);
    let child = command.spawn().map_err(|e| {
        io::Error::other(format!("launch workspace entry {}: {e}", entry.display()))
    })?;
    drop(command);
    reap_entry(child)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::panic, clippy::unwrap_used)]
    fn parse_mode(args: impl Iterator<Item = OsString>) -> io::Result<Mode> {
        super::parse_mode(&MOUNT_ADMISSION, args)
    }
    fn parse_stage2_workspace(
        args: &mut impl Iterator<Item = OsString>,
    ) -> io::Result<Stage2Workspace> {
        super::parse_stage2_workspace(&MOUNT_ADMISSION, args)
    }
    static MOUNT_ADMISSION: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;

    use super::*;

    #[test]
    fn staged_workspace_links_and_mountpoints_share_the_supplied_allowance() -> io::Result<()> {
        let links = vec![(
            "libc.so.6".to_owned(),
            PathBuf::from("/td/store/g/lib/libc.so.6"),
        )];
        for attempts in 0..64 {
            let root = td_fs::TempDir::new("workspace-allowance")?;
            let host = root.join("host");
            let bin = root.join("bin");
            fs::create_dir(&host)?;
            fs::create_dir(&bin)?;
            symlink("/td/store/git/bin/git", host.join("git"))?;
            let base = root.to_str().unwrap();
            let allowance = crate::allocation::Alloc::new(attempts);
            let result = (|| {
                home_mountpoint(&allowance, &root, Path::new("src/td"))?;
                install_workspace_bin_links(&allowance, &host, &bin)?;
                install_native_lib(&allowance, base, &links)?;
                require_native_lib(&allowance, base, &links)
            })();
            match result {
                Ok(()) => {
                    assert!(attempts > 0);
                    assert!(root.join("src/td").is_dir());
                    assert_eq!(
                        fs::read_link(bin.join("git"))?,
                        Path::new("/td/store/git/bin/git")
                    );
                    assert_eq!(fs::read_link(bin.join("sh"))?, Path::new("/usr/bin/bash"));
                    assert_eq!(fs::read_link(root.join("lib64"))?, Path::new("/lib"));
                    return Ok(());
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory, "{error}"),
            }
        }
        panic!("workspace mount staging never admitted")
    }

    #[test]
    fn nested_home_grant_targets_require_real_directories() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-home-targets")?;
        home_mountpoint(&MOUNT_ADMISSION, &home, Path::new("src/td"))?;
        home_mountpoint(&MOUNT_ADMISSION, &home, Path::new("src/td"))?;
        symlink("src", home.join("link"))?;
        fs::write(home.join("file"), "")?;
        for invalid in [
            "",
            "../escape",
            "/tmp",
            "file",
            "link/child",
            "src/../child",
        ] {
            assert!(
                home_mountpoint(&MOUNT_ADMISSION, &home, Path::new(invalid)).is_err(),
                "{invalid}"
            );
        }
        assert!(!home.join("src/child").exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires unprivileged user and mount namespaces"]
    fn private_home_with_real_nested_grants() -> io::Result<()> {
        const DIR: &str = "TD_JAIL_TEST_HOME_GRANT_DIR";
        let Some(fixture) = std::env::var_os(DIR) else {
            let fixture = td_fs::TempDir::new("sandbox-nested-grants")?;
            let result = Command::new("unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--propagation",
                    "private",
                ])
                .arg(std::env::current_exe()?)
                .args([
                    "--ignored",
                    "--exact",
                    "transition::tests::private_home_with_real_nested_grants",
                ])
                .env(DIR, fixture.as_os_str())
                .status()?;
            assert!(result.success());
            return Ok(());
        };
        let fixture = Path::new(&fixture);
        let private = fixture.join("private");
        fs::create_dir(&private)?;
        for (name, read_only) in [("checkout", false), ("reference", true)] {
            let source = fixture.join(name);
            fs::create_dir(&source)?;
            fs::write(source.join("marker"), name)?;
            let metadata = fs::metadata(&source)?;
            let grant = FilesystemGrant {
                source_device: metadata.dev(),
                source_inode: metadata.ino(),
                source_kind: FilesystemSourceKind::Directory,
                source: source.clone(),
                target: Path::new("/var/home/timmy/src").join(name),
                read_only,
            };
            let relative = Path::new("src").join(name);
            let staging = fixture.join(format!("staging-{name}"));
            attach_home_view(
                &MOUNT_ADMISSION,
                &private,
                &relative,
                staging.to_str().unwrap().to_owned(),
                &grant,
            )?;
            let inside = private.join(relative);
            assert_eq!(fs::read_to_string(inside.join("marker"))?, name);
            let write = fs::write(inside.join("changed"), "new");
            if read_only {
                assert_eq!(write.unwrap_err().kind(), io::ErrorKind::ReadOnlyFilesystem);
            } else {
                write?;
                assert_eq!(fs::read_to_string(source.join("changed"))?, "new");
            }
        }
        Ok(())
    }

    #[test]
    fn only_firefox_autotest_automation_gets_system_access() {
        let of = |words: &[&str]| -> Vec<OsString> { words.iter().map(OsString::from).collect() };
        let opted_in = |arguments: &[OsString], policy: bool, probe: bool| {
            let environment = [(OsString::from("HOME"), OsString::from("/home/td"))];
            let mut command = application_command("/app/bin/firefox", arguments, probe);
            set_application_environment(&mut command, &environment, arguments, policy);
            let found: Vec<_> = command.get_envs().collect();
            assert!(found.contains(&(
                std::ffi::OsStr::new("HOME"),
                Some(std::ffi::OsStr::new("/home/td"))
            )));
            found.contains(&(
                std::ffi::OsStr::new(AUTOMATION_SYSTEM_ACCESS),
                Some(std::ffi::OsStr::new("1")),
            ))
        };
        let automation = of(&["--marionette", "--profile", "p"]);
        for probe in [false, true] {
            assert!(opted_in(&automation, true, probe));
            assert!(!opted_in(&automation, false, probe));
            assert!(!opted_in(&of(&[]), true, probe));
            assert!(!opted_in(
                &of(&["https://localhost/--marionette"]),
                true,
                probe
            ));
            assert!(!opted_in(&of(&["--marionette-extra"]), true, probe));
        }
    }

    #[test]
    fn acquired_security_keys_release_their_descriptors_on_refusal() -> io::Result<()> {
        use std::os::fd::AsRawFd;
        for attempts in 0..=2 {
            let mut peers = Vec::new();
            let keys = (|| {
                SecurityKey::available(&crate::allocation::Alloc::new(attempts), |index| {
                    if !(17..22).contains(&index) {
                        return Ok(None);
                    }
                    let (owned, peer) = std::os::unix::net::UnixStream::pair()?;
                    peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
                    peers.push(peer);
                    let node = fs::File::from(std::os::fd::OwnedFd::from(owned));
                    Ok(Some(SecurityKey {
                        index,
                        sysfs: node.try_clone()?,
                        node,
                        syspath: PathBuf::new(),
                    }))
                })
            })();
            if attempts < 2 {
                assert_eq!(keys.err().unwrap().kind(), io::ErrorKind::OutOfMemory);
            } else {
                let keys = keys?;
                assert_eq!(keys[0].index, 17);
                assert_ne!(keys[0].node.as_raw_fd(), keys[0].sysfs.as_raw_fd());
            }
            assert_eq!(peers.len(), if attempts == 0 { 1 } else { 5 });
            for mut peer in peers {
                assert_eq!(std::io::Read::read(&mut peer, &mut [0; 1])?, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn security_key_bind_refuses_a_replacement_at_the_same_name() {
        let dir = td_fs::TempDir::new("security-key-bind").unwrap();
        let target = dir.path().join("hidraw0");
        let pinned = fs::File::create_new(&target).unwrap();
        let name = target.to_str().unwrap();
        SecurityKey::require_pinned_bind(&pinned, name).unwrap();
        fs::remove_file(&target).unwrap();
        fs::File::create_new(&target).unwrap();
        assert!(SecurityKey::require_pinned_bind(&pinned, name).is_err());
    }

    #[test]
    fn persistent_system_link_follows_host_generations() {
        let owned = td_fs::TempDir::new("system-link").unwrap();
        let link = owned.path().join("current-system");
        let log = owned.path().join("log");
        fs::write(&log, "retained").unwrap();
        for generation in ["/nix/store/first", "/nix/store/second", "/nix/store/first"] {
            refresh_workspace_run_link(&link, Path::new(generation)).unwrap();
            refresh_workspace_run_link(&link, Path::new(generation)).unwrap();
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(generation));
            assert_eq!(fs::read_to_string(&log).unwrap(), "retained");
        }
        fs::remove_file(&link).unwrap();
        fs::write(&link, "not generated").unwrap();
        assert!(refresh_workspace_run_link(&link, Path::new("/nix/store/third")).is_err());
        assert_eq!(fs::read_to_string(&link).unwrap(), "not generated");
    }

    #[test]
    fn a_chain_link_must_be_mounted_on_the_link_it_lies_in() {
        let link = |path: &str| Stage2Filesystem {
            target: PathBuf::from(path),
            read_only: true,
            source_kind: FilesystemSourceKind::Directory,
        };
        let plan = Stage2Workspace {
            development: false,
            scratch: ScratchMounts::Ephemeral,
            runtime: false,
            native: false,
            kvm: false,
            programs: vec!["a".into()],
            aliases: Vec::new(),
            path: Vec::new(),
            home: "/h".into(),
            worktrees: Vec::new(),
            repositories: vec!["/r".into()],
            chain: vec![link("/r/objects"), link("/r/objects/info")],
            shared: Vec::new(),
            working_directory: "/h".into(),
            arguments: Vec::new(),
        };
        let row = |id: u32, parent: u32, point: &str| {
            format!("{id} {parent} 0:1 / {point} rw,nosuid - ext4 /dev/a rw\n")
        };
        let stacked = [
            row(1, 0, "/"),
            row(2, 1, "/r"),
            row(3, 2, "/r/objects"),
            row(4, 3, "/r/objects/info"),
        ]
        .concat();
        assert!(require_chain_stacking(&plan, &stacked).is_ok());
        // `objects/info` mounted first lies hidden under `objects`.
        let hidden = [
            row(1, 0, "/"),
            row(2, 1, "/r"),
            row(4, 2, "/r/objects/info"),
            row(3, 2, "/r/objects"),
        ]
        .concat();
        let refused = require_chain_stacking(&plan, &hidden).unwrap_err();
        assert!(refused.to_string().contains("not mounted on"), "{refused}");
        // A second mount at a link's path, which would be the one seen.
        let doubled = [stacked.clone(), row(5, 4, "/r/objects/info")].concat();
        let refused = require_chain_stacking(&plan, &doubled).unwrap_err();
        assert!(refused.to_string().contains("not one mount"), "{refused}");
    }

    #[test]
    fn stage2_workspace_arguments_round_trip_and_refuse_overlap() {
        let grant = |path: &str, read_only: bool| FilesystemGrant {
            source: PathBuf::from(path),
            target: PathBuf::from(path),
            read_only,
            source_kind: FilesystemSourceKind::Directory,
            source_device: 1,
            source_inode: 2,
        };
        let mut plan = WorkspacePlan {
            development: false,
            shared_network: false,
            scratch: Vec::new(),
            uid: 1000,
            gid: 1000,
            programs: vec![
                workspace::Program {
                    name: "td-agent".into(),
                    source: "/w/bin/td-agent".into(),
                    device: 1,
                    inode: 3,
                },
                workspace::Program {
                    name: "td-txt".into(),
                    source: "/w/bin/td-txt".into(),
                    device: 1,
                    inode: 4,
                },
            ],
            aliases: Vec::new(),
            path: vec!["/gnu/store/x-profile/bin".into()],
            home: grant("/s/home", false),
            worktrees: vec![grant("/w/a", false)],
            repositories: vec![grant("/g/r.git", false)],
            chain: vec![
                grant("/g/r.git/objects", false),
                FilesystemGrant {
                    source_kind: FilesystemSourceKind::File,
                    ..grant("/g/r.git/config", true)
                },
                FilesystemGrant {
                    source_kind: FilesystemSourceKind::File,
                    ..grant("/w/a/.git", true)
                },
            ],
            shared: vec![grant("/d", true), grant("/e", false)],
            arguments: vec!["tool-host".into(), "--root".into()],
            runtime: None,
            native_abi: None,
            intake: false,
            sandbox: false,
            kvm: None,
        };
        let identity = Identity {
            uid: 1000,
            gid: 1000,
        };
        let arguments = stage2_workspace_arguments(
            &MOUNT_ADMISSION,
            &[7; TOKEN_LEN],
            LaunchIdentityMap {
                inside: identity,
                outside: identity,
            },
            &plan,
        )
        .unwrap()
        .iter()
        .map(OsStr::to_os_string)
        .collect::<Vec<_>>();
        let shell = fs::canonicalize("/bin/sh").unwrap();
        plan.aliases.push(crate::host_path::Alias {
            name: "td-test-sh".into(),
            source: shell.clone(),
        });
        let mut accepted = false;
        for limit in 0..=32 {
            let result = (|| {
                let admission = crate::allocation::Alloc::new(limit);
                let wire = super::stage2_workspace_arguments(
                    &admission,
                    &[7; TOKEN_LEN],
                    LaunchIdentityMap {
                        inside: identity,
                        outside: identity,
                    },
                    &plan,
                )?;
                let mut words = wire.iter().skip(7).map(OsStr::to_os_string);
                super::parse_stage2_workspace(&admission, &mut words)
            })();
            match result {
                Ok(parsed) => {
                    assert!(limit > 0);
                    assert_eq!(parsed.aliases.len(), 1);
                    assert_eq!(parsed.aliases[0].source, shell);
                    accepted = true;
                    break;
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        assert!(accepted);
        plan.aliases.clear();
        let mut rest = arguments.clone().into_iter().skip(7);
        let parsed = parse_stage2_workspace(&mut rest).unwrap();
        assert!(!parsed.runtime);
        assert!(!parsed.native);
        // `native-glibc` is the runtime word's third value, and admits no
        // path directory in the trees it replaces.
        let native_word = |path: &str| -> Vec<OsString> {
            arguments
                .iter()
                .skip(7)
                .map(|word| match word.to_str() {
                    Some("native") => OsString::from("native-glibc"),
                    Some("/gnu/store/x-profile/bin") => OsString::from(path),
                    _ => word.clone(),
                })
                .collect()
        };
        let native =
            parse_stage2_workspace(&mut native_word("/td/store/x/bin").into_iter()).unwrap();
        assert!(native.native && !native.runtime);
        assert!(parse_stage2_workspace(&mut native_word("/lib64/x").into_iter()).is_err());
        // Stage 1 says `native-glibc` exactly when the plan carries td's ABI.
        plan.native_abi = Some(workspace::NativeAbi {
            glibc_lib: "/td/store/g/lib",
            libgcc: "/td/store/c/lib/libgcc_s.so.1",
        });
        let emitted = stage2_workspace_arguments(
            &MOUNT_ADMISSION,
            &[7; TOKEN_LEN],
            LaunchIdentityMap {
                inside: identity,
                outside: identity,
            },
            &plan,
        )
        .unwrap()
        .iter()
        .map(OsStr::to_os_string)
        .collect::<Vec<_>>();
        assert!(emitted.iter().any(|word| word == "native-glibc"));
        assert!(!emitted.iter().any(|word| word == "native"));
        let emitted = parse_stage2_workspace(&mut emitted.into_iter().skip(7)).unwrap();
        assert!(emitted.native && !emitted.runtime);
        plan.native_abi = None;
        assert_eq!(parsed.programs, ["td-agent", "td-txt"]);
        assert_eq!(parsed.path, [PathBuf::from("/gnu/store/x-profile/bin")]);
        assert_eq!(
            parsed.entry().unwrap(),
            Path::new("/opt/workspace/bin/td-agent")
        );
        assert_eq!(parsed.home, Path::new("/s/home"));
        assert_eq!(parsed.worktrees, [PathBuf::from("/w/a")]);
        assert_eq!(parsed.repositories, [PathBuf::from("/g/r.git")]);
        assert_eq!(
            parsed
                .chain
                .iter()
                .map(|entry| (entry.target.clone(), entry.read_only, entry.source_kind))
                .collect::<Vec<_>>(),
            [
                (
                    PathBuf::from("/g/r.git/objects"),
                    false,
                    FilesystemSourceKind::Directory
                ),
                (
                    PathBuf::from("/g/r.git/config"),
                    true,
                    FilesystemSourceKind::File
                ),
                (PathBuf::from("/w/a/.git"), true, FilesystemSourceKind::File),
            ]
        );
        assert_eq!(parsed.working_directory, Path::new("/w/a"));
        assert_eq!(
            parsed
                .shared
                .iter()
                .map(|grant| (grant.target.clone(), grant.read_only))
                .collect::<Vec<_>>(),
            [(PathBuf::from("/d"), true), (PathBuf::from("/e"), false)]
        );
        assert_eq!(parsed.arguments, ["tool-host", "--root"]);

        let words = |text: &str| -> Vec<OsString> { text.split(' ').map(OsString::from).collect() };
        const NONE: &str = "--repositories 0 --git-chain 0";
        for bad in [
            // A working directory that is not the first worktree.
            format!("--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 1 /w {NONE} --shared 0 --working-directory /h --arguments"),
            // Overlapping trees.
            format!("--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 1 /h/w {NONE} --shared 0 --working-directory /h/w --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 {NONE} --shared 2 /d ro /d/e rw --working-directory /h --arguments"),
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --repositories 1 /h/r --git-chain 0 --shared 0 --working-directory /h --arguments".into(),
            // A chain link outside every repository and worktree, at a
            // top, twice, or a writable file; in a worktree, anything
            // but its `.git` file, read-only.
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --repositories 1 /r --git-chain 1 /h/x ro dir --shared 0 --working-directory /h --arguments".into(),
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 1 /w --repositories 0 --git-chain 1 /w/x ro file --shared 0 --working-directory /w --arguments".into(),
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 1 /w --repositories 0 --git-chain 1 /w/.git ro dir --shared 0 --working-directory /w --arguments".into(),
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --repositories 1 /r --git-chain 1 /r ro dir --shared 0 --working-directory /h --arguments".into(),
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --repositories 1 /r --git-chain 2 /r/x ro dir /r/x ro dir --shared 0 --working-directory /h --arguments".into(),
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --repositories 1 /r --git-chain 1 /r/x rw file --shared 0 --working-directory /h --arguments".into(),
            // A program name that is a path.
            format!("--programs 1 ../a --path-aliases 0 --path 0 --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments"),
            format!("--programs 0 --path-aliases 0 --path 0 --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 {NONE} --shared 1 /d rx --working-directory /h --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 0 --home h --worktrees 0 {NONE} --shared 0 --working-directory h --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h"),
            // A path directory outside the bound trees, of a bad name or
            // twice; and the shape before `--path`.
            format!("--programs 1 a --path-aliases 0 --path 1 /home/u/bin --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 1 /usr/a:b --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 2 /usr/bin /usr/bin --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments"),
            format!("--programs 1 a --path-aliases 0 --path 17 {} --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments", (0..17).map(|n| format!("/usr/{n}")).collect::<Vec<_>>().join(" ")),
            format!("--programs 1 a --home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments"),
            // The old shape, without repositories or a chain.
            "--programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --shared 0 --working-directory /h --arguments".into(),
        ] {
            assert!(
                parse_stage2_workspace(&mut words(&format!("confined ephemeral native {bad}")).into_iter()).is_err(),
                "{bad}"
            );
        }
        let good = "confined ephemeral native --programs 1 a --path-aliases 0 --path 0 --home /h --worktrees 0 --repositories 0 --git-chain 0 --shared 0 --working-directory /h --arguments";
        assert!(parse_stage2_workspace(&mut words(good).into_iter()).is_ok());

        let personal = good
            .replace("ephemeral", "sandbox-tmp")
            .replace("confined", "development")
            .replace("--home", "--sandbox-home")
            .replace("/h ", "/var/home/timmy ")
            .replace("--shared 0", "--shared 1 /var/home/timmy/src/td rw");
        assert!(parse_stage2_workspace(&mut words(&personal).into_iter()).is_ok());
        let kvm = personal.replace("--sandbox-home", "--sandbox-kvm-home");
        assert!(
            parse_stage2_workspace(&mut words(&kvm).into_iter())
                .unwrap()
                .kvm
        );
        assert!(parse_stage2_workspace(
            &mut words(&kvm.replace("development", "confined")).into_iter()
        )
        .is_err());
        for invalid in [
            personal.replace("development", "confined"),
            personal.replace("sandbox-tmp", "persistent"),
            personal.replace("sandbox-tmp", "ephemeral"),
            personal.replace("/var/home/timmy/src/td", "/var/home/timmy"),
            personal.replace("/var/home/timmy/src/td", "/etc/overlay"),
            personal.replace("/var/home/timmy", "/var/lib/td/workloads/3"),
            personal.replace("--sandbox-home", "--home"),
            personal.replace("--shared 1", "--shared 2 /var/home/timmy/src ro"),
        ] {
            assert!(
                parse_stage2_workspace(&mut words(&invalid).into_iter()).is_err(),
                "{invalid}"
            );
        }
        // The runtime word: one of two, and with a runtime no path
        // directory or alias source in a tree the runtime replaces.
        let tail =
            format!("--home /h --worktrees 0 {NONE} --shared 0 --working-directory /h --arguments");
        let usr_path = format!("--programs 1 a --path-aliases 0 --path 1 /usr/bin {tail}");
        assert!(parse_stage2_workspace(
            &mut words(&format!("confined ephemeral native {usr_path}")).into_iter()
        )
        .is_ok());
        let runtime = format!("--programs 1 a --path-aliases 0 --path 1 /td/store/x/bin {tail}");
        assert!(
            parse_stage2_workspace(
                &mut words(&format!("confined ephemeral runtime {runtime}")).into_iter()
            )
            .unwrap()
            .runtime
        );
        for bad in [
            format!("confined ephemeral runtime {usr_path}"),
            format!("confined ephemeral runtime --programs 1 a --path-aliases 0 --path 1 /lib64 {tail}"),
            format!("confined ephemeral runtime --programs 1 a --path-aliases 1 cc /usr/bin/gcc --path 0 {tail}"),
            format!("confined ephemeral flathub {runtime}"),
            format!("confined ephemeral {runtime}"),
            format!("confined runtime ephemeral {runtime}"),
        ] {
            assert!(
                parse_stage2_workspace(&mut words(&bad).into_iter()).is_err(),
                "{bad}"
            );
        }
        let mut plan = plan;
        plan.runtime = Some(workspace::WorkspaceRuntime {
            files: "/var/lib/td/runtimes/r/deploy/c/files".into(),
            hold: fs::File::open("/dev/null").unwrap(),
        });
        let arguments = stage2_workspace_arguments(
            &MOUNT_ADMISSION,
            &[7; TOKEN_LEN],
            LaunchIdentityMap {
                inside: identity,
                outside: identity,
            },
            &plan,
        )
        .unwrap()
        .iter()
        .map(OsStr::to_os_string)
        .collect::<Vec<_>>();
        assert_eq!(arguments.get(9).unwrap(), "runtime");
        let parsed = parse_stage2_workspace(&mut arguments.into_iter().skip(7)).unwrap();
        assert!(parsed.runtime);
    }

    /// In runtime mode stage 2 admits one mount at `/usr` and none below
    /// it, the replaced trees are no host trees for links, and a
    /// workspace's scaffold carries no application alias.
    #[test]
    fn a_workspace_runtime_is_one_mount_and_its_trees_hold_no_host_link() {
        let plan_of = |runtime, native| Stage2Workspace {
            development: false,
            scratch: ScratchMounts::Ephemeral,
            runtime,
            native,
            kvm: false,
            programs: vec!["a".into()],
            aliases: Vec::new(),
            path: Vec::new(),
            home: "/h".into(),
            worktrees: Vec::new(),
            repositories: Vec::new(),
            chain: Vec::new(),
            shared: Vec::new(),
            working_directory: "/h".into(),
            arguments: Vec::new(),
        };
        let plan = |runtime| plan_of(runtime, false);
        let row =
            |id: u32, point: &str| format!("{id} 1 0:1 / {point} ro,nosuid - ext4 /dev/a ro\n");
        let base = [
            row(1, "/"),
            row(2, "/h"),
            row(3, "/usr"),
            row(4, "/opt/workspace/bin"),
        ]
        .concat();
        assert!(require_planned_rows(&plan(false), &base).is_ok());
        assert!(require_planned_rows(&plan(true), &base).is_ok());
        assert!(require_planned_rows(&plan_of(false, true), &base).is_ok());
        let mounted = format!("{base}{}", row(5, BUILDER_JOIN));
        let mut sandbox = plan(false);
        sandbox.scratch = ScratchMounts::Sandbox;
        assert!(require_planned_rows(&sandbox, &mounted).is_err());
        sandbox.development = true;
        assert!(require_planned_rows(&sandbox, &mounted).is_ok());
        sandbox.runtime = true;
        assert!(require_planned_rows(&sandbox, &mounted).is_err());
        assert!(!ScratchMounts::Workspace.builder_join(true, false));
        assert!(!ScratchMounts::Ephemeral.builder_join(true, false));
        // Below the runtime's tree, or at a replaced tree's link: the
        // host's own trees may carry mounts, a runtime's carries none.
        for stray in [
            "/usr/lib/x",
            "/usr/etc",
            "/lib",
            "/lib64/y",
            "/bin",
            "/bin/sh",
        ] {
            let rows = [base.clone(), row(9, stray)].concat();
            assert!(require_planned_rows(&plan(false), &rows).is_ok(), "{stray}");
            assert!(require_planned_rows(&plan(true), &rows).is_err(), "{stray}");
            // td's glibc ABI's /lib, a directory, and /lib64, a link, lie on
            // the root and carry no mount; the host's other trees may.
            assert_eq!(
                require_planned_rows(&plan_of(false, true), &rows).is_err(),
                stray.starts_with("/lib"),
                "{stray}"
            );
        }

        // A non-application plan's root takes no application alias.
        let probe = grant_scaffold_names(false, true, false, &[]).unwrap();
        let root = probe.get(Path::new("/")).unwrap();
        for (name, _) in RUNTIME_ALIASES {
            assert!(!root.contains(*name), "{name}");
        }

        // A host `/etc` link into a replaced tree names the runtime's
        // file there, so a runtime workspace leaves it out.
        let directory = td_fs::TempDir::new("workspace-runtime-links").unwrap();
        let into_usr = directory.join("into-usr");
        symlink("/usr/share/zoneinfo/UTC", &into_usr).unwrap();
        let into_td = directory.join("into-td");
        symlink("/td/store/x-tzdata/share/zoneinfo/UTC", &into_td).unwrap();
        let into_lib = directory.join("into-lib");
        symlink("/lib/x86_64-linux-gnu/libc.so.6", &into_lib).unwrap();
        assert_eq!(
            bound_link_target(&into_usr, false, false).unwrap(),
            Some(PathBuf::from("/usr/share/zoneinfo/UTC"))
        );
        assert_eq!(bound_link_target(&into_usr, true, false).unwrap(), None);
        assert_eq!(
            bound_link_target(&into_td, true, false).unwrap(),
            Some(PathBuf::from("/td/store/x-tzdata/share/zoneinfo/UTC"))
        );
        // td's glibc ABI keeps the host's /usr and replaces its /lib.
        assert_eq!(
            bound_link_target(&into_usr, false, true).unwrap(),
            Some(PathBuf::from("/usr/share/zoneinfo/UTC"))
        );
        assert_eq!(bound_link_target(&into_lib, false, true).unwrap(), None);
        assert!(in_system_tree(Path::new("/usr/bin"), false, false));
        assert!(!in_system_tree(Path::new("/usr/bin"), true, false));
        assert!(in_system_tree(Path::new("/usr/bin"), false, true));
        assert!(!in_system_tree(Path::new("/lib64/x"), false, true));
        assert!(in_system_tree(Path::new("/td/store"), true, false));
        assert!(in_system_tree(Path::new("/td/store"), false, true));
    }

    /// td's glibc ABI binds neither of the host's loader trees; a runtime
    /// also takes `/usr` and builds `/bin`; plain native binds them all.
    #[test]
    fn native_glibc_replaces_lib_and_lib64_alone() {
        for name in workspace::SYSTEM_TREES {
            let native = bind_workspace_system_tree(name, false, true);
            assert_eq!(native, !["lib", "lib64"].contains(name), "{name}");
            assert!(bind_workspace_system_tree(name, false, false), "{name}");
        }
        assert_eq!(NATIVE_LIB64_TARGET, "/lib");
        // Its /etc takes no loader file, the host's included.
        for name in WORKSPACE_RUNTIME_ETC.allowlist {
            assert!(!workspace_etc_name(name, false, Some(&[])), "{name}");
            assert!(workspace_etc_name(name, false, None), "{name}");
        }
    }

    /// Stage 2 accepts exactly what stage 1 installs, and refuses a /lib
    /// that gained, lost or re-pointed a link, or a /lib64 elsewhere.
    #[test]
    fn stage_two_accepts_the_native_lib_stage_one_installs_and_nothing_else() {
        let temp = td_fs::TempDir::new("native-lib").unwrap();
        let links = vec![
            (
                "ld-linux-x86-64.so.2".to_string(),
                PathBuf::from("/td/store/g/lib/ld-linux-x86-64.so.2"),
            ),
            (
                "libc.so.6".to_string(),
                PathBuf::from("/td/store/g/lib/libc.so.6"),
            ),
        ];
        let fresh = |name: &str| {
            let base = temp.join(name);
            fs::create_dir(&base).unwrap();
            let base = base.to_str().unwrap().to_string();
            install_native_lib(&MOUNT_ADMISSION, &base, &links).unwrap();
            base
        };
        let base = fresh("good");
        require_native_lib(&MOUNT_ADMISSION, &base, &links).unwrap();
        assert_eq!(
            fs::read_link(format!("{base}/lib/libc.so.6")).unwrap(),
            Path::new("/td/store/g/lib/libc.so.6")
        );
        assert!(require_native_lib(&MOUNT_ADMISSION, &base, links.get(..1).unwrap()).is_err());

        let base = fresh("extra");
        symlink("/td/store/x", format!("{base}/lib/libx.so.1")).unwrap();
        assert!(require_native_lib(&MOUNT_ADMISSION, &base, &links).is_err());

        let base = fresh("repointed");
        fs::remove_file(format!("{base}/lib/libc.so.6")).unwrap();
        symlink("/elsewhere/libc.so.6", format!("{base}/lib/libc.so.6")).unwrap();
        assert!(require_native_lib(&MOUNT_ADMISSION, &base, &links).is_err());

        let base = fresh("lost");
        fs::remove_file(format!("{base}/lib/libc.so.6")).unwrap();
        assert!(require_native_lib(&MOUNT_ADMISSION, &base, &links).is_err());

        // The right count, one name swapped for another.
        let base = fresh("swapped");
        fs::remove_file(format!("{base}/lib/libc.so.6")).unwrap();
        symlink("/td/store/g/lib/libc.so.6", format!("{base}/lib/libc.so.7")).unwrap();
        assert!(require_native_lib(&MOUNT_ADMISSION, &base, &links).is_err());

        let base = fresh("lib64");
        fs::remove_file(format!("{base}/lib64")).unwrap();
        symlink("/usr/lib", format!("{base}/lib64")).unwrap();
        assert!(require_native_lib(&MOUNT_ADMISSION, &base, &links).is_err());

        let base = temp.join("empty");
        fs::create_dir(&base).unwrap();
        assert!(require_native_lib(&MOUNT_ADMISSION, base.to_str().unwrap(), &links).is_err());
    }

    #[test]
    fn workspace_runtime_bin_keeps_native_links_and_selects_shell_and_curl() {
        assert!(RUNTIME_PATH_TOOLS.contains(&"diff"));
        let root = td_fs::TempDir::new("workspace-bin").unwrap();
        let host = root.join("host");
        let bin = root.join("bin");
        fs::create_dir(&host).unwrap();
        fs::create_dir(&bin).unwrap();
        for (tool, target) in [
            ("git", "/td/store/git/bin/git"),
            ("sh", "/td/store/sh/bin/td-sh"),
            ("bash", "/td/store/sh/bin/td-sh"),
            ("curl", "/td/store/net/bin/td-net"),
        ] {
            symlink(target, host.join(tool)).unwrap();
        }
        for tool in RUNTIME_PATH_TOOLS {
            symlink("/td/store/native/bin/tool", host.join(tool)).unwrap();
        }
        install_workspace_bin_links(&MOUNT_ADMISSION, &host, &bin).unwrap();
        for tool in RUNTIME_PATH_TOOLS {
            assert!(fs::symlink_metadata(bin.join(tool)).is_err());
        }
        for (tool, target) in [
            ("git", "/td/store/git/bin/git"),
            ("sh", "/usr/bin/bash"),
            ("bash", "/usr/bin/bash"),
            ("curl", "/usr/bin/curl"),
        ] {
            assert_eq!(fs::read_link(bin.join(tool)).unwrap(), Path::new(target));
        }
    }

    #[test]
    fn workspace_runtime_tools_cannot_link_out_of_the_held_tree() {
        let root = td_fs::TempDir::new("workspace-tool-target").unwrap();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let program = bin.join("bash");
        fs::write(&program, b"").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o555)).unwrap();
        require_runtime_tool(&program).unwrap();
        symlink(&program, bin.join("curl")).unwrap();
        assert!(require_runtime_tool(&bin.join("curl")).is_err());
        let alias = root.join("redirect");
        symlink(&bin, &alias).unwrap();
        assert!(require_runtime_tool(&alias.join("bash")).is_err());
    }

    /// td-builder's guard (builder/src/stage0.rs, `HostFacts`) knows a
    /// runtime workspace on td by td's os-release beside the runtime's
    /// `/usr`. Were the runtime's os-release taken, or the host's dropped,
    /// it would see another system and take the runtime's `gcc`.
    #[test]
    fn a_runtime_workspace_keeps_the_hosts_os_release() {
        assert!(workspace::HOST_ETC.contains(&"os-release"));
        assert!(!WORKSPACE_RUNTIME_ETC.allowlist.contains(&"os-release"));
        assert!(workspace_etc_name("os-release", false, Some(&[])));
        assert!(workspace_etc_name("os-release", true, Some(&[])));
    }

    #[test]
    fn workspaces_exclude_the_host_login_profile() {
        for development in [false, true] {
            assert!(!workspace_etc_name("profile", development, None));
            assert!(!workspace_etc_name("profile", development, Some(&[])));
        }
    }

    /// The workspace kind's runtime aliases are the application kind's
    /// loader directories alone, and with `/usr` exactly the trees the
    /// runtime replaces; its `/etc` takes the loader's files from the
    /// runtime, in place of the host's, and nothing it owns.
    #[test]
    fn a_workspace_runtime_replaces_the_loader_trees_and_files_alone() {
        for alias in WORKSPACE_RUNTIME_ALIASES {
            assert!(RUNTIME_ALIASES.contains(alias), "{alias:?}");
        }
        let mut replaced: Vec<&str> = WORKSPACE_RUNTIME_ALIASES
            .iter()
            .map(|(name, _)| *name)
            .chain(std::iter::once("usr"))
            .collect();
        replaced.sort_unstable();
        assert_eq!(replaced, workspace::RUNTIME_TREES);
        assert_eq!(RUNTIME_ROOT, "/usr");

        validate_runtime_etc_allowlist(&APPLICATION_RUNTIME_ETC).unwrap();
        validate_runtime_etc_allowlist(&WORKSPACE_RUNTIME_ETC).unwrap();
        for name in WORKSPACE_RUNTIME_ETC.allowlist {
            assert!(workspace::HOST_ETC.contains(name), "{name}");
            assert!(APPLICATION_RUNTIME_ETC.allowlist.contains(name), "{name}");
        }
        for name in workspace::SYNTHESIZED_ETC {
            assert!(WORKSPACE_RUNTIME_ETC.owned.contains(name), "{name}");
        }
        // Each kind's allowlist is held to that kind's own names.
        let workspace_passwd = RuntimeEtc {
            allowlist: &["ld.so.cache", "passwd"],
            owned: WORKSPACE_OWNED_ETC_NAMES,
        };
        assert!(validate_runtime_etc_allowlist(&workspace_passwd).is_err());
        let localtime = |owned| RuntimeEtc {
            allowlist: &["localtime"],
            owned,
        };
        assert!(validate_runtime_etc_allowlist(&localtime(TD_OWNED_ETC_NAMES)).is_err());
        assert!(validate_runtime_etc_allowlist(&localtime(WORKSPACE_OWNED_ETC_NAMES)).is_ok());

        let entry = |name| RuntimeEtcEntry {
            name,
            source: Path::new("/usr/etc").join(name),
            source_kind: FilesystemSourceKind::File,
            source_device: 1,
            source_inode: 2,
        };
        let selected = [entry("ld.so.cache"), entry("ld.so.conf")];
        for name in ["passwd", "hosts", "gitconfig", "ld.so.cache", "ld.so.conf"] {
            assert!(workspace_etc_name(name, false, None), "{name}");
            assert!(workspace_etc_name(name, false, Some(&selected)), "{name}");
        }
        // The host's loader file the runtime lacks is not the host's.
        assert!(workspace_etc_name("ld.so.conf.d", false, None));
        assert!(!workspace_etc_name("ld.so.conf.d", false, Some(&selected)));
        assert!(!workspace_etc_name("resolv.conf", false, None));
        assert!(workspace_etc_name("resolv.conf", true, Some(&selected)));
        assert!(!workspace_etc_name("fonts", false, Some(&selected)));
    }
    use crate::authority::{
        mount_identities_outside_allowed_home, mount_tree_identities,
        require_grant_mount_identities, MountIdentity,
    };
    use std::io::BufRead;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn drm_device_names_and_pci_addresses_are_closed() {
        let slot = "0000:c3:00.0";
        let name = "dri/renderD128";
        let view = RenderView::parse(name.into(), slot.into()).unwrap();
        for limit in 0..2 {
            assert_eq!(
                RenderView::copy_in(&crate::allocation::Alloc::new(limit), name, slot)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::OutOfMemory
            );
        }
        assert_eq!(
            RenderView::copy_in(&crate::allocation::Alloc::new(2), name, slot).unwrap(),
            view
        );
        let devices = Devices {
            terminal: false,
            render: Some(&view),
        };
        assert_eq!(device_nodes(devices).count(), DEVICE_NODES.len() + 1);
        assert_eq!(device_nodes(devices).last(), Some((name, 226, 128)));
        for bad in [
            "kfd",
            "dri/card0",
            "dri/renderD0128",
            "dri/renderD127",
            "dri/renderD128/..",
            "dri/renderD1048576",
            "/dev/dri/renderD128",
        ] {
            assert!(RenderView::parse(bad.into(), slot.into()).is_err());
        }
        for bad in ["..", "0000:c3:00.0/..", "0000:c3:00.8", "0000:c3:20.0"] {
            assert!(RenderView::parse(name.into(), bad.into()).is_err());
        }
    }

    #[test]
    fn drm_sysfs_readback_checks_links_attributes_and_mount_sources() -> io::Result<()> {
        let dir = crate::test_temp::TempDir::new("drm-readback")?;
        let prefix = dir.path().to_str().unwrap();
        let view = RenderView::parse("dri/renderD128".into(), "0000:c3:00.0".into())?;
        let pci = "/sys/devices/0000:c3:00.0";
        let render = "/sys/devices/0000:c3:00.0/drm/renderD128";
        for path in [
            "/sys",
            "/sys/bus",
            "/sys/bus/pci",
            "/sys/bus/pci/devices",
            "/sys/dev",
            "/sys/dev/char",
            "/sys/devices",
            pci,
            &format!("{pci}/drm"),
            render,
        ] {
            create_dir(&format!("{prefix}{path}"), 0o755)?;
        }
        for (path, target) in [
            ("/sys/dev/char/226:128", render),
            ("/sys/bus/pci/devices/0000:c3:00.0", pci),
            (&format!("{render}/device"), pci),
            (&format!("{pci}/subsystem"), "/sys/bus/pci"),
        ] {
            symlink(target, format!("{prefix}{path}"))?;
        }
        let mut info = "1 0 0:1 / / ro - tmpfs tmpfs ro\n".to_string();
        let base = "/devices/pci0000:00/0000:00:08.1/0000:c3:00.0";
        for (i, name) in [
            "vendor",
            "device",
            "class",
            "revision",
            "subsystem_vendor",
            "subsystem_device",
            "uevent",
            "drm/renderD128/dev",
            "drm/renderD128/uevent",
        ]
        .iter()
        .enumerate()
        {
            let file = format!("{prefix}{pci}/{name}");
            fs::write(&file, "")?;
            info.push_str(&format!(
                "{} 1 0:2 {base}/{name} {file} ro,nosuid,nodev,noexec - sysfs sysfs rw\n",
                i + 3
            ));
        }
        let verify = |info: &str| view.sysfs(prefix, false, SysfsStep::Verify(info));
        verify(&info)?;
        let class = format!("{prefix}{pci}/class");
        fs::remove_file(&class)?;
        assert!(verify(&info).is_err());
        fs::write(&class, "")?;
        let host = format!("/sys{base}");
        let sources =
            |info: &str| view.sysfs(prefix, false, SysfsStep::Sources(Path::new(&host), info));
        let pre = format!("2 1 0:2 / /sys rw - sysfs sysfs rw\n{info}");
        sources(&pre)?;
        assert!(
            sources(&pre.replace(&format!("{base}/vendor "), &format!("{base}/device "))).is_err()
        );
        let post = format!("12 1 0:3 /dri/renderD128 /dev/dri/renderD128 ro,nosuid,noexec - devtmpfs devtmpfs rw\n{}", info.replace(prefix,""));
        require_device_mount_counts(&post, true, true, 0)?;
        let native_info = "1 2 3 4 /dev/dri/renderD128";
        require_device_mount_counts(native_info, true, false, 0)?;
        assert!(require_device_mount_counts(&post, true, false, 0).is_err());
        assert!(require_device_mount_counts(native_info, true, true, 0).is_err());
        require_device_mount_counts("", false, false, 0)?;
        assert!(require_device_mount_counts(&post, false, false, 0).is_err());
        for parent in [
            "/sys",
            "/sys/devices",
            pci,
            render,
            "/sys/devices/pci0000:00",
            "/dev/dri",
            "/dev/dri/card0",
        ] {
            let extra = format!("{post}13 1 0:5 / {parent} rw - tmpfs tmpfs rw\n");
            assert!(require_device_mount_counts(&extra, true, true, 0).is_err());
            assert!(
                require_device_mount_counts(extra.lines().last().unwrap(), false, false, 0)
                    .is_err()
            );
        }
        let with_key = format!(
            "{post}13 1 0:2 /devices/usb/hidraw2 /sys/devices/usb/hidraw2 ro - sysfs sysfs rw\n"
        );
        let native_keys=format!("{native_info}\n13 1 0:2 /devices/usb/hidraw2 /sys/devices/usb/hidraw2 ro - sysfs sysfs rw\n");
        require_device_mount_counts(&native_keys, true, false, 1)?;
        assert!(require_device_mount_counts(&native_keys, true, true, 1).is_err());
        require_device_mount_counts(&with_key, true, true, 1)?;
        assert!(require_device_mount_counts(&with_key, true, true, 0).is_err());
        for bad in [
            info.replace(" ro,", " rw,"),
            info.replace("nodev,", ""),
            info.replace("nosuid,", ""),
            info.replace(",noexec", ""),
            info.replace(base, "/devices/virtual/0000:c3:00.0"),
            info.replace(base, "/devices/0000:c3:00.0"),
            info.replace(base, "/devices/pci0000:00//0000:c3:00.0"),
            info.replacen("0:2 ", "0:4 ", 1),
            info.replacen(base, "/devices/pci0000:00/0000:c3:00.0", 1),
            info.replace(" - sysfs", " - tmpfs"),
            info.replace(&format!("{base}/vendor "), &format!("{base}/device ")),
            info.replace(&format!("{base}/class "), &format!("{base}/revision ")),
            info.replace(
                &format!("{base}/drm/renderD128/dev "),
                &format!("{base}/drm/renderD129/dev "),
            ),
            format!("{info}{info}"),
        ] {
            assert!(verify(&bad).is_err(), "{bad}");
        }
        let vendor = format!("{prefix}{pci}/vendor");
        fs::remove_file(&vendor)?;
        symlink("device", &vendor)?;
        assert!(verify(&info).is_err());
        fs::remove_file(&vendor)?;
        fs::write(&vendor, "")?;
        let other = format!("{prefix}{pci}/drm/card0");
        fs::create_dir(&other)?;
        assert!(verify(&info).is_err());
        fs::remove_dir(other)?;
        create_dir(&format!("{prefix}/sys/class"), 0o755)?;
        assert!(verify(&info).is_err());
        view.sysfs(prefix, true, SysfsStep::Verify(&info))?;
        let devices = dir.join("sys/devices");
        fs::create_dir(devices.join("pci0000:00"))?;
        let keys = [PathBuf::from(
            "/sys/devices/pci0000:00/usb/0003:a/hidraw/hidraw2",
        )];
        view.require_shared_devices(&devices, &keys)?;
        fs::set_permissions(&devices, fs::Permissions::from_mode(0o700))?;
        assert!(view.require_shared_devices(&devices, &keys).is_err());
        fs::set_permissions(&devices, fs::Permissions::from_mode(0o755))?;
        fs::create_dir(devices.join("0000:c4:00.0"))?;
        assert!(view.require_shared_devices(&devices, &keys).is_err());
        let link = format!("{prefix}/sys/dev/char/226:128");
        fs::remove_file(&link)?;
        symlink("/sys/devices/0000:c4:00.0/drm/renderD128", link)?;
        assert!(view.sysfs(prefix, true, SysfsStep::Verify(&info)).is_err());
        Ok(())
    }

    #[test]
    fn gl_mounts_are_exact_and_never_present_for_software() {
        use crate::flathub_app::{GL_DEFAULT, GL_ROOT};
        let base =
            format!("1 2 0:3 / {GL_ROOT} ro,nosuid,nodev,noexec - tmpfs tmpfs ro,size=64k\n");
        let bind = format!("2 1 0:4 /files {GL_DEFAULT} ro,nosuid,nodev - ext4 /dev/vda rw\n");
        let both = format!("{base}{bind}");
        require_gl_mounts(&both, true).unwrap();
        require_gl_mounts("", false).unwrap();
        assert!(require_gl_mounts(&both, false).is_err());
        for bad in [
            base,
            bind,
            both.replace("ro,", "rw,"),
            both.replace(",noexec", ""),
            both.replace("size=64k", "size=128k"),
            both.replace("nodev -", "nodev,noexec -"),
            format!("{both}{both}"),
            format!("{both}3 2 0:5 / {GL_DEFAULT}/lib ro - tmpfs tmpfs ro"),
        ] {
            assert!(require_gl_mounts(&bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn gl_merge_links_are_absolute_and_the_anchor_is_direct() {
        use crate::flathub_app::{GL_DEFAULT, GL_MERGE_DIRS, GL_ROOT};
        let root = crate::test_temp::TempDir::new("td-jail-gl-mount").unwrap();
        let admission = crate::allocation::Alloc::UNLIMITED;
        let prefix = root.to_str().unwrap();
        fs::create_dir_all(format!("{prefix}{GL_ROOT}")).unwrap();
        let anchor = gl_anchor(&admission, prefix).unwrap();
        fs::set_permissions(&anchor, fs::Permissions::from_mode(0o755)).unwrap();
        create_dir(&format!("{anchor}/default"), 0o755).unwrap();
        gl_links(&admission, &anchor, true).unwrap();
        gl_links(&admission, &anchor, false).unwrap();
        let mut complete = false;
        for limit in 0..128 {
            match gl_links(&crate::allocation::Alloc::new(limit), &anchor, false) {
                Ok(()) => {
                    assert!(limit > 0);
                    complete = true;
                    break;
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        assert!(complete);
        for extra in ["extra", "lib/extra"] {
            let extra = format!("{anchor}/{extra}");
            fs::write(&extra, []).unwrap();
            assert!(gl_links(&admission, &anchor, false).is_err());
            fs::remove_file(extra).unwrap();
        }
        for dir in GL_MERGE_DIRS {
            assert_eq!(
                fs::read_link(format!("{anchor}/{dir}")).unwrap(),
                Path::new(&format!("{GL_DEFAULT}/{dir}"))
            );
        }
        fs::remove_file(format!("{anchor}/lib/dri")).unwrap();
        symlink("/app/lib", format!("{anchor}/lib/dri")).unwrap();
        assert!(gl_links(&admission, &anchor, false).is_err());
        fs::rename(root.join("usr/lib"), root.join("other")).unwrap();
        symlink("../other", root.join("usr/lib")).unwrap();
        assert!(gl_anchor(&admission, prefix).is_err());
        assert_eq!(
            gl_anchor(&crate::allocation::Alloc::new(0), prefix)
                .unwrap_err()
                .kind(),
            io::ErrorKind::OutOfMemory
        );
    }

    fn temporary_directory() -> io::Result<PathBuf> {
        loop {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "td-jail-write-probe-test-{}-{sequence}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn args(values: &[&str]) -> std::vec::IntoIter<OsString> {
        values
            .iter()
            .map(|value| OsString::from(*value))
            .collect::<Vec<_>>()
            .into_iter()
    }

    fn namespace_snapshot(user: &str, mount: &str, uts: &str, network: &str) -> NamespaceSnapshot {
        NamespaceSnapshot {
            user: PathBuf::from(user),
            mount: PathBuf::from(mount),
            uts: PathBuf::from(uts),
            network: PathBuf::from(network),
            pid: PathBuf::from("pid:[1]"),
        }
    }

    #[test]
    fn application_namespace_readback_distinguishes_shared_and_isolated_networks() {
        let before = namespace_snapshot("user:[1]", "mnt:[1]", "uts:[1]", "net:[1]");
        let isolated = namespace_snapshot("user:[2]", "mnt:[2]", "uts:[2]", "net:[2]");
        let shared = namespace_snapshot("user:[2]", "mnt:[2]", "uts:[2]", "net:[1]");

        isolated.require_application_change(&before, true).unwrap();
        shared.require_application_change(&before, false).unwrap();
        assert!(shared.require_application_change(&before, true).is_err());
        assert!(isolated.require_application_change(&before, false).is_err());

        for unchanged in [
            namespace_snapshot("user:[1]", "mnt:[2]", "uts:[2]", "net:[2]"),
            namespace_snapshot("user:[2]", "mnt:[1]", "uts:[2]", "net:[2]"),
            namespace_snapshot("user:[2]", "mnt:[2]", "uts:[1]", "net:[2]"),
        ] {
            assert!(unchanged.require_application_change(&before, true).is_err());
        }
    }

    #[test]
    fn pulse_mount_plan_is_absent_or_uses_the_compiled_private_paths() {
        assert_eq!(required_run_names(false), ["user"]);
        assert_eq!(required_run_names(true), ["flatpak", "user"]);
        assert_eq!(pulse_mount_plan(None), None);
        let source = Path::new("/run/td-audio");
        assert_eq!(
            pulse_mount_plan(Some(source)),
            Some(PulseMountPlan {
                source,
                runtime_target: format!("{NEW_ROOT}/run/flatpak/pulse/server"),
                config_target: format!(
                    "{NEW_ROOT}{}",
                    crate::permissions::APPLICATION_PULSE_CONFIG_PATH
                ),
            })
        );
        assert_eq!(
            crate::permissions::APPLICATION_PULSE_CONFIG,
            "autospawn = no\nenable-shm = no\n"
        );
        assert_eq!(pulse_socket_mode(false, false), None);
        assert_eq!(pulse_socket_mode(true, true), None);
        assert_eq!(
            pulse_socket_mode(true, false),
            Some(crate::permissions::TD_AUDIO_SOCKET_MODE)
        );
    }

    /// The ceiling `td-busd` declares for one of the two names this module
    /// sends it, read out of that crate's own source.
    ///
    /// The two crates were separate one-package locks when this was written,
    /// so neither could name the other's constant; the gate now admits a
    /// sibling roster crate by path, and folding the copy is its own reviewed
    /// change. Restating the number here would be the same
    /// assumption with a comment on it; reading it is a check. The file is
    /// reached under `#[cfg(test)]` only, so the recipe — which stages
    /// `src/*.rs` and nothing else — never expands it into the target build.
    fn broker_ceiling(source: &str, name: &str) -> usize {
        let declaration = format!("const {name}: usize = ");
        let at = source
            .find(&declaration)
            .unwrap_or_else(|| panic!("td-busd no longer declares {name}"));
        let rest = &source[at + declaration.len()..];
        let end = rest
            .find(';')
            .unwrap_or_else(|| panic!("td-busd's {name} declaration is unterminated"));
        rest[..end]
            .trim()
            .replace('_', "")
            .parse()
            .unwrap_or_else(|_| panic!("td-busd's {name} is not a literal this can read"))
    }

    /// applications/bus.md's instance name is the application's own name and a fresh suffix.
    ///
    /// Fresh matters: the broker refuses a name that is already registered, so
    /// a suffix that repeated would make the second window of a program fail
    /// to launch. That is why it is not the pid — a pid is unique only among
    /// live processes, and this module spends the rest of its length not
    /// relying on that.
    #[test]
    fn an_instance_name_is_the_application_and_a_fresh_suffix() {
        let one = instance_name("firefox").unwrap();
        let two = instance_name("firefox").unwrap();
        assert!(one.starts_with("firefox-"), "{one}");
        assert_eq!(one.len(), "firefox-".len() + INSTANCE_SUFFIX_LEN * 2);
        assert_ne!(one, two, "two launches were given the same instance name");
        for name in [&one, &two] {
            let suffix = &name["firefox-".len()..];
            assert!(
                suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')),
                "the suffix is not lowercase hex: {suffix}"
            );
        }
    }

    /// Every instance name this module can build is one the broker's grammar
    /// accepts.
    ///
    /// The predicate is restated from td-busd's `valid_instance_name` rather
    /// than imported — separate locks — and the ceilings the two must agree on
    /// are read out of td-busd's source in the next test rather than restated.
    ///
    /// The application names are chosen for the ways this could go wrong: one
    /// ending in a dot and one starting with one, since a `..` anywhere is
    /// refused and appending to a name is where one could appear; the longest
    /// name `authority` will accept; and the shortest.
    #[test]
    fn an_instance_name_satisfies_the_brokers_grammar() {
        let longest = "a".repeat(crate::authority::MAX_APPLICATION_NAME_BYTES);
        let applications = [
            "firefox",
            "td-jail-fixture",
            "a",
            "a.",
            ".a",
            "x.y_z-1",
            &longest,
        ];
        for application in applications {
            for _ in 0..64 {
                let name = instance_name(application).unwrap();
                assert!(!name.is_empty());
                assert_ne!(name, ".");
                assert!(!name.contains(".."), "{name}");
                assert!(
                    name.bytes()
                        .all(|byte| byte.is_ascii_alphanumeric()
                            || matches!(byte, b'-' | b'_' | b'.')),
                    "{name}"
                );
            }
        }
    }

    /// And the broker's ceilings admit every name this module can build.
    ///
    /// Both ways of getting this wrong fail at launch rather than at build:
    /// a name too long is refused by the broker, which is a boot-time failure
    /// for the fixture and a dead application for anyone else. Neither ceiling
    /// is reachable from here, so this reads them.
    ///
    /// `cargo test` for this crate is reached whenever td-busd changes:
    /// `affected.rs` runs a changed crate's suite and every reader's, and the
    /// `include_str!` below makes this crate a reader of td-busd, an edge its
    /// reader-graph test pins.
    #[test]
    fn the_brokers_ceilings_admit_every_name_this_module_can_build() {
        const BROKER: &str = include_str!("../../td-busd/src/transport.rs");
        let application = crate::authority::MAX_APPLICATION_NAME_BYTES;
        assert!(
            application <= broker_ceiling(BROKER, "MAX_APPLICATION_ID"),
            "an application name this crate accepts is longer than an app id \
             td-busd accepts, so those applications cannot launch"
        );
        assert!(
            application + 1 + INSTANCE_SUFFIX_LEN * 2
                <= broker_ceiling(BROKER, "MAX_INSTANCE_NAME"),
            "the longest instance name this module builds is longer than an \
             instance name td-busd accepts, so those applications cannot launch"
        );
    }

    #[test]
    fn public_mode_is_only_probe_and_internal_modes_are_exact() {
        assert_eq!(parse_mode(args(&[PROBE_ARG])).unwrap(), Mode::Probe);
        assert!(parse_mode(args(&[])).is_err());
        assert!(parse_mode(args(&["firefox"])).is_err());
        assert!(parse_mode(args(&[PROBE_ARG, "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[FILTER_ARG])).unwrap(),
            Mode::WriteFilter(authority::ApplicationFilter::Standard)
        );
        for (name, filter) in [
            ("standard", authority::ApplicationFilter::Standard),
            ("mail", authority::ApplicationFilter::Mail),
            ("news", authority::ApplicationFilter::News),
            ("web", authority::ApplicationFilter::Web),
        ] {
            assert_eq!(
                parse_mode(args(&[FILTER_ARG, name])).unwrap(),
                Mode::WriteFilter(filter)
            );
        }
        assert!(parse_mode(args(&[FILTER_ARG, "extra"])).is_err());
        assert!(parse_mode(args(&[FILTER_ARG, "mail", "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[
                APPLICATION_SESSION_ARG,
                "42",
                "/bin/firefox",
                "--safe-mode",
            ]))
            .unwrap(),
            Mode::ApplicationSession {
                parent: 42,
                argv0: OsString::from("/bin/firefox"),
                arguments: vec![OsString::from("--safe-mode")],
            }
        );
        for limit in 0..=1 {
            let result = super::parse_mode(
                &crate::allocation::Alloc::new(limit),
                args(&[APPLICATION_SESSION_ARG, "42", "/bin/app", "--one"]),
            );
            if limit == 0 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            } else {
                assert!(
                    matches!(result, Ok(Mode::ApplicationSession { arguments, .. }) if arguments == [OsString::from("--one")])
                );
            }
        }
        assert!(parse_mode(args(&[APPLICATION_SESSION_ARG])).is_err());
        assert!(parse_mode(args(&[APPLICATION_SESSION_ARG, "0", "/bin/firefox"])).is_err());
        assert!(parse_mode(args(&[APPLICATION_SESSION_ARG, "+42", "/bin/firefox"])).is_err());
        assert!(parse_mode(args(&[APPLICATION_SESSION_ARG, " 42", "/bin/firefox"])).is_err());
        assert!(parse_mode(args(&[APPLICATION_SESSION_ARG, "42"])).is_err());
        let membership = "/td-user-1000/app-0123456789abcdef";
        assert_eq!(
            parse_mode(args(&[CGROUP_CLEANUP_ARG, membership])).unwrap(),
            Mode::CgroupCleanupBootstrap {
                membership: membership.into(),
            }
        );
        assert!(parse_mode(args(&[CGROUP_CLEANUP_ARG])).is_err());
        assert!(parse_mode(args(&[CGROUP_CLEANUP_ARG, "/elsewhere/app"])).is_err());
        assert!(parse_mode(args(&[CGROUP_CLEANUP_ARG, membership, "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[CGROUP_CLEANUP_WATCH_ARG, membership])).unwrap(),
            Mode::CgroupCleanupWatcher {
                membership: membership.into(),
            }
        );
        assert!(parse_mode(args(&[CGROUP_CLEANUP_WATCH_ARG])).is_err());
        assert!(parse_mode(args(&[CGROUP_CLEANUP_WATCH_ARG, "/elsewhere/app"])).is_err());
        assert!(parse_mode(args(&[CGROUP_CLEANUP_WATCH_ARG, membership, "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[REAPER_CHILD_ARG])).unwrap(),
            Mode::ReaperChild
        );
        assert_eq!(
            parse_mode(args(&[REAPER_ORPHAN_ARG])).unwrap(),
            Mode::ReaperOrphan
        );
        assert_eq!(
            parse_mode(args(&[SURVIVOR_CHILD_ARG])).unwrap(),
            Mode::SurvivorChild
        );
        assert_eq!(
            parse_mode(args(&[SURVIVOR_ORPHAN_ARG])).unwrap(),
            Mode::SurvivorOrphan
        );
        assert!(parse_mode(args(&[REAPER_CHILD_ARG, "extra"])).is_err());
        assert!(parse_mode(args(&[REAPER_ORPHAN_ARG, "extra"])).is_err());
        assert!(parse_mode(args(&[SURVIVOR_CHILD_ARG, "extra"])).is_err());
        assert!(parse_mode(args(&[SURVIVOR_ORPHAN_ARG, "extra"])).is_err());
    }

    #[test]
    fn survivor_reap_summary_does_not_grow_with_the_child_table() {
        let mut reaped = SurvivorReap::default();
        reaped.record(2, sys::SIGTERM);
        assert_eq!(
            reaped,
            SurvivorReap {
                count: 1,
                sole_child: Some((2, sys::SIGTERM)),
            }
        );
        reaped.record(3, sys::SIGKILL);
        assert_eq!(
            reaped,
            SurvivorReap {
                count: 2,
                sole_child: None,
            }
        );
    }

    #[test]
    fn cgroup_cleanup_keepalive_accepts_only_eof() {
        wait_for_parent_end(&mut io::empty()).unwrap();
        let error = wait_for_parent_end(&mut io::Cursor::new([1_u8])).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn survivor_cleanup_escalates_and_preserves_the_hard_phase_result() {
        let terminated = std::cell::Cell::new(false);
        let calls = std::cell::RefCell::new(Vec::new());
        let outcomes = std::cell::RefCell::new(std::collections::VecDeque::from([
            DrainOutcome::DeadlineExpired,
            DrainOutcome::Drained,
        ]));
        let reaped = terminate_and_reap_survivors_with(
            || {
                terminated.set(true);
                Ok(())
            },
            |timeout, reaped, force_kill| {
                calls.borrow_mut().push((timeout, force_kill));
                if force_kill {
                    reaped.record(3, sys::SIGKILL);
                }
                Ok(outcomes.borrow_mut().pop_front().unwrap())
            },
        )
        .unwrap();
        assert!(terminated.get());
        assert_eq!(
            calls.into_inner(),
            [
                (SURVIVOR_TERM_TIMEOUT, false),
                (SURVIVOR_KILL_TIMEOUT, true),
            ]
        );
        assert_eq!(
            reaped,
            SurvivorReap {
                count: 1,
                sole_child: Some((3, sys::SIGKILL)),
            }
        );
    }

    #[test]
    fn survivor_cleanup_fails_when_both_deadlines_expire() {
        let error = terminate_and_reap_survivors_with(
            || Ok(()),
            |_, _, _| Ok(DrainOutcome::DeadlineExpired),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("SIGKILL deadline before PID 1 observed ECHILD"));
    }

    #[test]
    fn stage2_carries_the_named_filter_and_refuses_one_it_cannot_hold() {
        let encoded = encode_token(&[0_u8; TOKEN_LEN]);
        let launch = |probe: &str, filter: &str| {
            parse_mode(args(&[
                STAGE2_ARG,
                &encoded,
                "1000",
                "1000",
                "1234",
                "2345",
                STAGE2_LAUNCH_ARG,
                "/app/bin/app",
                STAGE2_RESOLV_CONF_ARG,
                "absent",
                STAGE2_MACHINE_ID_ARG,
                "0123456789abcdef0123456789abcdef\n",
                STAGE2_TIMEZONE_ARG,
                NO_TIMEZONE,
                STAGE2_FIREFOX_AUTOTEST_POLICY_ARG,
                "absent",
                STAGE2_FIREFOX_SECCOMP_PROBE_ARG,
                probe,
                STAGE2_APPLICATION_FILTER_ARG,
                filter,
                STAGE2_FETCH_SOCKET_ARG,
                "absent",
                STAGE2_RUNTIME_ALIASES_ARG,
                "absent",
                STAGE2_LOADER_LIBRARY_PATH_ARG,
                "absent",
                STAGE2_TERMINAL_ARG,
                "absent",
                STAGE2_WORKING_DIRECTORY_ARG,
                "absent",
                STAGE2_ENVIRONMENT_ARG,
                "6",
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/run/user/1000/bus",
                "FLATPAK_ID",
                "org.td.App",
                "GLIBC_TUNABLES",
                "glibc.malloc.perturb=1",
                "HOME",
                "/home/td",
                "WAYLAND_DISPLAY",
                "wayland-0",
                "XDG_RUNTIME_DIR",
                "/run/user/1000",
                STAGE2_FILESYSTEMS_ARG,
                "0",
                STAGE2_RESOURCES_ARG,
                "50331648",
                "67108864",
                "32",
                "50000",
                "100000",
                "/td-user-1000/app-0123456789abcdef",
                STAGE2_ARGUMENTS_ARG,
            ]))
        };
        for filter in [
            authority::ApplicationFilter::Standard,
            authority::ApplicationFilter::Mail,
            authority::ApplicationFilter::News,
            authority::ApplicationFilter::Web,
        ] {
            let Mode::Stage2 { action, .. } = launch("absent", filter.wire()).unwrap() else {
                panic!("not a stage 2 launch");
            };
            assert!(matches!(action, Stage2Action::Launch(_)));
            assert_eq!(action.application_filter(), filter);
        }
        assert_eq!(
            Stage2Action::Probe.application_filter(),
            authority::ApplicationFilter::Standard
        );
        assert!(launch("present", "standard").is_ok());
        assert!(launch("present", "mail").is_err());
        assert!(launch("present", "news").is_err());
        assert!(launch("present", "web").is_err());
        assert!(launch("absent", "extra").is_err());
    }

    #[test]
    fn stage2_token_round_trips_and_is_strict() {
        let mut token = [0_u8; TOKEN_LEN];
        for (index, byte) in token.iter_mut().enumerate() {
            *byte = u8::try_from(index).unwrap();
        }
        let encoded = encode_token(&token);
        let machine_id = "0123456789abcdef0123456789abcdef\n";
        assert_eq!(decode_token(&OsString::from(&encoded)).unwrap(), token);
        assert!(decode_token(&OsString::from("00")).is_err());
        assert!(decode_token(&OsString::from("G0".repeat(TOKEN_LEN))).is_err());
        assert!(parse_mode(args(&[
            STAGE2_ARG,
            &encoded,
            "1000",
            "1000",
            "1000",
            "1000",
            STAGE2_PROBE_ARG,
        ]))
        .is_ok());
        assert!(matches!(
            parse_mode(args(&[
                STAGE2_ARG,
                &encoded,
                "1000",
                "1000",
                "1234",
                "2345",
                STAGE2_LAUNCH_ARG,
                "/app/bin/app",
                STAGE2_RESOLV_CONF_ARG,
                "present",
                STAGE2_MACHINE_ID_ARG,
                machine_id,
                STAGE2_TIMEZONE_ARG,
                "Europe/Berlin",
                STAGE2_FIREFOX_AUTOTEST_POLICY_ARG,
                "present",
                STAGE2_FIREFOX_SECCOMP_PROBE_ARG,
                "present",
                STAGE2_APPLICATION_FILTER_ARG,
                "standard",
                STAGE2_FETCH_SOCKET_ARG,
                "absent",
                STAGE2_RUNTIME_ALIASES_ARG,
                "absent",
                STAGE2_LOADER_LIBRARY_PATH_ARG,
                "absent",
                STAGE2_TERMINAL_ARG,
                "absent",
                STAGE2_WORKING_DIRECTORY_ARG,
                "absent",
                STAGE2_ENVIRONMENT_ARG,
                "6",
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/run/user/1000/bus",
                "FLATPAK_ID",
                "org.td.App",
                "GLIBC_TUNABLES",
                "glibc.malloc.perturb=1",
                "HOME",
                "/home/td",
                "WAYLAND_DISPLAY",
                "wayland-0",
                "XDG_RUNTIME_DIR",
                "/run/user/1000",
                STAGE2_FILESYSTEMS_ARG,
                "1",
                "/home/td/Downloads",
                "rw-dir",
                STAGE2_RESOURCES_ARG,
                "50331648",
                "67108864",
                "32",
                "50000",
                "100000",
                "/td-user-1000/app-0123456789abcdef",
                STAGE2_ARGUMENTS_ARG,
                "--flag",
            ]))
            .unwrap(),
            Mode::Stage2 {
                action: Stage2Action::Launch(launch),
                ..
            } if *launch == Stage2Launch {
                render: None,
                security_keys: Vec::new(),
                entry: "/app/bin/app".into(),
                resolv_conf: true,
                machine_id: machine_id.into(),
                timezone: Some("Europe/Berlin".into()),
                firefox_autotest_policy: true,
                firefox_seccomp_probe: true,
                application_filter: authority::ApplicationFilter::Standard,
                fetch_socket: false,
                runtime_aliases: false,
                terminal: false,
                working_directory: None,
                environment: [
                    ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
                    ("FLATPAK_ID", "org.td.App"),
                    ("GLIBC_TUNABLES", "glibc.malloc.perturb=1"),
                    ("HOME", "/home/td"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                    ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ]
                .map(|(key, value)| (OsString::from(key), OsString::from(value)))
                .to_vec(),
                filesystems: vec![Stage2Filesystem {
                    target: PathBuf::from("/home/td/Downloads"),
                    read_only: false,
                    source_kind: FilesystemSourceKind::Directory,
                }],
                resources: ResolvedResourceLimits {
                    memory_high_bytes: 50_331_648,
                    memory_max_bytes: 67_108_864,
                    pids_max: 32,
                    cpu_quota_usec: 50_000,
                    cpu_period_usec: 100_000,
                },
                cgroup_membership: "/td-user-1000/app-0123456789abcdef".into(),
                arguments: vec![OsString::from("--flag")],
            }
        ));
        assert!(parse_mode(args(&[STAGE2_ARG, &encoded])).is_err());
        assert!(parse_mode(args(&[STAGE2_ARG, &encoded, "1000", "1000", "extra"])).is_err());
        assert!(parse_mode(args(&[
            STAGE2_ARG,
            &encoded,
            "1000",
            "1000",
            "1000",
            "1000",
            STAGE2_LAUNCH_ARG,
            "/usr/bin/app",
            STAGE2_RESOLV_CONF_ARG,
            "absent",
            STAGE2_MACHINE_ID_ARG,
            machine_id,
            STAGE2_TIMEZONE_ARG,
            NO_TIMEZONE,
            STAGE2_FIREFOX_AUTOTEST_POLICY_ARG,
            "absent",
            STAGE2_RUNTIME_ALIASES_ARG,
            "absent",
            STAGE2_LOADER_LIBRARY_PATH_ARG,
            "absent",
            STAGE2_ENVIRONMENT_ARG,
            "0",
            STAGE2_FILESYSTEMS_ARG,
            "0",
            STAGE2_ARGUMENTS_ARG,
        ]))
        .is_err());
        assert!(parse_mode(args(&[
            STAGE2_ARG,
            &encoded,
            "1000",
            "1000",
            "1000",
            "1000",
            STAGE2_LAUNCH_ARG,
            "/app/bin/app",
            STAGE2_RESOLV_CONF_ARG,
            "absent",
            STAGE2_MACHINE_ID_ARG,
            machine_id,
            STAGE2_TIMEZONE_ARG,
            NO_TIMEZONE,
            STAGE2_FIREFOX_AUTOTEST_POLICY_ARG,
            "absent",
            STAGE2_RUNTIME_ALIASES_ARG,
            "absent",
            STAGE2_LOADER_LIBRARY_PATH_ARG,
            "absent",
            STAGE2_ENVIRONMENT_ARG,
            "4",
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/run/user/1000/bus",
            "WAYLAND_DISPLAY",
            "wayland-0",
            "HOME",
            "/home/td",
            "XDG_RUNTIME_DIR",
            "/run/user/1000",
            STAGE2_FILESYSTEMS_ARG,
            "0",
            STAGE2_ARGUMENTS_ARG,
        ]))
        .is_err());
        assert!(parse_mode(args(&[
            STAGE2_ARG,
            &encoded,
            "1000",
            "1000",
            "1000",
            "1000",
            STAGE2_LAUNCH_ARG,
            "/app/bin/app",
            STAGE2_RESOLV_CONF_ARG,
            "conditional",
        ]))
        .is_err());
    }

    #[test]
    fn the_caller_directory_is_mapped_through_the_grant_that_binds_it() {
        let grant = |source: &str, target: &str, source_kind| FilesystemGrant {
            source: PathBuf::from(source),
            target: PathBuf::from(target),
            read_only: false,
            source_kind,
            source_device: 1,
            source_inode: 2,
        };
        let grants = vec![
            grant("/host/src", "/home/td/src", FilesystemSourceKind::Directory),
            // Deliberately a set `authority` would REFUSE to admit — it
            // rejects grants overlapping in source or target — so this
            // pins the tie-break defensively rather than a shape a
            // resolved policy can present. The deeper binding is the one
            // that would have placed the caller's directory.
            grant(
                "/host/src/vendor",
                "/home/td/vendor",
                FilesystemSourceKind::Directory,
            ),
            grant(
                "/host/notes.txt",
                "/home/td/notes.txt",
                FilesystemSourceKind::File,
            ),
        ];
        // The common case: a directory under a grant keeps its own tail.
        assert_eq!(
            mapped_caller_directory(Path::new("/host/src/td"), &grants),
            Some(PathBuf::from("/home/td/src/td"))
        );
        // The grant's own root is the target itself.
        assert_eq!(
            mapped_caller_directory(Path::new("/host/src"), &grants),
            Some(PathBuf::from("/home/td/src"))
        );
        // The deepest grant wins, so the nested target spells it.
        assert_eq!(
            mapped_caller_directory(Path::new("/host/src/vendor/crate"), &grants),
            Some(PathBuf::from("/home/td/vendor/crate"))
        );
        // A caller outside every grant gets nothing, and keeps stage 2's `/`.
        assert_eq!(mapped_caller_directory(Path::new("/host"), &grants), None);
        assert_eq!(mapped_caller_directory(Path::new("/etc"), &grants), None);
        // A sibling whose name merely begins with a grant's is not inside it:
        // the match is by component, not by text.
        assert_eq!(
            mapped_caller_directory(Path::new("/host/srcfoo"), &grants),
            None
        );
        // A single-file grant can never be stood in, named exactly or not.
        assert_eq!(
            mapped_caller_directory(Path::new("/host/notes.txt"), &grants),
            None
        );
        // No grants at all is the same answer as no matching grant.
        assert_eq!(mapped_caller_directory(Path::new("/host/src"), &[]), None);
    }

    /// The grant's own root is the case `PathBuf` equality cannot see:
    /// joining an empty relative path appends a separator, and
    /// `Path::new("/a/b/") == Path::new("/a/b")` compares equal because
    /// both sides normalize to the same components. Stage 2 does NOT
    /// normalize — it splits on `/` and refuses an empty component — so
    /// the mapped path is checked byte for byte here, and every mapping is
    /// put through the readback stage 2 will apply.
    #[test]
    fn a_mapped_directory_is_exactly_what_stage_2_will_accept() {
        let grant = |source: &str, target: &str| FilesystemGrant {
            source: PathBuf::from(source),
            target: PathBuf::from(target),
            read_only: false,
            source_kind: FilesystemSourceKind::Directory,
            source_device: 1,
            source_inode: 2,
        };
        let grants = vec![grant("/host/src", "/home/td/src")];
        for caller in ["/host/src", "/host/src/td", "/host/src/td/deeper"] {
            let mapped = mapped_caller_directory(Path::new(caller), &grants)
                .unwrap_or_else(|| panic!("{caller} is inside the grant"));
            // Byte-exact: no trailing separator, whatever the depth.
            assert!(
                !mapped.as_os_str().as_bytes().ends_with(b"/"),
                "{caller} mapped to {mapped:?} with a trailing separator"
            );
            // And stage 2 accepts exactly what stage 1 produced.
            authority::validate_stage2_working_directory(&mapped)
                .unwrap_or_else(|error| panic!("{caller} mapped to {mapped:?}: {error}"));
        }
        assert_eq!(
            mapped_caller_directory(Path::new("/host/src"), &grants)
                .map(|mapped| mapped.into_os_string()),
            Some(OsString::from("/home/td/src"))
        );
        // A name the word cannot carry is no directory rather than a launch
        // stage 2 refuses: filenames are arbitrary bytes, and a non-UTF-8
        // one under a grant must not take the launch down.
        let awkward = PathBuf::from(OsString::from_vec(b"/host/src/\xff\xfe".to_vec()));
        assert_eq!(mapped_caller_directory(&awkward, &grants), None);
    }

    /// A directory that cannot be entered costs a fork, never the launch.
    #[test]
    fn an_entry_that_cannot_start_in_the_caller_directory_starts_without_it() {
        let attempts = std::cell::RefCell::new(Vec::new());
        // The first attempt fails the way a directory without its search
        // bit does; the fallback names none and succeeds.
        let mut refusing = |directory: Option<&Path>| -> Result<&'static str, &'static str> {
            attempts.borrow_mut().push(directory.map(Path::to_path_buf));
            match directory {
                Some(_) => Err("permission denied"),
                None => Ok("started"),
            }
        };
        assert_eq!(
            spawn_entry(Some(Path::new("/home/td/src/td")), &mut refusing),
            Ok("started")
        );
        assert_eq!(
            attempts.into_inner(),
            vec![Some(PathBuf::from("/home/td/src/td")), None]
        );
        // A caller with no directory is attempted once, without one.
        let once = std::cell::RefCell::new(Vec::new());
        let mut plain = |directory: Option<&Path>| -> Result<&'static str, &'static str> {
            once.borrow_mut().push(directory.map(Path::to_path_buf));
            Ok("started")
        };
        assert_eq!(spawn_entry(None, &mut plain), Ok("started"));
        assert_eq!(once.into_inner(), vec![None]);
        // A directory that works is used, and nothing is retried.
        let kept = std::cell::RefCell::new(Vec::new());
        let mut working = |directory: Option<&Path>| -> Result<&'static str, &'static str> {
            kept.borrow_mut().push(directory.map(Path::to_path_buf));
            Ok("started")
        };
        assert_eq!(
            spawn_entry(Some(Path::new("/home/td/src/td")), &mut working),
            Ok("started")
        );
        assert_eq!(
            kept.into_inner(),
            vec![Some(PathBuf::from("/home/td/src/td"))]
        );
        // When neither attempt can start, the failure is the one reported.
        let mut hopeless =
            |_: Option<&Path>| -> Result<&'static str, &'static str> { Err("no such entry") };
        assert_eq!(
            spawn_entry(Some(Path::new("/home/td/src/td")), &mut hopeless),
            Err("no such entry")
        );
    }

    #[test]
    fn stage2_launch_emitter_round_trips_through_the_parser() {
        let token = [7_u8; TOKEN_LEN];
        let identity = Identity {
            uid: 1000,
            gid: 1000,
        };
        let outside_identity = Identity {
            uid: 1234,
            gid: 2345,
        };
        let environment = vec![
            (
                OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                OsString::from("unix:path=/run/user/1000/bus"),
            ),
            (OsString::from("FLATPAK_ID"), OsString::from("org.td.App")),
            (OsString::from("HOME"), OsString::from("/home/td")),
            (
                OsString::from("LD_LIBRARY_PATH"),
                OsString::from("/app/lib:/app/lib/firefox"),
            ),
            (
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-0"),
            ),
            (
                OsString::from("XDG_RUNTIME_DIR"),
                OsString::from("/run/user/1000"),
            ),
        ];
        let arguments = vec![OsString::from("--flag")];
        let resources = ResolvedResourceLimits {
            memory_high_bytes: 50_331_648,
            memory_max_bytes: 67_108_864,
            pids_max: 32,
            cpu_quota_usec: 50_000,
            cpu_period_usec: 100_000,
        };
        let membership = "/td-user-1000/app-0123456789abcdef";
        let machine_id = "0123456789abcdef0123456789abcdef\n";
        let filesystems = vec![FilesystemGrant {
            source: PathBuf::from("/host/downloads"),
            target: PathBuf::from("/home/td/Downloads"),
            read_only: false,
            source_kind: FilesystemSourceKind::Directory,
            source_device: 1,
            source_inode: 2,
        }];
        let native_env: Vec<_> = environment
            .iter()
            .filter(|(key, _)| key != "LD_LIBRARY_PATH")
            .cloned()
            .collect();
        let emit_in = |admission: &crate::allocation::Alloc,
                       keys: &[SecurityKey],
                       render: Option<&RenderView>,
                       entry: &str,
                       firefox_seccomp_probe,
                       application_filter| {
            let native =
                entry == "/app/bin/td-web" || render.is_some_and(|view| view.slot.is_none());
            stage2_launch_arguments(
                admission,
                &token,
                LaunchIdentityMap {
                    inside: identity,
                    outside: outside_identity,
                },
                Stage2Invocation {
                    entry,
                    environment: if native { &native_env } else { &environment },
                    arguments: &arguments,
                },
                Stage2MountBinding {
                    render,
                    security_keys: keys,
                    filesystems: &filesystems,
                    resolv_conf: false,
                    machine_id,
                    timezone: Some("Europe/Berlin"),
                    firefox_autotest_policy: true,
                    firefox_seccomp_probe,
                    application_filter,
                    fetch_socket: false,
                    loader_library_path: (!native).then_some("/app/lib:/app/lib/firefox"),
                    runtime_aliases: !native,
                    terminal: false,
                    working_directory: Some(Path::new("/home/td/src/td")),
                },
                Stage2ResourceBinding {
                    limits: resources,
                    membership,
                },
            )
        };
        let emit = |probe, filter| {
            emit_in(&MOUNT_ADMISSION, &[], None, "/app/bin/app", probe, filter)
                .unwrap()
                .iter()
                .map(OsStr::to_os_string)
                .collect::<Vec<_>>()
        };
        let gpu = crate::flathub_app::FIREFOX_GL_LIBRARY_PATH;
        let native = RenderView::native("dri/renderD128".into()).unwrap();
        let parse_native = |entry, filter| {
            let words =
                emit_in(&MOUNT_ADMISSION, &[], Some(&native), entry, false, filter).unwrap();
            parse_mode(words.iter().map(OsStr::to_os_string))
        };
        assert!(
            matches!(parse_native("/app/bin/td-web",authority::ApplicationFilter::Web).unwrap(),
            Mode::Stage2 {action:Stage2Action::Launch(launch),..} if launch.render.as_ref()==Some(&native))
        );
        assert!(parse_native("/app/bin/td-mail", authority::ApplicationFilter::Web).is_err());
        assert!(parse_native("/app/bin/td-web", authority::ApplicationFilter::Mail).is_err());
        for device in ["dri/card0", "dri/renderD127", "dri/renderD128/../card0"] {
            assert!(RenderView::native(device.into()).is_err());
        }
        let view = RenderView::parse("dri/renderD128".into(), "0000:c3:00.0".into()).unwrap();
        let mut driver_words = emit_in(
            &MOUNT_ADMISSION,
            &[],
            Some(&view),
            "/app/bin/firefox",
            false,
            authority::ApplicationFilter::Standard,
        )
        .unwrap()
        .iter()
        .map(OsStr::to_os_string)
        .collect::<Vec<_>>();
        assert!(parse_mode(driver_words.clone().into_iter()).is_err());
        for word in &mut driver_words {
            if word == "/app/lib:/app/lib/firefox" {
                *word = gpu.into();
            }
        }
        let mut missing = driver_words.clone();
        let position = missing
            .iter()
            .position(|word| word == "--render-node")
            .unwrap();
        missing.drain(position..position + 3);
        assert!(parse_mode(missing.into_iter()).is_err());
        let Mode::Stage2 {
            action: Stage2Action::Launch(launch),
            ..
        } = parse_mode(driver_words.clone().into_iter()).unwrap()
        else {
            panic!()
        };
        assert_eq!(launch.render.as_ref().unwrap().minor, 128);
        assert!(launch
            .environment
            .iter()
            .any(|(key, value)| key == "LD_LIBRARY_PATH" && value == gpu));
        let mut overridden = launch.environment;
        overridden.insert(4, ("LIBGL_ALWAYS_SOFTWARE".into(), "1".into()));
        let mut override_words = driver_words.clone();
        let count = override_words
            .iter()
            .position(|word| word == STAGE2_ENVIRONMENT_ARG)
            .unwrap()
            + 1;
        override_words[count] = overridden.len().to_string().into();
        let index = count + 1 + 2 * 4;
        override_words.splice(index..index, ["LIBGL_ALWAYS_SOFTWARE".into(), "1".into()]);
        assert!(parse_mode(override_words.into_iter())
            .unwrap_err()
            .to_string()
            .contains("software override"));
        assert!(
            authority::validate_environment_list(&overridden, 1000, Some(gpu), false, false)
                .unwrap_err()
                .to_string()
                .contains("software override")
        );
        for (from, to) in [
            ("/app/bin/firefox", "/app/bin/other"),
            ("dri/renderD128", "dri/card0"),
            ("0000:c3:00.0", "../slot"),
            ("standard", "mail"),
            (membership, NO_CGROUP_MEMBERSHIP),
        ] {
            let mut wrong = driver_words.clone();
            let word = wrong.iter_mut().find(|word| **word == from).unwrap();
            *word = to.into();
            assert!(parse_mode(wrong.into_iter()).is_err());
        }
        let key = SecurityKey {
            index: 17,
            node: fs::File::open("/dev/null").unwrap(),
            sysfs: fs::File::open("/dev/null").unwrap(),
            syspath: "/sys/devices/test".into(),
        };
        let mut accepted = false;
        for limit in 0..128 {
            let result = (|| {
                let admission = crate::allocation::Alloc::new(limit);
                let words = emit_in(
                    &admission,
                    std::slice::from_ref(&key),
                    None,
                    "/app/bin/firefox",
                    false,
                    authority::ApplicationFilter::Standard,
                )?;
                super::parse_mode(&admission, words.iter().map(OsStr::to_os_string))
            })();
            match result {
                Ok(Mode::Stage2 {
                    action: Stage2Action::Launch(launch),
                    ..
                }) => {
                    assert!(limit > 0);
                    assert_eq!(launch.security_keys, [17]);
                    accepted = true;
                    break;
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory),
                result => panic!("unexpected launch {result:?}"),
            }
        }
        assert!(accepted);
        for (entry, filter, render, ok) in [
            (
                "/app/bin/td-web",
                authority::ApplicationFilter::Web,
                None,
                true,
            ),
            (
                "/app/bin/td-web",
                authority::ApplicationFilter::Web,
                Some(&native),
                true,
            ),
            (
                "/app/bin/td-web",
                authority::ApplicationFilter::Standard,
                None,
                false,
            ),
            (
                "/app/bin/firefox",
                authority::ApplicationFilter::Web,
                None,
                false,
            ),
        ] {
            let admission = crate::allocation::Alloc::new(128);
            let words = emit_in(
                &admission,
                std::slice::from_ref(&key),
                render,
                entry,
                false,
                filter,
            )
            .unwrap();
            let result = super::parse_mode(&admission, words.iter().map(OsStr::to_os_string));
            if ok {
                assert!(
                    matches!(result,Ok(Mode::Stage2{action:Stage2Action::Launch(launch),..}) if launch.security_keys==[17] && launch.render.as_ref()==render)
                );
            } else {
                assert!(result.is_err());
            }
        }
        // A constant in the emitter would leave mail on the wider program, and
        // only this could tell.
        for filter in [
            authority::ApplicationFilter::Mail,
            authority::ApplicationFilter::News,
            authority::ApplicationFilter::Web,
        ] {
            assert!(matches!(
                parse_mode(emit(false, filter).into_iter()).unwrap(),
                Mode::Stage2 {
                    action: Stage2Action::Launch(launch),
                    ..
                } if launch.application_filter == filter && !launch.firefox_seccomp_probe
            ));
        }
        let emitted = emit(true, authority::ApplicationFilter::Standard);
        let with_keys = |limit: usize, entry: &str, indices: &[&str]| {
            let mut wire = emitted.clone();
            let app = wire.iter().position(|arg| arg == "/app/bin/app").unwrap();
            wire[app] = entry.into();
            let delimiter = wire
                .iter()
                .position(|arg| arg == STAGE2_ARGUMENTS_ARG)
                .unwrap();
            wire.splice(
                delimiter..delimiter,
                indices
                    .iter()
                    .flat_map(|index| [OsString::from("--security-key"), (*index).into()]),
            );
            {
                super::parse_mode(&crate::allocation::Alloc::new(limit), wire.into_iter())
            }
        };
        assert!(
            matches!(with_keys(usize::MAX, "/app/bin/firefox", &["0", "17", "255"]), Ok(Mode::Stage2 {
            action: Stage2Action::Launch(launch), ..
        }) if launch.security_keys == [0, 17, 255])
        );
        for limit in 0..4 {
            assert_eq!(
                with_keys(limit, "/app/bin/firefox", &["0", "17", "255"])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::OutOfMemory
            );
        }
        assert!(with_keys(4, "/app/bin/firefox", &["0", "17", "255"]).is_ok());
        assert!(with_keys(usize::MAX, "/app/bin/app", &["0"]).is_err());
        for invalid in [
            &["01"][..],
            &["+1"],
            &["-1"],
            &["256"],
            &["../1"],
            &["3", "3"],
            &["5", "3"],
        ] {
            assert!(with_keys(usize::MAX, "/app/bin/firefox", invalid).is_err());
        }
        // The sentinel is the value EVERY launch emits until a writer for
        // `/etc/timezone` exists, so it needs a POSITIVE assertion: every
        // other `NO_TIMEZONE` in these tests sits in a case that is refused
        // for some other reason, and would stay green if `absent` became a
        // parse error.
        let mut unzoned = emitted.clone();
        let zone_index = unzoned
            .iter()
            .position(|argument| argument == STAGE2_TIMEZONE_ARG)
            .unwrap();
        unzoned[zone_index + 1] = OsString::from(NO_TIMEZONE);
        assert!(matches!(
            parse_mode(unzoned.into_iter()).unwrap(),
            Mode::Stage2 {
                action: Stage2Action::Launch(launch),
                ..
            } if launch.timezone.is_none()
        ));
        // And a zone name that is not one is refused rather than carried.
        let mut misspelled = emitted.clone();
        misspelled[zone_index + 1] = OsString::from("europe/berlin");
        assert!(parse_mode(misspelled.into_iter()).is_err());
        let loader_index = emitted
            .iter()
            .position(|argument| argument == STAGE2_LOADER_LIBRARY_PATH_ARG)
            .unwrap();
        let mut mismatched = emitted.clone();
        mismatched[loader_index + 1] = OsString::from("absent");
        mismatched.remove(loader_index + 2);
        assert!(parse_mode(mismatched.into_iter()).is_err());
        // The fetch grant travels right before the aliases word, as one of
        // exactly two words; `present` is a launch with the grant, and
        // nothing but the two words is accepted.
        let fetch_index = emitted
            .iter()
            .position(|argument| argument == STAGE2_FETCH_SOCKET_ARG)
            .unwrap();
        assert_eq!(emitted[fetch_index + 1], "absent");
        let mut fetched = emitted.clone();
        fetched[fetch_index + 1] = OsString::from("present");
        assert!(matches!(
            parse_mode(fetched.into_iter()).unwrap(),
            Mode::Stage2 {
                action: Stage2Action::Launch(launch),
                ..
            } if launch.fetch_socket
        ));
        let mut bogus = emitted.clone();
        bogus[fetch_index + 1] = OsString::from("maybe");
        assert!(parse_mode(bogus.into_iter()).is_err());
        let mut unstated = emitted.clone();
        unstated.remove(fetch_index);
        unstated.remove(fetch_index);
        assert!(parse_mode(unstated.into_iter()).is_err());
        let fetched_emission = stage2_launch_arguments(
            &MOUNT_ADMISSION,
            &token,
            LaunchIdentityMap {
                inside: identity,
                outside: outside_identity,
            },
            Stage2Invocation {
                entry: "/app/bin/app",
                environment: &environment,
                arguments: &arguments,
            },
            Stage2MountBinding {
                render: None,
                security_keys: &[],
                filesystems: &filesystems,
                resolv_conf: false,
                machine_id,
                timezone: Some("Europe/Berlin"),
                firefox_autotest_policy: true,
                firefox_seccomp_probe: true,
                application_filter: authority::ApplicationFilter::Standard,
                fetch_socket: true,
                loader_library_path: Some("/app/lib:/app/lib/firefox"),
                runtime_aliases: true,
                terminal: false,
                working_directory: Some(Path::new("/home/td/src/td")),
            },
            Stage2ResourceBinding {
                limits: resources,
                membership,
            },
        )
        .unwrap()
        .iter()
        .map(OsStr::to_os_string)
        .collect::<Vec<_>>();
        assert_eq!(fetched_emission[fetch_index], STAGE2_FETCH_SOCKET_ARG);
        assert_eq!(fetched_emission[fetch_index + 1], "present");
        assert!(matches!(
            parse_mode(fetched_emission.into_iter()).unwrap(),
            Mode::Stage2 {
                action: Stage2Action::Launch(launch),
                ..
            } if launch.fetch_socket
        ));
        // The aliases word travels right before the loader path, as one of
        // exactly two words; a library path without the aliases that reach
        // it is refused, as is any other word or an omitted pair. It follows
        // the fetch grant.
        let aliases_index = emitted
            .iter()
            .position(|argument| argument == STAGE2_RUNTIME_ALIASES_ARG)
            .unwrap();
        assert_eq!(fetch_index + 2, aliases_index);
        assert_eq!(loader_index, aliases_index + 2);
        assert_eq!(emitted[aliases_index + 1], "present");
        let mut without_aliases = emitted.clone();
        without_aliases[aliases_index + 1] = OsString::from("absent");
        assert!(parse_mode(without_aliases.into_iter()).is_err());
        let mut bogus_aliases = emitted.clone();
        bogus_aliases[aliases_index + 1] = OsString::from("maybe");
        assert!(parse_mode(bogus_aliases.into_iter()).is_err());
        let mut unstated_aliases = emitted.clone();
        unstated_aliases.drain(aliases_index..aliases_index + 2);
        assert!(parse_mode(unstated_aliases.into_iter()).is_err());
        // The terminal grant travels right after the loader path, as one
        // of exactly two words; a launch without it says so rather than
        // omitting the flag, and stage 2 refuses anything else.
        let terminal_index = emitted
            .iter()
            .position(|argument| argument == STAGE2_TERMINAL_ARG)
            .unwrap();
        assert_eq!(terminal_index, loader_index + 3);
        assert_eq!(emitted[terminal_index + 1], "absent");
        let mut granted = emitted.clone();
        granted[terminal_index + 1] = OsString::from("present");
        // The grant's two derived entries travel in the environment, and
        // the wire-format validator requires them exactly when the flag
        // says `present`: the flag alone is refused.
        assert!(parse_mode(granted.clone().into_iter()).is_err());
        let environment_index = granted
            .iter()
            .position(|argument| argument == STAGE2_ENVIRONMENT_ARG)
            .unwrap();
        let count: usize = granted[environment_index + 1]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        granted[environment_index + 1] = OsString::from((count + 2).to_string());
        let wayland_index = granted
            .iter()
            .position(|argument| argument == "WAYLAND_DISPLAY")
            .unwrap();
        for (offset, word) in ["TERM", "td-term", "TERMINFO", "/etc/terminfo"]
            .iter()
            .enumerate()
        {
            granted.insert(wayland_index + offset, OsString::from(*word));
        }
        assert!(matches!(
            parse_mode(granted.into_iter()).unwrap(),
            Mode::Stage2 {
                action: Stage2Action::Launch(launch),
                ..
            } if launch.terminal
        ));
        let mut bogus = emitted.clone();
        bogus[terminal_index + 1] = OsString::from("maybe");
        assert!(parse_mode(bogus.into_iter()).is_err());
        let mut unstated = emitted.clone();
        unstated.remove(terminal_index);
        unstated.remove(terminal_index);
        assert!(parse_mode(unstated.into_iter()).is_err());
        // The caller's directory travels right after the terminal grant, as
        // two words and its path. `emitted` carries one, which only a grant
        // could have named, and it survives the round trip.
        let directory_index = emitted
            .iter()
            .position(|argument| argument == STAGE2_WORKING_DIRECTORY_ARG)
            .unwrap();
        assert_eq!(directory_index, terminal_index + 2);
        assert_eq!(emitted[directory_index + 1], "present");
        assert_eq!(emitted[directory_index + 2], "/home/td/src/td");
        // A caller who stood outside every grant says so in one word, and
        // parses to no directory rather than to a guess.
        let mut homeless = emitted.clone();
        homeless[directory_index + 1] = OsString::from("absent");
        homeless.remove(directory_index + 2);
        assert!(matches!(
            parse_mode(homeless.into_iter()).unwrap(),
            Mode::Stage2 {
                action: Stage2Action::Launch(launch),
                ..
            } if launch.working_directory.is_none()
        ));
        let mut bogus_directory = emitted.clone();
        bogus_directory[directory_index + 1] = OsString::from("maybe");
        assert!(parse_mode(bogus_directory.into_iter()).is_err());
        // A relative path, an upward traversal, and root itself are refused
        // rather than started in: stage 1 can only have derived the word
        // from a grant target, and none of these is one.
        for refused in ["home/td/src", "/home/td/../etc", "/", ""] {
            let mut wrong = emitted.clone();
            wrong[directory_index + 2] = OsString::from(refused);
            assert!(parse_mode(wrong.into_iter()).is_err());
        }
        let mut unstated_directory = emitted.clone();
        unstated_directory.drain(directory_index..directory_index + 3);
        assert!(parse_mode(unstated_directory.into_iter()).is_err());
        let granted_emission = stage2_launch_arguments(
            &MOUNT_ADMISSION,
            &token,
            LaunchIdentityMap {
                inside: identity,
                outside: outside_identity,
            },
            Stage2Invocation {
                entry: "/app/bin/app",
                environment: &environment,
                arguments: &arguments,
            },
            Stage2MountBinding {
                render: None,
                security_keys: &[],
                filesystems: &filesystems,
                resolv_conf: false,
                machine_id,
                timezone: Some("Europe/Berlin"),
                firefox_autotest_policy: true,
                firefox_seccomp_probe: false,
                application_filter: authority::ApplicationFilter::Standard,
                fetch_socket: false,
                loader_library_path: Some("/app/lib:/app/lib/firefox"),
                runtime_aliases: true,
                terminal: true,
                working_directory: Some(Path::new("/home/td/src/td")),
            },
            Stage2ResourceBinding {
                limits: resources,
                membership,
            },
        )
        .unwrap()
        .iter()
        .map(OsStr::to_os_string)
        .collect::<Vec<_>>();
        assert_eq!(granted_emission[terminal_index], STAGE2_TERMINAL_ARG);
        assert_eq!(granted_emission[terminal_index + 1], "present");
        assert_eq!(
            parse_mode(emitted.into_iter()).unwrap(),
            Mode::Stage2 {
                token,
                identity,
                outside_identity,
                action: Stage2Action::Launch(Box::new(Stage2Launch {
                    render: None,
                    security_keys: Vec::new(),
                    entry: "/app/bin/app".into(),
                    resolv_conf: false,
                    machine_id: machine_id.into(),
                    timezone: Some("Europe/Berlin".into()),
                    firefox_autotest_policy: true,
                    firefox_seccomp_probe: true,
                    application_filter: authority::ApplicationFilter::Standard,
                    fetch_socket: false,
                    runtime_aliases: true,
                    terminal: false,
                    working_directory: Some(PathBuf::from("/home/td/src/td")),
                    environment,
                    filesystems: vec![Stage2Filesystem {
                        target: PathBuf::from("/home/td/Downloads"),
                        read_only: false,
                        source_kind: FilesystemSourceKind::Directory,
                    }],
                    resources,
                    cgroup_membership: membership.into(),
                    arguments,
                })),
            }
        );
    }

    /// Each applications/testing.md stage-1 teardown check role takes exactly the argv it needs and
    /// no more, and every sibling probe arg in this parser has a test saying so. These had none: a
    /// reviewer deleted the extra-argument guard from the driver's arm and the whole suite stayed
    /// green.
    ///
    /// It matters most for the two INTERNAL roles. They are argv the
    /// launcher could be handed, and a role that silently ignored trailing
    /// arguments would accept an invocation nothing in this crate produces.
    #[test]
    fn the_argument_free_kill_reaps_roles_take_no_arguments() {
        for (arg, mode) in [
            (KILL_REAPS_PROBE_ARG, Mode::KillReapsProbe),
            (KILL_HOLD_CHILD_ARG, Mode::KillHoldChild),
        ] {
            assert_eq!(parse_mode(args(&[arg])).unwrap(), mode);
            assert!(
                parse_mode(args(&[arg, "extra"])).is_err(),
                "{arg} must refuse a trailing argument"
            );
        }
    }

    /// Stage 1 takes the driver's positive pid and its dedicated cgroup.
    ///
    /// It is not decoration: stage 1 reads its parent back after arming
    /// `PR_SET_PDEATHSIG` and refuses to build an instance if the driver has
    /// already gone, because that signal is not retroactive. A role that
    /// accepted a missing or junk pid would skip that check.
    #[test]
    fn the_kill_reaps_stage_1_role_takes_the_driver_and_exact_instance() {
        let instance = "td-jail-cleanup-0123456789abcdef";
        assert_eq!(
            parse_mode(args(&[KILL_REAPS_STAGE1_ARG, "4242", instance])).unwrap(),
            Mode::KillReapsStage1 {
                expected_parent: 4242,
                instance: instance.into(),
            }
        );
        for refused in [
            vec![KILL_REAPS_STAGE1_ARG],
            vec![KILL_REAPS_STAGE1_ARG, "0"],
            vec![KILL_REAPS_STAGE1_ARG, "-1"],
            vec![KILL_REAPS_STAGE1_ARG, "x"],
            vec![KILL_REAPS_STAGE1_ARG, ""],
            vec![KILL_REAPS_STAGE1_ARG, "4242"],
            vec![KILL_REAPS_STAGE1_ARG, "4242", "firefox-0123456789abcdef"],
            vec![KILL_REAPS_STAGE1_ARG, "4242", "td-jail-cleanup-short"],
            vec![KILL_REAPS_STAGE1_ARG, "4242", instance, "extra"],
        ] {
            assert!(
                parse_mode(args(&refused)).is_err(),
                "{refused:?} must not parse as the kill-reaps stage-1 role"
            );
        }
    }

    #[test]
    fn the_kill_hold_stage_2_action_takes_its_exact_cgroup() {
        let token = encode_token(&[7_u8; TOKEN_LEN]);
        let base = [STAGE2_ARG, token.as_str(), "1000", "1000", "1000", "1000"];
        let membership = "/td-user-1000/td-jail-cleanup-0123456789abcdef";
        let with = |tail: &[&str]| {
            let mut all: Vec<&str> = base.to_vec();
            all.extend_from_slice(tail);
            parse_mode(args(&all))
        };
        assert!(matches!(
            with(&[STAGE2_KILL_HOLD_ARG, membership]).unwrap(),
            Mode::Stage2 {
                action: Stage2Action::KillHold { cgroup_membership },
                ..
            } if cgroup_membership == membership
        ));
        assert!(with(&[STAGE2_KILL_HOLD_ARG]).is_err());
        assert!(with(&[STAGE2_KILL_HOLD_ARG, "none"]).is_err());
        assert!(with(&[STAGE2_KILL_HOLD_ARG, membership, "extra"]).is_err());
    }

    #[test]
    fn physical_firefox_launch_probes_then_execs_the_exact_entry_and_arguments() {
        let arguments = [OsString::from("--marionette"), OsString::from("profile")];
        let probed = application_command("/app/lib/firefox/firefox", &arguments, true);
        assert_eq!(
            probed.get_program(),
            OsStr::new(seccomp::FIREFOX_PROBE_PATH)
        );
        assert_eq!(
            probed.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("--probe-inherited-exec"),
                OsStr::new("/app/lib/firefox/firefox"),
                OsStr::new("--marionette"),
                OsStr::new("profile"),
            ]
        );

        let ordinary = application_command("/app/bin/app", &arguments, false);
        assert_eq!(ordinary.get_program(), OsStr::new("/app/bin/app"));
        assert_eq!(ordinary.get_args().collect::<Vec<_>>(), arguments);
    }

    #[test]
    fn terminal_readback_decodes_procfs_like_the_pty_slave_rdev() {
        // /dev/pts/3 as procfs's old encoding writes it: major 136 in bits
        // 8-15, minor 3 in bits 0-7; a minor above 255 carries its high
        // bits at 20-31. Both decode through `device_numbers` exactly as
        // `st_rdev` does for these majors.
        assert_eq!(device_numbers(0x8803), (136, 3));
        assert_eq!(
            device_numbers((136 << 8) | 0x11 | (0x3 << 20)),
            (136, 0x311)
        );
        assert!(require_terminal_numbers("x", (136, 3), 0x8803).is_ok());
        assert!(
            require_terminal_numbers("x", (143, 0x311), (143 << 8) | 0x11 | (0x3 << 20)).is_ok()
        );
        // No terminal, a different terminal, a console, a serial line, and
        // a negative field are each refused.
        assert!(require_terminal_numbers("x", (136, 3), 0).is_err());
        assert!(require_terminal_numbers("x", (136, 4), 0x8803).is_err());
        assert!(require_terminal_numbers("x", (4, 1), 0x0401).is_err());
        assert!(require_terminal_numbers("x", (4, 64), 0x0440).is_err());
        assert!(require_terminal_numbers("x", (136, 3), -1).is_err());
        // The sixth node exists only under the grant, and it is /dev/tty.
        let devices = |terminal| Devices {
            terminal,
            render: None,
        };
        assert_eq!(device_nodes(devices(false)).count(), DEVICE_NODES.len());
        assert_eq!(device_nodes(devices(true)).count(), DEVICE_NODES.len() + 1);
        assert_eq!(device_nodes(devices(true)).last(), Some(("tty", 5, 0)));
        assert!(device_nodes(devices(false)).all(|node| node != TERMINAL_NODE));
        // This test process has no controlling terminal of its own to read
        // back, so the acquisition itself is proved by the image oracle;
        // what is pinned here is that stage 2's readback refuses the null
        // device it would otherwise be handed.
        assert!(require_terminal_numbers("x", (1, 3), 0).is_err());
    }

    #[test]
    fn the_gl_probe_records_the_exact_node_and_both_deploys() {
        let matches = crate::workload_accounts::application_groups_match;
        assert!(matches("Groups:\t65536 \n", 65536, false, false));
        assert!(matches("Groups: 978 65536", 65536, false, true));
        assert!(!matches("Groups: 65536", 65536, false, true));
        assert!(matches("Groups:\t978 983 65540 \n", 65540, true, true));
        for groups in ["", "0 65536", "983 65536", "65536 983", "65537", "65536 x"] {
            assert!(!matches(
                &format!("Groups: {groups}\n"),
                65536,
                false,
                false
            ));
        }
        assert!(require_render_owner(0, 983).is_ok());
        for (uid, gid) in [(0, 0), (0, 982), (1000, 983)] {
            assert!(require_render_owner(uid, gid).is_err());
        }
        let first = fs::symlink_metadata("/dev/null").unwrap();
        let other = fs::symlink_metadata("/dev/zero").unwrap();
        let platform = Path::new(
            "/runtime/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/files",
        );
        let driver =
            Path::new("/gl/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/files");
        let mut storage = [0; 176];
        let value = render_snapshot(&mut storage, &first, platform, driver).unwrap();
        let probe = Some(OsStr::new(value));
        assert!(require_render_match(probe, Some(value)).is_ok());
        assert!(require_render_match(None, None).is_ok());
        assert!(require_render_match(probe, None).is_err());
        assert!(require_render_match(None, Some(value)).is_err());
        assert_eq!(
            value,
            format!(
                "{:016x}{:016x}{:016x}{}{}",
                first.dev(),
                first.ino(),
                first.rdev(),
                "a".repeat(64),
                "b".repeat(64)
            )
        );
        assert_eq!(value.len(), 176);
        assert!(value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        for (node, base, gl) in [
            (&other, platform, driver),
            (&first, driver, driver),
            (&first, platform, platform),
        ] {
            let mut bytes = [0; 176];
            let changed = render_snapshot(&mut bytes, node, base, gl).unwrap();
            assert!(require_render_match(probe, Some(changed)).is_err());
        }
        assert!(render_snapshot(&mut [0; 175], &first, platform, driver).is_err());
        for bad in [
            Path::new("/gl/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/other"),
            Path::new("/gl/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/files"),
            Path::new("/gl/x/files"),
            Path::new("/gl/other"),
            Path::new("/"),
        ] {
            assert!(render_snapshot(&mut [0; 176], &first, platform, bad).is_err());
            assert!(render_snapshot(&mut [0; 176], &first, bad, driver).is_err());
        }
    }

    #[test]
    fn the_firefox_gl_probe_takes_no_paths_or_arguments() {
        assert_eq!(
            parse_mode(args(&["--probe-firefox-gl"])).unwrap(),
            Mode::FirefoxGlProbe
        );
        for extra in ["firefox", "/dev/dri/renderD128", "--", ""] {
            assert!(parse_mode(args(&["--probe-firefox-gl", extra])).is_err());
        }
    }

    #[test]
    fn resource_probe_mode_is_named_and_bounded() {
        assert_eq!(
            parse_mode(args(&[RESOURCE_PROBE_ARG, "td-jail-fixture"])).unwrap(),
            Mode::ResourceProbe {
                application: "td-jail-fixture".into(),
            }
        );
        assert!(parse_mode(args(&[RESOURCE_PROBE_ARG])).is_err());
        assert!(parse_mode(args(&[RESOURCE_PROBE_ARG, "bad/name"])).is_err());
        assert!(parse_mode(args(&[RESOURCE_PROBE_ARG, "app", "extra"])).is_err());

        assert_eq!(
            parse_mode(args(&[APPLICATION_FILTER_PROBE_ARG, "mail", "mail"])).unwrap(),
            Mode::ApplicationFilterProbe {
                application: "mail".into(),
                filter: authority::ApplicationFilter::Mail,
            }
        );
        assert_eq!(
            parse_mode(args(&[APPLICATION_FILTER_PROBE_ARG, "web", "web"])).unwrap(),
            Mode::ApplicationFilterProbe {
                application: "web".into(),
                filter: authority::ApplicationFilter::Web,
            }
        );
        assert!(parse_mode(args(&[APPLICATION_FILTER_PROBE_ARG, "mail"])).is_err());
        assert!(parse_mode(args(&[APPLICATION_FILTER_PROBE_ARG, "mail", "extra"])).is_err());
        assert!(parse_mode(args(&[APPLICATION_FILTER_PROBE_ARG, "mail", "mail", "x"])).is_err());

        assert_eq!(
            parse_mode(args(&[PROCESS_TOKEN_PROBE_ARG, "firefox", "-contentproc"])).unwrap(),
            Mode::ProcessTokenProbe {
                application: "firefox".into(),
                token: "-contentproc".into(),
            }
        );
        assert!(parse_mode(args(&[PROCESS_TOKEN_PROBE_ARG, "firefox"])).is_err());
        assert!(parse_mode(args(&[PROCESS_TOKEN_PROBE_ARG, "firefox", "bad token"])).is_err());
        assert!(parse_mode(args(&[
            PROCESS_TOKEN_PROBE_ARG,
            "firefox",
            "-contentproc",
            "extra"
        ]))
        .is_err());

        assert_eq!(
            parse_mode(args(&[FIREFOX_SUPPORT_PROBE_ARG])).unwrap(),
            Mode::FirefoxSupportProbe
        );
        assert!(parse_mode(args(&[FIREFOX_SUPPORT_PROBE_ARG, "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[FIREFOX_NETWORK_PROBE_ARG])).unwrap(),
            Mode::FirefoxNetworkProbe
        );
        assert!(parse_mode(args(&[FIREFOX_NETWORK_PROBE_ARG, "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[FIREFOX_SOAK_PROBE_ARG])).unwrap(),
            Mode::FirefoxSoakProbe
        );
        assert!(parse_mode(args(&[FIREFOX_SOAK_PROBE_ARG, "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[FIREFOX_SECCOMP_AUDIT_PROBE_ARG, "8123"])).unwrap(),
            Mode::FirefoxSeccompAuditProbe { firefox_pid: 8123 }
        );
        assert!(parse_mode(args(&[FIREFOX_SECCOMP_AUDIT_PROBE_ARG])).is_err());
        assert!(parse_mode(args(&[FIREFOX_SECCOMP_AUDIT_PROBE_ARG, "0"])).is_err());
        assert!(parse_mode(args(&[FIREFOX_SECCOMP_AUDIT_PROBE_ARG, "8123", "extra"])).is_err());
        for (name, stage) in [
            ("arm", firefox::InputStage::Arm),
            ("focus", firefox::InputStage::Focus),
            ("menu", firefox::InputStage::Menu),
            ("final", firefox::InputStage::Final),
            (
                "clipboard-refocus-arm",
                firefox::InputStage::ClipboardRefocusArm,
            ),
            ("clipboard-refocus", firefox::InputStage::ClipboardRefocus),
            ("clipboard", firefox::InputStage::Clipboard),
            ("download", firefox::InputStage::Download),
            ("file-chooser", firefox::InputStage::FileChooser),
            ("file-chooser-focus", firefox::InputStage::FileChooserFocus),
            (
                "file-chooser-result",
                firefox::InputStage::FileChooserResult,
            ),
        ] {
            assert_eq!(
                parse_mode(args(&[FIREFOX_INPUT_PROBE_ARG, name])).unwrap(),
                Mode::FirefoxInputProbe { stage }
            );
        }
        assert!(parse_mode(args(&[FIREFOX_INPUT_PROBE_ARG])).is_err());
        assert!(parse_mode(args(&[FIREFOX_INPUT_PROBE_ARG, "wait"])).is_err());
        assert!(parse_mode(args(&[FIREFOX_INPUT_PROBE_ARG, "arm", "extra"])).is_err());
        assert_eq!(
            parse_mode(args(&[FIREFOX_DOWNLOAD_PROBE_ARG])).unwrap(),
            Mode::FirefoxDownloadProbe
        );
        assert!(parse_mode(args(&[FIREFOX_DOWNLOAD_PROBE_ARG, "extra"])).is_err());
    }

    #[test]
    fn writable_probe_never_replaces_an_existing_path() {
        let directory = temporary_directory().unwrap();
        let directory_text = directory.to_str().unwrap();
        let token = [9_u8; TOKEN_LEN];
        let probe = writable_probe_path(directory_text, &token);
        require_writable_directory(directory_text, &token).unwrap();
        assert!(fs::read_dir(&directory).unwrap().next().is_none());

        fs::write(&probe, b"application-owned").unwrap();
        let error = require_writable_directory(directory_text, &token).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&probe).unwrap(), b"application-owned");
        fs::remove_file(&probe).unwrap();

        let target = directory.join("application-target");
        fs::write(&target, b"symlink-target").unwrap();
        symlink(&target, &probe).unwrap();
        let error = require_writable_directory(directory_text, &token).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(fs::symlink_metadata(&probe)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"symlink-target");

        fs::remove_file(&probe).unwrap();
        fs::remove_file(&target).unwrap();
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn dropping_a_spawned_launch_command_releases_its_diagnostic_writer() {
        let (mut reader, writer) = io::pipe().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("--list")
            .stdout(Stdio::null())
            .stderr(Stdio::from(writer));
        let mut child = command.spawn().unwrap();
        drop(command);
        assert!(child.wait().unwrap().success());
        let mut response = Vec::new();
        reader.read_to_end(&mut response).unwrap();
        assert!(response.is_empty());
    }

    #[test]
    fn launch_diagnostics_are_bounded_utf8() {
        let mut valid = &b"stage failed\n"[..];
        assert_eq!(
            read_launch_diagnostic(&mut valid).unwrap(),
            "stage failed\n"
        );

        let mut invalid = &[0xff_u8][..];
        assert!(read_launch_diagnostic(&mut invalid).is_err());

        let oversized = vec![b'x'; STAGE2_OUTPUT_LIMIT + 1];
        let mut oversized = oversized.as_slice();
        assert!(read_launch_diagnostic(&mut oversized).is_err());
    }

    #[test]
    fn writable_probe_preserves_interrupted_launch_residue() {
        let directory = temporary_directory().unwrap();
        let directory_text = directory.to_str().unwrap();
        let stale = writable_probe_path(directory_text, &[8_u8; TOKEN_LEN]);
        fs::write(&stale, b"ok").unwrap();

        require_writable_directory(directory_text, &[9_u8; TOKEN_LEN]).unwrap();
        assert_eq!(fs::read(&stale).unwrap(), b"ok");
        fs::remove_file(&stale).unwrap();
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn writable_probe_ignores_application_owned_reserved_lookalikes() {
        let directory = temporary_directory().unwrap();
        let directory_text = directory.to_str().unwrap();
        let regular = writable_probe_path(directory_text, &[7_u8; TOKEN_LEN]);
        let reserved_directory = writable_probe_path(directory_text, &[8_u8; TOKEN_LEN]);
        fs::write(&regular, b"application-owned").unwrap();
        fs::create_dir(&reserved_directory).unwrap();

        require_writable_directory(directory_text, &[9_u8; TOKEN_LEN]).unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"application-owned");
        assert!(fs::symlink_metadata(&reserved_directory)
            .unwrap()
            .file_type()
            .is_dir());

        fs::remove_file(&regular).unwrap();
        fs::remove_dir(&reserved_directory).unwrap();
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn status_parser_uses_the_effective_column() {
        let status = "Name:\ttd-jail\nUid:\t1000\t1001\t1002\t1003\nGid:\t10\t11\t12\t13\nCapEff:\t0000000000200000\nNoNewPrivs:\t1\nSeccomp:\t2\n";
        assert_eq!(effective_id(status, "Uid:").unwrap(), 1001);
        assert_eq!(effective_id(status, "Gid:").unwrap(), 11);
        assert_eq!(capability_row(status, "CapEff:").unwrap(), 1 << 21);
        assert_eq!(decimal_status_row(status, "NoNewPrivs:").unwrap(), 1);
        assert_eq!(decimal_status_row(status, "Seccomp:").unwrap(), 2);
        assert!(effective_id(status, "Groups:").is_err());
        assert!(capability_row("Name:\ttd-jail\n", "CapEff:").is_err());
        assert!(decimal_status_row(status, "Missing:").is_err());
    }

    #[test]
    fn identity_map_accepts_a_distinct_host_identity_only_when_expected() {
        let map = "1000 1234 1\n";
        validate_single_map("uid_map", map, 1000, Some(1234)).unwrap();
        validate_single_map("uid_map", map, 1000, None).unwrap();
        assert!(validate_single_map("uid_map", map, 1000, Some(1000)).is_err());
        assert!(validate_single_map("uid_map", map, 1234, Some(1000)).is_err());
        assert!(validate_single_map("uid_map", "1000 1234 2\n", 1000, None).is_err());
        assert!(validate_single_map("uid_map", "1000 1234 1\n2000 2234 1\n", 1000, None,).is_err());
    }

    #[test]
    fn proof_comparison_checks_every_byte() {
        let token = [7_u8; TOKEN_LEN];
        assert!(tokens_equal(&token, &token));
        let mut changed = token;
        changed[TOKEN_LEN - 1] = 8;
        assert!(!tokens_equal(&token, &changed));
    }

    #[test]
    fn liveness_watcher_retries_an_interrupted_read() {
        struct InterruptedThenEof {
            reads: usize,
        }

        impl Read for InterruptedThenEof {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.reads == 1 {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                Ok(0)
            }
        }

        let mut reader = InterruptedThenEof { reads: 0 };
        wait_for_stage1_end(&mut reader);
        assert_eq!(reader.reads, 2);
    }

    #[test]
    fn stage1_liveness_watcher_helper() {
        if std::env::var_os("TD_JAIL_TEST_STAGE1_LIVENESS").is_none() {
            return;
        }
        start_stage1_liveness_watcher().unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn stage1_pipe_eof_terminates_the_supervisor() {
        let executable = std::env::current_exe().unwrap();
        let mut child = Command::new(executable)
            .args([
                "--exact",
                "transition::tests::stage1_liveness_watcher_helper",
                "--nocapture",
            ])
            .env("TD_JAIL_TEST_STAGE1_LIVENESS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let writer = child.stdin.take().unwrap();
        assert!(child.try_wait().unwrap().is_none());
        drop(writer);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(status.code(), Some(125));
                break;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let _ = child.wait();
                panic!("stage-1 EOF did not terminate the supervisor");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// applications/testing.md stage-1 teardown check's driver, in the parts a host can run.
    ///
    /// What it cannot run is the instance: stage 1 unshares `CLONE_NEWUSER`,
    /// which the kernel refuses to a multi-threaded caller, and libtest runs
    /// every test off the main thread — the same constraint applications/jail.md states as the
    /// reason stage 1 unshares in its own `main` before spawning anything.
    /// A helper that unshared here gets `EINVAL` however the harness is
    /// configured. `--probe-transition` has the same target-only shape.
    ///
    /// So the split is deliberate: the target run proves the teardown, and
    /// these prove the reasoning around it — which is where a wrong
    /// assumption would otherwise first appear as a td-vmm boot failure with
    /// no name on it.
    #[test]
    fn kill_hold_descendant_helper() {
        if std::env::var_os("TD_JAIL_TEST_KILL_HOLD_DESCENDANT").is_none() {
            return;
        }
        // Bounded rather than parked forever. One caller kills this
        // directly, but the other kills its PARENT, which orphans it — and
        // an orphan that never returns is a process leaked into the rest of
        // the suite. The bound is far longer than either caller needs and
        // far shorter than a gate run.
        std::thread::sleep(Duration::from_secs(30));
    }

    /// Stands in for stage 2: a process whose ONLY child is the descendant.
    ///
    /// The walk has to be asked about a process with a known child set, and
    /// the TEST process is not one — every other test spawning a subprocess
    /// is another child of it. Asking about this helper instead makes the
    /// answer independent of what the rest of the suite is doing, which is
    /// exactly what the first version of this test got wrong: it passed
    /// filtered and failed under the full gate.
    ///
    /// Reports on stderr because the harness owns stdout, and reports the
    /// pid `Command::spawn` handed it, which outside a pid namespace is
    /// also the pid the descendant answers to — so it is what stage 2
    /// would have reported.
    // Never waits for its child, deliberately: this stands in for a stage 2
    // whose descendant must still be there for the walk to find. The child
    // bounds itself, and the caller kills this whole helper.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn kill_hold_stage2_helper() {
        // The value is how many descendants to spawn: one for the ordinary
        // case, more so the ambiguity branch has something to be ambiguous
        // about. It always reports the FIRST, which is the one a correct
        // walk would have to agree on.
        let Some(count) = std::env::var_os("TD_JAIL_TEST_KILL_HOLD_STAGE2") else {
            return;
        };
        let count: usize = count.to_str().unwrap().parse().unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut first = None;
        for _ in 0..count {
            let child = Command::new(&executable)
                .args([
                    "--exact",
                    "transition::tests::kill_hold_descendant_helper",
                    "--nocapture",
                ])
                .env("TD_JAIL_TEST_KILL_HOLD_DESCENDANT", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            first.get_or_insert(child.id());
        }
        writeln!(
            io::stderr(),
            "{STAGE2_HOLD_MARKER} descendant={}",
            first.unwrap()
        )
        .unwrap();
        io::stderr().flush().unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn the_jailed_descendant_is_identified_by_parent_and_namespace_pid() {
        let executable = std::env::current_exe().unwrap();
        let mut stage2 = Command::new(executable)
            .args([
                "--exact",
                "transition::tests::kill_hold_stage2_helper",
                "--nocapture",
            ])
            .env("TD_JAIL_TEST_KILL_HOLD_STAGE2", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stage2_pid = stage2.id();
        let mut reports = stage2.stderr.take().unwrap();
        let hold = read_report_line(&mut reports, "the stage-2 stand-in").unwrap();
        let descendant_pid = parse_stage2_hold(&hold).unwrap();

        let found = find_jailed_descendant(stage2_pid, descendant_pid);
        // The cross-check is the point: a walk that found the right parent
        // but the wrong child must fail rather than name it.
        let mismatch = find_jailed_descendant(stage2_pid, descendant_pid.wrapping_add(1));
        // A stage 2 with no child at all is a failure, never a pass.
        let childless = find_jailed_descendant(descendant_pid, 1);

        // The helper holds a child of its own, so killing it first would
        // leave that child parented to the test harness. Take the whole
        // pair down before asserting, so a failing assertion cannot leak a
        // parked process into the rest of the suite.
        stage2.kill().unwrap();
        stage2.wait().unwrap();

        assert_eq!(found.unwrap(), descendant_pid);
        let mismatch = mismatch.unwrap_err();
        assert!(
            mismatch.to_string().contains("but stage 2"),
            "a namespace-pid mismatch must be reported as one: {mismatch}"
        );
        let childless = childless.unwrap_err();
        assert!(
            childless.to_string().contains("has no child"),
            "a childless stage 2 must be reported as one: {childless}"
        );
    }

    #[test]
    fn a_stage_2_with_more_than_one_child_is_ambiguous_rather_than_guessed_at() {
        let executable = std::env::current_exe().unwrap();
        let mut stage2 = Command::new(executable)
            .args([
                "--exact",
                "transition::tests::kill_hold_stage2_helper",
                "--nocapture",
            ])
            // Two, so the walk finds a child the report does not name. It
            // must say so rather than take the one that matches: this
            // probe's stage 2 spawns exactly one, so a second means the
            // instance is not the shape the proof assumes.
            .env("TD_JAIL_TEST_KILL_HOLD_STAGE2", "2")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stage2_pid = stage2.id();
        let mut reports = stage2.stderr.take().unwrap();
        let hold = read_report_line(&mut reports, "the stage-2 stand-in").unwrap();
        let descendant_pid = parse_stage2_hold(&hold).unwrap();
        let ambiguous = find_jailed_descendant(stage2_pid, descendant_pid);

        stage2.kill().unwrap();
        stage2.wait().unwrap();

        let ambiguous = ambiguous.unwrap_err();
        assert!(
            ambiguous.to_string().contains("2 children"),
            "an ambiguous stage 2 must be reported as one, and counted: {ambiguous}"
        );
    }

    #[test]
    fn a_stage_1_that_exited_on_its_own_is_not_a_kill() {
        let executable = std::env::current_exe().unwrap();
        let mut killed = Command::new(&executable)
            .args([
                "--exact",
                "transition::tests::kill_hold_descendant_helper",
                "--nocapture",
            ])
            .env("TD_JAIL_TEST_KILL_HOLD_DESCENDANT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        killed.kill().unwrap();
        require_killed_by_signal(killed.wait().unwrap()).unwrap();

        // The same helper with its env var unset returns immediately and
        // exits 0, which is exactly the "was already leaving" shape: the
        // process is gone, and it is gone for a reason the probe did not
        // cause.
        let quiet = Command::new(&executable)
            .args([
                "--exact",
                "transition::tests::kill_hold_descendant_helper",
                "--nocapture",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        assert!(quiet.status.success(), "the quiet helper must exit cleanly");
        assert!(require_killed_by_signal(quiet.status).is_err());
    }

    #[test]
    fn the_instance_shape_is_required_before_the_kill_can_mean_anything() {
        // Stage 2 is PID 1 of its own namespace; the descendant is inside
        // that namespace, so its innermost pid is not its host pid.
        let stage2 = cgroup::HostProcess {
            parent: 900,
            starttime: 10,
            state: 'S',
            namespace_pid: 1,
        };
        let descendant = cgroup::HostProcess {
            parent: 901,
            starttime: 11,
            state: 'S',
            namespace_pid: 2,
        };
        require_instance_shape(901, 902, stage2, descendant).unwrap();

        // A descendant of something other than stage 2 is not this
        // instance's, so killing stage 1 says nothing about it.
        let stray = cgroup::HostProcess {
            parent: 903,
            ..descendant
        };
        assert!(require_instance_shape(901, 902, stage2, stray).is_err());
        // A stage 2 that is not PID 1 never made a namespace, so nothing
        // below it would be torn down by its exit.
        let unnested = cgroup::HostProcess {
            namespace_pid: 901,
            ..stage2
        };
        assert!(require_instance_shape(901, 902, unnested, descendant).is_err());
        // A descendant whose namespace pid is its host pid is in the host
        // namespace: it would have to be killed by something, and this probe
        // kills only stage 1.
        let outside = cgroup::HostProcess {
            namespace_pid: 902,
            ..descendant
        };
        assert!(require_instance_shape(901, 902, stage2, outside).is_err());
        let init = cgroup::HostProcess {
            namespace_pid: 1,
            ..descendant
        };
        assert!(require_instance_shape(901, 902, stage2, init).is_err());
    }

    /// The false pass this probe would otherwise admit, pinned as
    /// arithmetic rather than as prose.
    ///
    /// Stage 2 and the descendant end THEMSELVES at `KILL_HOLD_CEILING`. If
    /// the driver could still be inside its polling window when that
    /// happens, both would leave `/proc` for a reason that has nothing to
    /// do with stage 1, and the probe would print its marker having proved
    /// nothing -- even with both liveness mechanisms broken.
    ///
    /// The two-phase watchdog is what stops it: no run reaches the kill later
    /// than `KILL_REAPS_CEILING`, and teardown then gets a fresh
    /// `KILL_REAPS_POST_CEILING`. That is only safe while their sum stays
    /// under the holders' ceiling.
    #[test]
    fn the_holders_outlive_every_window_the_driver_can_still_be_watching_in() {
        assert!(
            KILL_REAPS_CEILING + KILL_REAPS_POST_CEILING < KILL_HOLD_CEILING,
            "a held role must not be able to end itself while the driver is still \
             watching for it to go: the driver gives up at {KILL_REAPS_CEILING:?} before \
             teardown and {KILL_REAPS_POST_CEILING:?} after it begins, but the holders end at \
             {KILL_HOLD_CEILING:?}"
        );
        assert!(
            KILL_REAPS_TIMEOUT + KILL_REAPS_CGROUP_TIMEOUT < KILL_REAPS_POST_CEILING,
            "the post-kill watchdog must outlast both sequential teardown waits"
        );
    }

    #[test]
    fn a_witness_pid_below_two_is_refused_without_reading_proc() {
        // 0 is not a pid and 1 is the host's init, which is neither stage 2
        // nor anything this probe spawned. Reading either would be asking
        // /proc about the wrong process, so the floor comes first.
        for pid in [0, 1] {
            let refused = require_live("stage 2", pid).unwrap_err();
            assert!(
                refused.to_string().contains(&format!("reported {pid}")),
                "pid {pid} must be refused by name: {refused}"
            );
        }
        // And two is not refused for being small: the floor is a floor,
        // not a guess at which pids are real. Whether pid 2 exists here is
        // the host's business -- what matters is that the answer came from
        // looking, so the floor's own complaint must not be the one back.
        if let Err(error) = require_live("stage 2", 2) {
            assert!(
                !error.to_string().contains("reported 2"),
                "pid 2 must be looked up, not refused out of hand: {error}"
            );
        }
    }

    #[test]
    fn an_already_dead_witness_is_refused_before_the_kill() {
        let live = cgroup::HostProcess {
            parent: 900,
            starttime: 10,
            state: 'S',
            namespace_pid: 1,
        };
        let descendant = cgroup::HostProcess {
            parent: 901,
            starttime: 11,
            state: 'S',
            namespace_pid: 2,
        };
        require_instance_shape(901, 902, live, descendant).unwrap();
        // Either witness already exited is a refusal, because the whole
        // measurement is "these two were here, then the kill, then they
        // were not".
        let dead = cgroup::HostProcess { state: 'Z', ..live };
        assert!(require_instance_shape(901, 902, dead, descendant).is_err());
        let dead = cgroup::HostProcess {
            state: 'Z',
            ..descendant
        };
        assert!(require_instance_shape(901, 902, live, dead).is_err());
    }

    #[test]
    fn a_reused_pid_reads_as_gone_rather_than_as_a_survivor() {
        let live = std::process::id();
        let starttime = cgroup::host_process(live).unwrap().unwrap().starttime;
        assert!(!is_gone(live, starttime).unwrap());
        // The same pid with any other start time is a different process, so
        // whatever was being measured is gone. Without this the driver would
        // wait out its whole deadline on a busy host and blame the teardown.
        assert!(is_gone(live, starttime.wrapping_add(1)).unwrap());
    }

    #[test]
    fn a_zombie_reads_as_gone_rather_than_as_a_survivor() {
        // A real one: spawn, let it exit, and never wait for it. Its
        // `/proc` entry survives with its original start time, which is
        // exactly the shape an orphaned stage 2 has between exiting and
        // being adopted -- and reading it as live would fail the probe for
        // someone else's scheduling rather than for a teardown that broke.
        let executable = std::env::current_exe().unwrap();
        let mut corpse = Command::new(executable)
            .args([
                "--exact",
                "transition::tests::kill_hold_descendant_helper",
                "--nocapture",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = corpse.id();
        let starttime = cgroup::host_process(pid).unwrap().unwrap().starttime;

        let deadline = Instant::now() + Duration::from_secs(10);
        let zombie = loop {
            let process = cgroup::host_process(pid).unwrap();
            match process {
                Some(process) if process.state == 'Z' => break true,
                // Reaped by something else before it was observed: the
                // teardown reading is the same, so the assertion below
                // still holds and the test is not weakened.
                None => break false,
                Some(_) if Instant::now() >= deadline => {
                    panic!("the helper never exited, so no zombie was produced")
                }
                Some(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        assert!(
            is_gone(pid, starttime).unwrap(),
            "a {} process must read as gone",
            if zombie { "zombie" } else { "reaped" }
        );
        corpse.wait().unwrap();
    }

    /// The report is a HOST pid and a NAMESPACE pid, in that order.
    ///
    /// `"41 1"` is the interesting refusal: pid 1 of the jail is stage 2, so
    /// a descendant reported as 1 is stage 2 named a second time, and the
    /// descendant exists precisely to be a different process. The two pids
    /// being EQUAL is not refused any more and must not be -- a host pid and
    /// a namespace pid share no numbering, so `"41 41"` is an ordinary run
    /// in which the jail's second process happens to be numbered like stage
    /// 2's host pid.
    #[test]
    fn the_kill_reaps_report_admits_a_host_pid_and_a_namespace_pid() {
        assert_eq!(parse_kill_reaps_report("41 42").unwrap(), (41, 42));
        assert_eq!(parse_kill_reaps_report("41 41").unwrap(), (41, 41));
        for refused in [
            "41", "41 42 43", "41 1", "41 0", "41  42", " 41 42", "41 x", "",
        ] {
            assert!(
                parse_kill_reaps_report(refused).is_err(),
                "{refused:?} must not parse as a kill-reaps report"
            );
        }
    }

    #[test]
    fn the_held_stage_2_is_read_by_its_exact_marker() {
        let line = format!("{STAGE2_HOLD_MARKER} descendant=2");
        assert_eq!(parse_stage2_hold(&line).unwrap(), 2);
        for refused in [
            "TD-JAIL-STAGE2-OK descendant=2",
            "TD-JAIL-STAGE2-HOLDING descendant=",
            "TD-JAIL-STAGE2-HOLDING descendant=-1",
            "TD-JAIL-STAGE2-HOLDING 2",
            "descendant=2",
            "",
        ] {
            assert!(
                parse_stage2_hold(refused).is_err(),
                "{refused:?} must not read as a stage-2 hold report"
            );
        }
    }

    #[test]
    fn a_report_without_its_terminator_is_refused_rather_than_used() {
        let mut whole = "41 42\n".as_bytes();
        assert_eq!(
            read_report_line(&mut whole, "role").unwrap(),
            "41 42".to_string()
        );
        // EOF mid-line is the shape a role that died before reporting
        // produces, and reading it as a complete report would name pids it
        // never finished writing.
        let mut truncated = "41 4".as_bytes();
        assert!(read_report_line(&mut truncated, "role").is_err());
        let long = format!("{}\n", "9".repeat(KILL_REAPS_REPORT_LIMIT as usize + 1));
        let mut long = long.as_bytes();
        assert!(read_report_line(&mut long, "role").is_err());
    }

    #[test]
    fn application_session_child_helper() {
        let Some(parent) = std::env::var_os("TD_JAIL_TEST_APPLICATION_SESSION_CHILD") else {
            return;
        };
        let parent = parent.to_str().unwrap().parse().unwrap();
        contain_application_session(parent).unwrap();
        let containment =
            process_containment(&fs::read_to_string("/proc/self/stat").unwrap()).unwrap();
        writeln!(
            io::stderr(),
            "{} {} {} {}",
            std::process::id(),
            containment.process_group,
            containment.session,
            containment.terminal
        )
        .unwrap();
        io::stderr().flush().unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn application_session_parent_helper() {
        if std::env::var_os("TD_JAIL_TEST_APPLICATION_SESSION_PARENT").is_none() {
            return;
        }
        if let Some(parent) =
            std::env::var_os("TD_JAIL_TEST_APPLICATION_SESSION_PARENT_DETACH_FROM")
        {
            contain_application_session(parent.to_str().unwrap().parse().unwrap()).unwrap();
        }
        let executable = std::env::current_exe().unwrap();
        let mut child = Command::new(executable)
            .args([
                "--exact",
                "transition::tests::application_session_child_helper",
                "--nocapture",
            ])
            .env(
                "TD_JAIL_TEST_APPLICATION_SESSION_CHILD",
                std::process::id().to_string(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut readiness = String::new();
        std::io::BufReader::new(stderr)
            .read_line(&mut readiness)
            .unwrap();
        write!(io::stderr(), "{readiness}").unwrap();
        io::stderr().flush().unwrap();
        let _ = child.wait();
    }

    #[test]
    fn killing_the_waiting_parent_kills_the_detached_application_session() {
        run_application_session_parent_death(false);
    }

    #[test]
    fn a_no_terminal_supervisor_group_remains_the_application_stop_scope() {
        run_application_session_parent_death(true);
    }

    fn run_application_session_parent_death(supervised_group: bool) {
        let executable = std::env::current_exe().unwrap();
        let mut command = Command::new(executable);
        command
            .args([
                "--exact",
                "transition::tests::application_session_parent_helper",
                "--nocapture",
            ])
            .env("TD_JAIL_TEST_APPLICATION_SESSION_PARENT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if supervised_group {
            command.env(
                "TD_JAIL_TEST_APPLICATION_SESSION_PARENT_DETACH_FROM",
                std::process::id().to_string(),
            );
        }
        let mut parent = command.spawn().unwrap();
        let parent_pid = parent.id();
        let stderr = parent.stderr.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut readiness = String::new();
            let result = std::io::BufReader::new(stderr)
                .read_line(&mut readiness)
                .map(|_| readiness);
            let _ = sender.send(result);
        });
        let readiness = receiver.recv_timeout(Duration::from_secs(2));
        let observed = readiness
            .map_err(|error| io::Error::other(format!("application session readiness: {error}")))
            .and_then(|result| result)
            .and_then(|line| parse_application_session_readiness(&line));
        let before = observed
            .as_ref()
            .ok()
            .map(|(pid, _, _, _)| {
                fs::read_to_string(format!("/proc/{pid}/stat"))
                    .and_then(|stat| process_state_and_starttime(&stat))
            })
            .transpose();

        parent.kill().unwrap();
        let _ = parent.wait().unwrap();

        let (pid, process_group, session, terminal) = observed.unwrap();
        let expected = if supervised_group { parent_pid } else { pid };
        assert_eq!(process_group, expected);
        assert_eq!(session, expected);
        assert_eq!(terminal, 0);
        let (_, starttime) = before.unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match fs::read_to_string(format!("/proc/{pid}/stat")) {
                // ESRCH as well as ENOENT: a task being reaped between the
                // open and the read gives `ESRCH`, which `std` leaves as
                // `Uncategorized`, and this loop polls exactly while that
                // is happening. Seen failing here as `No such process (os
                // error 3)`. `cgroup::reads_as_gone` says the same thing
                // for the production readers.
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(3) =>
                {
                    break
                }
                Err(error) => panic!("read application session: {error}"),
                Ok(stat) => {
                    let (state, current_starttime) = process_state_and_starttime(&stat).unwrap();
                    if state == 'Z' || current_starttime != starttime {
                        break;
                    }
                    if Instant::now() >= deadline {
                        panic!("application session survived its waiting parent");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn parse_application_session_readiness(text: &str) -> io::Result<(u32, u32, u32, i64)> {
        let mut fields = text.split_whitespace();
        let pid = parse_test_field(&mut fields, "pid")?;
        let process_group = parse_test_field(&mut fields, "process group")?;
        let session = parse_test_field(&mut fields, "session")?;
        let terminal = parse_test_field(&mut fields, "terminal")?;
        if fields.next().is_some() {
            return Err(io::Error::other(
                "application session readiness has extra fields",
            ));
        }
        Ok((pid, process_group, session, terminal))
    }

    fn parse_test_field<'a, T: std::str::FromStr>(
        fields: &mut impl Iterator<Item = &'a str>,
        name: &str,
    ) -> io::Result<T> {
        fields
            .next()
            .ok_or_else(|| {
                io::Error::other(format!("application session readiness has no {name}"))
            })?
            .parse()
            .map_err(|_| io::Error::other(format!("invalid application session {name}")))
    }

    fn process_state_and_starttime(stat: &str) -> io::Result<(char, u64)> {
        let (_, fields) = stat
            .rsplit_once(") ")
            .ok_or_else(|| io::Error::other("process stat has no command terminator"))?;
        let mut fields = fields.split_whitespace();
        let state = fields
            .next()
            .and_then(|value| value.chars().next())
            .ok_or_else(|| io::Error::other("process stat has no state"))?;
        let starttime = fields
            .nth(18)
            .ok_or_else(|| io::Error::other("process stat has no starttime"))?
            .parse()
            .map_err(|error| io::Error::other(format!("invalid process starttime: {error}")))?;
        Ok((state, starttime))
    }

    #[test]
    fn device_number_decoder_matches_the_compiled_roster() {
        fn encode(major: u64, minor: u64) -> u64 {
            ((major & 0xfff) << 8)
                | ((major & 0xffff_f000) << 32)
                | (minor & 0xff)
                | ((minor & 0xffff_ff00) << 12)
        }

        for (_, major, minor) in DEVICE_NODES {
            assert_eq!(device_numbers(encode(*major, *minor)), (*major, *minor));
        }
    }

    #[test]
    fn mountinfo_parser_requires_type_and_options() {
        let mountinfo = "1 0 0:1 / / ro,nosuid,nodev - tmpfs tmpfs rw\n\
                         2 1 0:2 / /tmp rw,nosuid,nodev - tmpfs tmpfs rw,size=524288k\n";
        assert!(require_mount(
            mountinfo,
            "/",
            Some("tmpfs"),
            &["ro", "nosuid", "nodev"],
            &["rw"]
        )
        .is_ok());
        assert!(require_mount(mountinfo, "/", Some("proc"), &["ro"], &[]).is_err());
        assert!(require_mount(mountinfo, "/tmp", Some("tmpfs"), &["ro"], &[]).is_err());
        assert!(require_mount(mountinfo, "/tmp", None, &["rw"], &["ro"]).is_ok());
        assert!(require_mount(mountinfo, "/missing", Some("tmpfs"), &[], &[]).is_err());
        assert!(require_mount_super_option(mountinfo, "/tmp", "size=524288k").is_ok());
        assert!(require_mount_super_option(mountinfo, "/tmp", "size=1k").is_err());

        let binds = "1 0 0:1 / / rw - ext4 root rw\n\
                     2 1 0:2 / /run/user/1000 rw - tmpfs run rw\n\
                     3 1 0:2 /td-app/fixture /tmp/td-jail-root/run/user/1000/td-app rw - tmpfs run rw\n";
        assert!(require_bind_source(
            binds,
            Path::new("/run/user/1000/td-app/fixture"),
            Path::new("/tmp/td-jail-root/run/user/1000/td-app"),
        )
        .is_ok());
        assert!(require_bind_source(
            &binds.replace("/td-app/fixture", "/td-app/other"),
            Path::new("/run/user/1000/td-app/fixture"),
            Path::new("/tmp/td-jail-root/run/user/1000/td-app"),
        )
        .is_err());

        let canonical_home = "1 0 0:1 / / rw - erofs root rw\n\
                              2 1 0:2 / /var rw - btrfs var rw\n\
                              3 1 0:2 /home/tester/state /tmp/td-jail-root/home/td rw - btrfs var rw\n";
        assert!(require_bind_source(
            canonical_home,
            Path::new("/var/home/tester/state"),
            Path::new("/tmp/td-jail-root/home/td"),
        )
        .is_ok());
        assert!(require_bind_source(
            canonical_home,
            Path::new("/home/tester/state"),
            Path::new("/tmp/td-jail-root/home/td"),
        )
        .is_err());

        let escaped = "1 0 0:1 / / rw - tmpfs root rw\n\
                       2 1 0:3 /path\\040with\\134slash /source\\040dir rw - tmpfs tmpfs rw\n\
                       3 1 0:3 /path\\040with\\134slash /target rw - tmpfs tmpfs rw\n";
        assert!(
            require_bind_source(escaped, Path::new("/source dir"), Path::new("/target"),).is_ok()
        );
        assert!(decode_mountinfo_path("/bad\\777").is_err());

        let shadowed = "1 0 0:1 / / rw - tmpfs root rw\n\
                        2 1 8:1 /hidden /a/b rw - ext4 hidden rw\n\
                        3 1 0:3 / /a rw - tmpfs visible rw\n";
        assert_eq!(
            mount_identity_for_path(shadowed, Path::new("/a/b/file")).unwrap(),
            MountIdentity {
                device: "0:3".into(),
                root: PathBuf::from("/b/file"),
            }
        );
        let visible_child = format!("{shadowed}4 3 0:4 /child /a/b rw - tmpfs child rw\n");
        assert_eq!(
            mount_identity_for_path(&visible_child, Path::new("/a/b/file")).unwrap(),
            MountIdentity {
                device: "0:4".into(),
                root: PathBuf::from("/child/file"),
            }
        );
    }

    #[test]
    fn grant_mount_identity_refuses_reserved_and_other_home_aliases() {
        let base = "1 0 8:1 / / rw - ext4 root rw\n\
                    2 1 0:2 / /run rw - tmpfs run rw\n\
                    3 2 0:3 / /run/shm rw - tmpfs shm rw\n\
                    4 1 0:4 / /home/other rw - btrfs other rw\n\
                    5 1 0:5 / /home/tester/Media rw - btrfs own rw\n";
        let source = Path::new("/mnt/grant");
        let allowed_home = Path::new("/home/tester");
        let home_roots = [PathBuf::from("/home")];

        let check = |mountinfo: &str| {
            require_grant_mount_identities(
                source,
                &mount_tree_identities(mountinfo, source).unwrap(),
                &mount_tree_identities(mountinfo, Path::new("/run")).unwrap(),
                &mount_identity_for_path(mountinfo, allowed_home).unwrap(),
                &mount_tree_identities(mountinfo, Path::new("/home")).unwrap(),
                &mount_tree_identities(mountinfo, allowed_home).unwrap(),
                &mount_identities_outside_allowed_home(mountinfo, &home_roots, allowed_home)
                    .unwrap(),
            )
        };

        let reserved_alias = format!("{base}6 1 0:3 / /mnt/grant/nested rw - tmpfs shm rw\n");
        assert!(require_grant_mount_identities(
            source,
            &mount_tree_identities(&reserved_alias, source).unwrap(),
            &mount_tree_identities(&reserved_alias, Path::new("/run")).unwrap(),
            &mount_identity_for_path(&reserved_alias, allowed_home).unwrap(),
            &mount_tree_identities(&reserved_alias, Path::new("/home")).unwrap(),
            &mount_tree_identities(&reserved_alias, allowed_home).unwrap(),
            &mount_identities_outside_allowed_home(&reserved_alias, &home_roots, allowed_home,)
                .unwrap(),
        )
        .unwrap_err()
        .to_string()
        .contains("aliases a reserved mount"));

        let other_home = format!("{base}6 1 0:4 / /mnt/grant/nested rw - btrfs other rw\n");
        assert!(check(&other_home)
            .unwrap_err()
            .to_string()
            .contains("aliases another home mount"));

        let mixed_homes = format!(
            "{base}6 1 0:4 / /mnt/grant/other rw - btrfs other rw\n\
             7 1 0:5 / /mnt/grant/own rw - btrfs own rw\n"
        );
        assert!(check(&mixed_homes)
            .unwrap_err()
            .to_string()
            .contains("aliases another home mount"));

        let duplicated_home_identity = format!(
            "{base}6 1 0:5 / /mnt/grant/own rw - btrfs own rw\n\
             7 4 0:5 / /home/other/own-alias rw - btrfs own rw\n"
        );
        assert!(check(&duplicated_home_identity)
            .unwrap_err()
            .to_string()
            .contains("aliases another home mount"));

        for admitted in [
            format!("{base}6 1 0:6 / /mnt/grant/nested rw - tmpfs nested rw\n"),
            format!("{base}6 1 8:1 /home/tester/Projects /mnt/grant/nested rw - ext4 root rw\n"),
            format!("{base}6 1 0:5 / /mnt/grant/nested rw - btrfs own rw\n"),
        ] {
            check(&admitted).unwrap();
        }
    }

    #[test]
    fn grant_mount_identity_allows_home_below_reserved_backing_volume() {
        let base = "1 0 7:0 / / ro - erofs root ro\n\
                    2 1 0:16 / /run rw - tmpfs run rw\n\
                    3 2 0:18 / /run/td-volume ro - btrfs volume ro\n\
                    4 1 0:18 /@var /var rw - btrfs volume rw\n\
                    5 4 0:18 /@var/home/tester/Downloads /var/home/tester/Downloads rw - btrfs volume rw\n";
        let source = Path::new("/var/home/tester/Downloads");
        let allowed_home = Path::new("/var/home/tester");
        let home_roots = vec![PathBuf::from("/var/home")];
        let state_root = Path::new("/var/home/tester/.td/app");

        let check = |mountinfo: &str| {
            let mut reserved = mount_tree_identities(mountinfo, Path::new("/run")).unwrap();
            reserved.extend(mount_tree_identities(mountinfo, state_root).unwrap());
            require_grant_mount_identities(
                source,
                &mount_tree_identities(mountinfo, source).unwrap(),
                &reserved,
                &mount_identity_for_path(mountinfo, allowed_home).unwrap(),
                &mount_tree_identities(mountinfo, Path::new("/var/home")).unwrap(),
                &mount_tree_identities(mountinfo, allowed_home).unwrap(),
                &mount_identities_outside_allowed_home(mountinfo, &home_roots, allowed_home)
                    .unwrap(),
            )
        };

        check(base).unwrap();
        // A grant of a home child needs no mount at the source: with the
        // fixture's row there removed, the same grant is admitted.
        let unmarked = base.replace(
            "5 4 0:18 /@var/home/tester/Downloads /var/home/tester/Downloads rw - btrfs volume rw\n",
            "",
        );
        assert_ne!(unmarked, base);
        check(&unmarked).unwrap();

        let own_home_nested = format!(
            "{base}6 5 0:18 /@var/home/tester/Documents \
             /var/home/tester/Downloads/nested rw - btrfs volume rw\n"
        );
        check(&own_home_nested).unwrap();

        let other_home_nested = format!(
            "{base}6 4 0:18 /@var/home/other /var/home/other rw - btrfs volume rw\n\
             7 5 0:18 /@var/home/other \
             /var/home/tester/Downloads/nested rw - btrfs volume rw\n"
        );
        assert!(check(&other_home_nested)
            .unwrap_err()
            .to_string()
            .contains("aliases a reserved mount"));
        assert!(require_grant_mount_identities(
            source,
            &mount_tree_identities(&other_home_nested, source).unwrap(),
            &mount_tree_identities(&other_home_nested, state_root).unwrap(),
            &mount_identity_for_path(&other_home_nested, allowed_home).unwrap(),
            &mount_tree_identities(&other_home_nested, Path::new("/var/home")).unwrap(),
            &mount_tree_identities(&other_home_nested, allowed_home).unwrap(),
            &mount_identities_outside_allowed_home(&other_home_nested, &home_roots, allowed_home,)
                .unwrap(),
        )
        .unwrap_err()
        .to_string()
        .contains("aliases another home mount"));

        let whole_volume_nested =
            format!("{base}6 5 0:18 / /var/home/tester/Downloads/nested rw - btrfs volume rw\n");
        assert!(check(&whole_volume_nested)
            .unwrap_err()
            .to_string()
            .contains("aliases a reserved mount"));

        let state_alias = base.replace(
            "/@var/home/tester/Downloads /var/home/tester/Downloads",
            "/@var/home/tester/.td/app /var/home/tester/Downloads",
        );
        assert!(check(&state_alias)
            .unwrap_err()
            .to_string()
            .contains("aliases a reserved mount"));
    }

    #[test]
    fn grant_mount_identity_keeps_backing_volume_exception_home_specific() {
        let mountinfo = "1 0 7:0 / / ro - erofs root ro\n\
                         2 1 0:16 / /run rw - tmpfs run rw\n\
                         3 2 0:18 / /run/td-volume ro - btrfs volume ro\n\
                         4 1 0:18 /@var /var rw - btrfs volume rw\n";
        let source = Path::new("/var/media");
        let allowed_home = Path::new("/var/home/tester");
        assert!(require_grant_mount_identities(
            source,
            &mount_tree_identities(mountinfo, source).unwrap(),
            &mount_tree_identities(mountinfo, Path::new("/run")).unwrap(),
            &mount_identity_for_path(mountinfo, allowed_home).unwrap(),
            &mount_tree_identities(mountinfo, Path::new("/var/home")).unwrap(),
            &mount_tree_identities(mountinfo, allowed_home).unwrap(),
            &BTreeSet::new(),
        )
        .unwrap_err()
        .to_string()
        .contains("aliases a reserved mount"));

        let root_home = "1 0 7:0 / / ro - erofs root ro\n\
                         2 1 0:16 / /run rw - tmpfs run rw\n\
                         3 2 0:19 / /run/td-volume ro - ext4 home ro\n\
                         4 1 0:19 / /var/home/tester rw - ext4 home rw\n";
        assert!(require_grant_mount_identities(
            Path::new("/var/home/tester/Downloads"),
            &mount_tree_identities(root_home, Path::new("/var/home/tester/Downloads")).unwrap(),
            &mount_tree_identities(root_home, Path::new("/run")).unwrap(),
            &mount_identity_for_path(root_home, allowed_home).unwrap(),
            &mount_tree_identities(root_home, Path::new("/var/home")).unwrap(),
            &mount_tree_identities(root_home, allowed_home).unwrap(),
            &BTreeSet::new(),
        )
        .unwrap_err()
        .to_string()
        .contains("aliases a reserved mount"));

        let whole_home_alias = "1 0 7:0 / / ro - erofs root ro\n\
                                2 1 0:16 / /run rw - tmpfs run rw\n\
                                3 2 0:18 / /run/td-volume ro - btrfs volume ro\n\
                                4 1 0:18 /@var /var rw - btrfs volume rw\n\
                                5 4 0:20 / /var/home/tester/.td/app rw - tmpfs state rw\n\
                                6 4 0:18 /@var/home/tester \
                                /var/home/tester/homelink rw - btrfs volume rw\n";
        let alias = Path::new("/var/home/tester/homelink");
        let mut reserved = mount_tree_identities(whole_home_alias, Path::new("/run")).unwrap();
        reserved.extend(
            mount_tree_identities(whole_home_alias, Path::new("/var/home/tester/.td/app")).unwrap(),
        );
        let whole_home_error = require_grant_mount_identities(
            alias,
            &mount_tree_identities(whole_home_alias, alias).unwrap(),
            &reserved,
            &mount_identity_for_path(whole_home_alias, allowed_home).unwrap(),
            &mount_tree_identities(whole_home_alias, Path::new("/var/home")).unwrap(),
            &mount_tree_identities(whole_home_alias, allowed_home).unwrap(),
            &BTreeSet::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(whole_home_error
            .contains("identity 0:18:/@var/home/tester aliases a reserved mount identity 0:18:/"));
    }

    #[test]
    fn grant_mount_rows_are_unique_present_and_sorted_deepest_first() {
        let mountinfo = "1 0 0:1 / / rw - tmpfs root rw\n\
                         2 1 0:2 / /grant rw,nosuid,nodev,noexec - tmpfs grant rw\n\
                         3 2 0:3 / /grant/a rw,nosuid,nodev,noexec - tmpfs a rw\n\
                         4 2 0:4 / /grant/z rw,nosuid,nodev,noexec - tmpfs z rw\n\
                         5 3 0:5 / /grant/a/deep rw,nosuid,nodev,noexec - tmpfs deep rw\n";
        let mut rows = grant_mount_rows(mountinfo, Path::new("/grant")).unwrap();
        sort_grant_mount_rows(&mut rows);
        assert_eq!(
            rows.iter()
                .map(|row| row.mountpoint.as_path())
                .collect::<Vec<_>>(),
            [
                Path::new("/grant/a/deep"),
                Path::new("/grant/z"),
                Path::new("/grant/a"),
                Path::new("/grant"),
            ]
        );
        assert!(grant_mount_rows(
            &mountinfo.replace("/grant rw", "/other rw"),
            Path::new("/grant"),
        )
        .is_err());
        let duplicate =
            format!("{mountinfo}6 1 0:6 / /grant rw,nosuid,nodev,noexec - tmpfs duplicate rw\n");
        assert!(grant_mount_rows(&duplicate, Path::new("/grant")).is_err());
    }

    #[test]
    fn grant_mount_policy_flags_are_exact() {
        let hardened =
            sys::MS_REMOUNT | sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;
        assert_eq!(grant_mount_policy_flags(false, false), hardened);
        assert_eq!(
            grant_mount_policy_flags(true, false),
            hardened | sys::MS_RDONLY
        );
        // Only the workspace kind's worktrees and system trees are executable.
        assert_eq!(
            grant_mount_policy_flags(false, true),
            hardened & !sys::MS_NOEXEC
        );
    }

    #[test]
    fn grant_scaffolds_are_exhaustive_outside_private_home() {
        assert_eq!(
            RUNTIME_ALIASES,
            [
                ("bin", "/usr/bin"),
                ("lib", "/usr/lib"),
                ("lib64", "/usr/lib64"),
                ("sbin", "/usr/sbin"),
            ]
        );
        let base = grant_scaffold_names(true, false, false, &[]).unwrap();
        assert_eq!(
            base.get(Path::new("/")),
            Some(&BTreeSet::from([
                "app".to_string(),
                "dev".to_string(),
                "etc".to_string(),
                "home".to_string(),
                "proc".to_string(),
                "run".to_string(),
                "tmp".to_string(),
                "usr".to_string(),
                "var".to_string(),
            ]))
        );
        assert_eq!(
            base.get(Path::new("/home")),
            Some(&BTreeSet::from(["td".to_string()]))
        );
        let filesystems = [
            Stage2Filesystem {
                target: PathBuf::from("/mnt/media/pictures"),
                read_only: true,
                source_kind: FilesystemSourceKind::Directory,
            },
            Stage2Filesystem {
                target: PathBuf::from("/var/fixture-file"),
                read_only: true,
                source_kind: FilesystemSourceKind::File,
            },
            Stage2Filesystem {
                target: PathBuf::from("/home/td/Downloads"),
                read_only: false,
                source_kind: FilesystemSourceKind::Directory,
            },
            Stage2Filesystem {
                target: PathBuf::from("/home/tester/Projects"),
                read_only: false,
                source_kind: FilesystemSourceKind::Directory,
            },
        ];
        let dynamic = grant_scaffold_names(true, true, false, &[]).unwrap();
        for alias in ["bin", "lib", "lib64", "sbin"] {
            assert!(dynamic[Path::new("/")].contains(alias));
            assert!(!base[Path::new("/")].contains(alias));
        }
        let probed = grant_scaffold_names(true, false, true, &[]).unwrap();
        assert!(probed[Path::new("/")].contains("opt"));
        assert!(!base[Path::new("/")].contains("opt"));
        let names = grant_scaffold_names(true, false, false, &filesystems).unwrap();
        assert_eq!(
            names.get(Path::new("/mnt")),
            Some(&BTreeSet::from(["media".to_string()]))
        );
        assert_eq!(
            names.get(Path::new("/mnt/media")),
            Some(&BTreeSet::from(["pictures".to_string()]))
        );
        assert_eq!(
            names.get(Path::new("/var")),
            Some(&BTreeSet::from([
                "fixture-file".to_string(),
                "tmp".to_string(),
            ]))
        );
        assert_eq!(
            names.get(Path::new("/home")),
            Some(&BTreeSet::from(["td".to_string(), "tester".to_string()]))
        );
        assert!(!names.contains_key(Path::new("/home/td")));
        assert_eq!(
            names.get(Path::new("/home/tester")),
            Some(&BTreeSet::from(["Projects".to_string()]))
        );
    }

    /// The stage-2 readback answers "is this the runtime's own file for the
    /// zone the system named", and every way of getting that wrong.
    ///
    /// A hard link stands in for the bind: `stat` cannot tell one from the
    /// other, and `stat` is all this reads.
    #[test]
    fn the_bound_zone_must_be_the_runtimes_own_file_for_the_named_zone() {
        use std::os::unix::fs::symlink;

        let directory = temporary_directory().unwrap();
        // Canonical, as the shipped caller's `/usr` is: a `TMPDIR` with a
        // symlinked component would otherwise put every zone outside the
        // prefix and fail this for a reason that is not the rule.
        let root = fs::canonicalize(directory.as_path()).unwrap();
        let runtime = root.join("runtime");
        let zoneinfo = runtime.join(authority::ZONEINFO_SUBDIR);
        fs::create_dir_all(zoneinfo.join("Europe")).unwrap();
        fs::create_dir_all(zoneinfo.join("Etc")).unwrap();
        fs::write(zoneinfo.join("Europe/Berlin"), b"TZif2 Berlin").unwrap();
        fs::write(zoneinfo.join("Etc/UTC"), b"TZif2 UTC").unwrap();
        symlink("Etc/UTC", zoneinfo.join("UTC")).unwrap();
        fs::write(zoneinfo.join("Bogus"), b"not a compiled zone").unwrap();
        let outside = root.join("outside");
        fs::write(&outside, b"TZif2 outside").unwrap();
        symlink(&outside, zoneinfo.join("Escape")).unwrap();
        // A `share` that links to a sibling INSIDE the runtime is legal on
        // both sides — the pair of rules is the same pair stage 1 applies, so
        // a tree stage 1 accepts is a tree this accepts.
        let sibling_runtime = root.join("sibling");
        fs::create_dir(&sibling_runtime).unwrap();
        fs::create_dir_all(sibling_runtime.join("real/zoneinfo/Etc")).unwrap();
        fs::write(
            sibling_runtime.join("real/zoneinfo/Etc/UTC"),
            b"TZif2 sibling",
        )
        .unwrap();
        symlink("real", sibling_runtime.join("share")).unwrap();

        let localtime = root.join("localtime");
        let bind = |source: &Path| {
            let _ = fs::remove_file(&localtime);
            fs::hard_link(source, &localtime).unwrap();
        };

        // The named zone's own file, reached directly and through a link.
        bind(&zoneinfo.join("Europe/Berlin"));
        require_bound_zone_at(&localtime, &runtime, "Europe/Berlin").unwrap();
        bind(&zoneinfo.join("Etc/UTC"));
        require_bound_zone_at(&localtime, &runtime, "UTC").unwrap();
        require_bound_zone_at(&localtime, &runtime, "Etc/UTC").unwrap();

        // A zone file, but not the one the system named.
        assert!(require_bound_zone_at(&localtime, &runtime, "Europe/Berlin").is_err());
        // A name outside the grammar never reaches the filesystem.
        assert!(require_bound_zone_at(&localtime, &runtime, "../outside").is_err());
        // A source that leaves the zoneinfo tree is refused HERE too, not
        // only by stage 1: containment proved on one side of the bind is
        // containment this readback is trusting rather than checking.
        bind(&outside);
        assert!(require_bound_zone_at(&localtime, &runtime, "Escape").is_err());
        // Bound bytes that are not a compiled zone: glibc would read them as
        // UTC in silence.
        bind(&zoneinfo.join("Bogus"));
        assert!(require_bound_zone_at(&localtime, &runtime, "Bogus").is_err());
        // Nothing bound at all, and a directory where the file should be.
        fs::remove_file(&localtime).unwrap();
        assert!(require_bound_zone_at(&localtime, &runtime, "UTC").is_err());
        fs::create_dir(&localtime).unwrap();
        assert!(require_bound_zone_at(&localtime, &runtime, "UTC").is_err());
        fs::remove_dir(&localtime).unwrap();

        let sibling_zone = sibling_runtime.join("real/zoneinfo/Etc/UTC");
        fs::hard_link(&sibling_zone, &localtime).unwrap();
        require_bound_zone_at(&localtime, &sibling_runtime, "Etc/UTC").unwrap();
    }

    /// The terminal readback answers "is this the one read-only description
    /// for the launcher's TERM", and every way of getting that wrong — first
    /// among them the way the first boot got it wrong: an entry at `0644`,
    /// which is what the image's staging copy leaves and what td-jail refused
    /// in every terminal window.
    #[test]
    fn the_bound_terminfo_entry_must_be_the_one_read_only_description() {
        // The database's directories spend the test at 0555, and a
        // failing assertion must not leave them that way: the guard puts
        // the write bits back and removes the tree however the test ends.
        struct Scratch {
            directory: PathBuf,
            locked: Vec<PathBuf>,
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                for path in &self.locked {
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
                }
                let _ = fs::remove_dir_all(&self.directory);
            }
        }
        let set = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let directory = temporary_directory().unwrap();
        let database = directory.join("terminfo");
        let letter = database.join("t");
        let entry = letter.join("td-term");
        let _scratch = Scratch {
            directory: directory.clone(),
            locked: vec![database.clone(), letter.clone()],
        };
        fs::create_dir_all(&letter).unwrap();
        fs::write(&entry, b"\x1e\x02td-term|td\0").unwrap();
        set(&entry, 0o444);
        set(&letter, 0o555);
        set(&database, 0o555);
        let db = database.to_str().unwrap();

        assert_eq!(
            require_bound_terminfo_at(db, "td-term").unwrap(),
            entry.to_str().unwrap()
        );

        // The mode the image's staging copy left it at, refused in the words
        // the first boot's windows showed.
        set(&entry, 0o644);
        let refusal = require_bound_terminfo_at(db, "td-term")
            .unwrap_err()
            .to_string();
        assert!(
            refusal.ends_with("mode is 0o644, expected 0o444"),
            "{refusal}"
        );
        set(&entry, 0o444);

        // A name the database does not describe, and one outside the grammar.
        assert!(require_bound_terminfo_at(db, "xterm").is_err());
        assert!(require_bound_terminfo_at(db, "../etc").is_err());

        // A second name beside the granted one, and a second letter: a
        // database the application was not granted.
        set(&letter, 0o755);
        fs::write(letter.join("td-other"), b"\x1e\x02").unwrap();
        set(&letter, 0o555);
        assert!(require_bound_terminfo_at(db, "td-term").is_err());
        set(&letter, 0o755);
        fs::remove_file(letter.join("td-other")).unwrap();
        set(&letter, 0o555);
        set(&database, 0o755);
        fs::create_dir(database.join("x")).unwrap();
        set(&database, 0o555);
        assert!(require_bound_terminfo_at(db, "td-term").is_err());
        set(&database, 0o755);
        fs::remove_dir(database.join("x")).unwrap();
        set(&database, 0o555);

        // A writable letter directory, then a writable database.
        set(&letter, 0o755);
        assert!(require_bound_terminfo_at(db, "td-term").is_err());
        set(&letter, 0o555);
        set(&database, 0o755);
        assert!(require_bound_terminfo_at(db, "td-term").is_err());
        set(&database, 0o555);

        // An empty entry: read-only, at the right path, and describing
        // nothing.
        set(&entry, 0o644);
        fs::write(&entry, b"").unwrap();
        set(&entry, 0o444);
        assert!(require_bound_terminfo_at(db, "td-term").is_err());
    }

    #[test]
    fn selective_etc_identity_is_exact_and_runtime_entries_are_closed() {
        let directory = temporary_directory().unwrap();
        let runtime = directory.join("runtime");
        let etc = runtime.join("etc");
        fs::create_dir_all(etc.join("fonts")).unwrap();
        fs::write(
            etc.join("ld.so.conf"),
            b"include /etc/ld.so.conf.d/*.conf\n",
        )
        .unwrap();
        fs::write(etc.join("unknown"), b"not selected\n").unwrap();
        let fonts = fs::symlink_metadata(etc.join("fonts")).unwrap();
        let ld_so_conf = fs::symlink_metadata(etc.join("ld.so.conf")).unwrap();

        let selected = selected_runtime_etc(&runtime, &APPLICATION_RUNTIME_ETC).unwrap();
        assert_eq!(
            selected,
            [
                RuntimeEtcEntry {
                    name: "fonts",
                    source: etc.join("fonts"),
                    source_kind: FilesystemSourceKind::Directory,
                    source_device: fonts.dev(),
                    source_inode: fonts.ino(),
                },
                RuntimeEtcEntry {
                    name: "ld.so.conf",
                    source: etc.join("ld.so.conf"),
                    source_kind: FilesystemSourceKind::File,
                    source_device: ld_so_conf.dev(),
                    source_inode: ld_so_conf.ino(),
                },
            ]
        );
        let binding = |timezone, firefox_autotest_policy| EtcBinding {
            resolv_conf: false,
            timezone,
            firefox_autotest_policy,
            machine_id: Some("0123456789abcdef0123456789abcdef\n"),
            terminal: None,
        };
        assert!(!expected_etc_names(&selected, binding(None, false))
            .unwrap()
            .contains("firefox"));
        // The grant adds exactly `terminfo`, conditional like `localtime`.
        let granted = EtcBinding {
            terminal: Some("td-term"),
            ..binding(None, false)
        };
        assert!(expected_etc_names(&selected, granted)
            .unwrap()
            .contains("terminfo"));
        assert!(!expected_etc_names(&selected, binding(None, false))
            .unwrap()
            .contains("terminfo"));
        // A launch with no zone expects no `localtime`, and one with a zone
        // expects exactly one more name — the entry is conditional the way
        // `resolv.conf` is, not unconditional the way `machine-id` is.
        assert!(!expected_etc_names(&selected, binding(None, true))
            .unwrap()
            .contains("localtime"));
        assert!(
            expected_etc_names(&selected, binding(Some("Europe/Berlin"), true))
                .unwrap()
                .contains("localtime")
        );
        assert_eq!(
            expected_etc_names(&selected, binding(None, true)).unwrap(),
            BTreeSet::from([
                "firefox".to_string(),
                "fonts".to_string(),
                "group".to_string(),
                "hostname".to_string(),
                "hosts".to_string(),
                "ld.so.conf".to_string(),
                "machine-id".to_string(),
                "nsswitch.conf".to_string(),
                "passwd".to_string(),
                "ssl".to_string(),
            ])
        );
        fs::remove_file(etc.join("ld.so.conf")).unwrap();
        fs::write(etc.join("ld.so.conf"), b"changed identity\n").unwrap();
        assert!(require_runtime_etc_source_identity(selected.get(1).unwrap()).is_err());
        symlink("fonts", etc.join("xdg")).unwrap();
        assert!(selected_runtime_etc(&runtime, &APPLICATION_RUNTIME_ETC).is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn writable_regular_file_probe_opens_without_changing_content() {
        let directory = temporary_directory().unwrap();
        let file = directory.join("grant-file");
        fs::write(&file, b"application-owned").unwrap();
        require_writable_file(&file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"application-owned");
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn regular_file_identity_refuses_a_late_hardlink() {
        let directory = temporary_directory().unwrap();
        let file = directory.join("grant-file");
        fs::write(&file, b"application-owned").unwrap();
        let metadata = fs::symlink_metadata(&file).unwrap();
        let grant = FilesystemGrant {
            source: file.clone(),
            target: PathBuf::from("/grant-file"),
            read_only: true,
            source_kind: FilesystemSourceKind::File,
            source_device: metadata.dev(),
            source_inode: metadata.ino(),
        };
        require_filesystem_source_identity(&grant).unwrap();
        let alias = directory.join("grant-file-alias");
        fs::hard_link(&file, &alias).unwrap();
        assert!(require_filesystem_source_identity(&grant).is_err());
        fs::remove_file(alias).unwrap();
        fs::remove_file(file).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn filesystem_grant_readback_covers_every_nested_mount() {
        let read_only = Stage2Filesystem {
            target: PathBuf::from("/grant"),
            read_only: true,
            source_kind: FilesystemSourceKind::Directory,
        };
        let nested = "10 1 0:1 / / rw,nosuid,nodev,noexec - tmpfs tmpfs rw\n\
                      11 10 0:2 / /grant ro,nosuid,nodev,noexec - tmpfs tmpfs ro\n\
                      12 11 0:3 / /grant/nested ro,nosuid,nodev,noexec - tmpfs tmpfs ro\n";
        require_grant_mount_policy(nested, &read_only).unwrap();
        assert!(require_grant_mount_policy(
            &nested.replace(
                "/grant/nested ro,nosuid,nodev,noexec",
                "/grant/nested rw,nosuid,nodev,noexec"
            ),
            &read_only,
        )
        .is_err());
        assert!(require_grant_mount_policy(
            &nested.replace(
                "/grant/nested ro,nosuid,nodev,noexec",
                "/grant/nested ro,nosuid,nodev"
            ),
            &read_only,
        )
        .is_err());

        let read_write = Stage2Filesystem {
            target: PathBuf::from("/grant"),
            read_only: false,
            source_kind: FilesystemSourceKind::Directory,
        };
        let mixed = nested.replace(
            "/grant ro,nosuid,nodev,noexec",
            "/grant rw,nosuid,nodev,noexec",
        );
        require_grant_mount_policy(&mixed, &read_write).unwrap();
    }

    #[test]
    fn containment_readback_requires_the_parent_and_selected_scope() {
        let detached = "123 (td-jail helper) S 1 123 123 0 0 0 0\n";
        assert_eq!(process_containment(detached).unwrap().parent, 1);
        require_direct_parent(1, detached).unwrap();
        require_detached_session("helper", 123, detached).unwrap();
        require_supervised_group("helper", 123, detached).unwrap();
        assert!(require_direct_parent(2, detached).is_err());
        assert!(require_detached_session(
            "helper",
            123,
            "123 (td-jail helper) S 1 123 122 0 0 0 0\n"
        )
        .is_err());
        assert!(require_supervised_group(
            "helper",
            123,
            "123 (td-jail helper) S 1 122 122 0 0 0 0\n"
        )
        .is_err());
        assert!(require_detached_session(
            "helper",
            123,
            "123 (td-jail ) helper) S 1 123 123 34817 0 0 0\n"
        )
        .is_err());
    }
}
