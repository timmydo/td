use crate::flathub_app::{self, FlathubSource};
use crate::permissions::{
    BusAccess, EmbeddedFormat, FilesystemAccess, PermissionPolicy, PermissionSocket,
    ResourceLimits, MAX_FILESYSTEM_ENTRIES, RESERVED_FILESYSTEM_TREES,
};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

// The mountinfo derivation td-authd publishes views by, one shared file.
pub(crate) use crate::mount_identity::{
    decode_mountinfo_path, mount_identity_for_path, MountIdentity,
};

pub(crate) const CONFIG_PATH: &str = "/etc/td-app.conf";
const REGISTRY_PATH: &str = "/etc/td-applications.tsv";
const PACKAGE_ROOT: &str = "/td/store";
const STATE_ROOT: &str = ".td/app";
pub(crate) const CA_BUNDLE_PATH: &str = "/etc/ssl/certs/ca-certificates.crt";
const RESOLV_CONF_PATH: &str = "/run/resolv.conf";
const TIMEZONE_PATH: &str = "/etc/timezone";
pub(crate) const ZONEINFO_SUBDIR: &str = "share/zoneinfo";
const APPLICATION_UID: u32 = 1000;
const APPLICATION_GID: u32 = 1000;
pub(crate) const CGROUP_ROOT: &str = "/sys/fs/cgroup/td-user-1000";
pub(crate) const RUNTIME_ROOT_NAME: &str = "td-app";
/// td-fetchd's directory under the runtime directory
/// (applications/updates.md#td-mail-and-td-news), bound into a jail only under
/// `sockets=fetch`, and as a directory rather than a socket inode, Pulse's shape, so the socket a
/// restarted service makes is the one a running jail connects to.
pub(crate) const FETCH_RUNTIME_NAME: &str = "td-fetch";
/// The socket td-fetchd serves under that directory.
pub(crate) const FETCH_SOCKET_FILE: &str = "socket";
const CONFIG: &str = "format=1\npackage-root=/td/store\nstate-root=.td/app\nregistry=/etc/td-applications.tsv\nlauncher-table=/etc/td-launcher.tsv\ncgroup-root=/sys/fs/cgroup/td-user-1000\n";
const HOST_ARG: &str = "--host";
const HOST_CGROUP_ROOT: &str = "none";
const FORMAT_PREFIX: &str = "format=";
const PACKAGE_ROOT_PREFIX: &str = "package-root=";
const STATE_ROOT_PREFIX: &str = "state-root=";
const REGISTRY_PREFIX: &str = "registry=";
const LAUNCHER_TABLE_PREFIX: &str = "launcher-table=";
const CGROUP_ROOT_PREFIX: &str = "cgroup-root=";
const CA_BUNDLE_PREFIX: &str = "ca-bundle=";
const RESOLV_CONF_PREFIX: &str = "resolv-conf=";
const SPEC_FORMAT: &str = "format=1";
const NAME_PREFIX: &str = "name=";
const SOURCE_PREFIX: &str = "source=";
const RUNTIME_PREFIX: &str = "runtime=";
const ENTRY_PREFIX: &str = "entry=";
const ENVIRONMENT_SECTION: &str = "[Environment]";
const MAX_CONFIG_BYTES: usize = 4096;
const MAX_STATUS_BYTES: usize = 64 * 1024;
const MAX_PASSWD_BYTES: usize = 64 * 1024;
pub(crate) const MAX_CA_BUNDLE_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_RESOLV_CONF_BYTES: u64 = 64 * 1024;
const MAX_TIMEZONE_BYTES: usize = 128;
const MAX_TIMEZONE_NAME_BYTES: usize = 64;
const MAX_TIMEZONE_COMPONENTS: usize = 3;
const MAX_TZIF_BYTES: u64 = 1024 * 1024;
pub(crate) const TZIF_MAGIC: &[u8; 4] = b"TZif";
const MAX_APPLICATION_SPEC_BYTES: usize = 48 * 1024;
const MAX_APPLICATION_TABLE_BYTES: usize = 1024 * 1024;
const MAX_APPLICATIONS: usize = 256;
pub(crate) const MAX_APPLICATION_NAME_BYTES: usize = 32;
pub(crate) const MAX_ENVIRONMENT_ENTRIES: usize = 256;
const MAX_ENVIRONMENT_NAME_BYTES: usize = 128;
const MAX_ENVIRONMENT_VALUE_BYTES: usize = 4096;
/// terminfo names are short; 64 bytes covers every real one with room.
const MAX_TERMINAL_NAME_BYTES: usize = 64;
/// The image's terminal description database, a store symlink like the CA
/// bundle, and the path the jail binds one entry of it at. Only product mode
/// has one; host mode refuses the terminal grant.
const TERMINFO_PATH: &str = "/etc/terminfo";
pub(crate) const APPLICATION_TERMINFO_PATH: &str = "/etc/terminfo";
const MAX_TERMINFO_ENTRY_BYTES: u64 = 64 * 1024;
/// `TERM` and `TERMINFO`, which the grant derives beyond the compiled spec's
/// own entries. The spec's ceilings are the compiler's; these two are the
/// launcher's, bounded here so each side keeps one number.
pub(crate) const TERMINAL_ENVIRONMENT_ENTRIES: usize = 2;
const TERMINAL_ENVIRONMENT_BYTES: usize = "TERM".len()
    + MAX_TERMINAL_NAME_BYTES
    + 2
    + "TERMINFO".len()
    + APPLICATION_TERMINFO_PATH.len()
    + 2;
const MAX_ENTRY_BYTES: usize = 4096;
const MAX_APPLICATION_ARGUMENTS: usize = 256;
const MAX_APPLICATION_ARGUMENT_BYTES: usize = 64 * 1024;
/// The reviewed dynamic platform, whose `/usr` carries the loader every
/// entry on it needs; `dynamic_runtime` admits it and its versioned
/// successors.
const DYNAMIC_RUNTIME: &str = "freedesktop-platform-25-08";
const STATIC_RUNTIME: &str = "static-runtime-1";
const MAIL_NAME: &str = "mail";
const NEWS_NAME: &str = "news";
const WEB_NAME: &str = "web";
const FIREFOX_LIBRARY_PATH: &str = "/app/lib:/app/lib/firefox";
const FIREFOX_NAME: &str = "firefox";
const PROC_CMDLINE_PATH: &str = "/proc/cmdline";
const MAX_PROC_CMDLINE_BYTES: usize = 4096;
const AUTOTEST_CMDLINE_TOKEN: &str = "td.autotest=1";
const FIREFOX_INPUT_CMDLINE_TOKEN: &str = "td.firefox-input=1";
const FIREFOX_AUDIT_CMDLINE_TOKEN: &str = "td.firefox-seccomp-audit=1";
const KERNEL_AUDIT_CMDLINE_TOKEN: &str = "audit=1";
const FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN: &str = "audit_backlog_limit=8192";
const FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN: &str = "log_buf_len=8M";
const FIREFOX_AUTOTEST_POLICY_PATH: &str = "/run/td-firefox-autotest/policies.json";
const FIREFOX_AUTOTEST_CA_PATH: &str = "/run/td-firefox-autotest/ca.pem";
const FIREFOX_SECCOMP_PROBE_SOURCE: &str = "/var/lib/td-test/td-jail-seccomp-probe";
const MAX_FIREFOX_AUTOTEST_POLICY_BYTES: u64 = 1024;
const MAX_FIREFOX_AUTOTEST_CA_BYTES: u64 = 64 * 1024;
const MAX_FIREFOX_SECCOMP_PROBE_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const FIREFOX_AUTOTEST_POLICY: &str = concat!(
    "{\"policies\":{\"Certificates\":{\"Install\":[",
    "\"/etc/firefox/policies/td-firefox-autotest-ca.pem\"",
    "]}}}\n",
);

/// Which compiled program a launch installs. An application outside these
/// names, and every launch in host mode, gets the standard one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ApplicationFilter {
    Standard,
    Mail,
    News,
    Web,
}

impl ApplicationFilter {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            ApplicationFilter::Standard => "standard",
            ApplicationFilter::Mail => "mail",
            ApplicationFilter::News => "news",
            ApplicationFilter::Web => "web",
        }
    }

    pub(crate) fn from_wire(value: &str) -> Option<Self> {
        match value {
            "standard" => Some(ApplicationFilter::Standard),
            "mail" => Some(ApplicationFilter::Mail),
            "news" => Some(ApplicationFilter::News),
            "web" => Some(ApplicationFilter::Web),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct LaunchPlan {
    /// The application's td identity, which is also what the jail registers
    /// with the broker as this instance's app id. The name is already the
    /// launcher key, the store path shape and the state directory; applications/bus.md adds the
    /// bus credential to that list rather than introducing a second name.
    pub(crate) name: String,
    pub(crate) package_files: PathBuf,
    pub(crate) runtime_files: PathBuf,
    pub(crate) gl: Option<crate::flathub::HeldGl>,
    pub(crate) render_probe: Option<OsString>,
    pub(crate) web_render: bool,
    pub(crate) ca_bundle: ResolvedFile,
    pub(crate) resolv_conf: Option<ResolvedFile>,
    pub(crate) timezone: Option<ResolvedTimezone>,
    pub(crate) firefox_autotest_policy: Option<FirefoxAutotestPolicy>,
    pub(crate) firefox_seccomp_probe: Option<ResolvedFile>,
    pub(crate) application_filter: ApplicationFilter,
    pub(crate) state: StatePlan,
    pub(crate) wayland_socket: PathBuf,
    pub(crate) bus_socket: PathBuf,
    /// Present only when the authenticated permission file requests the
    /// fetch service (`sockets=fetch`): td-fetchd's directory under the
    /// runtime directory, bound read-only beside the bus as a directory,
    /// as Pulse's is, rather than the socket inode, so a client reconnects
    /// after the supervised service replaces its socket. No environment
    /// variable derives from it; the path under `XDG_RUNTIME_DIR` is the
    /// contract.
    pub(crate) fetch_runtime: Option<PathBuf>,
    /// The exact socket resolved under `fetch_runtime`, retained so stage 1
    /// can prove a listener before it creates any namespaces.
    pub(crate) fetch_socket: Option<PathBuf>,
    /// Present only when the authenticated permission file requests Pulse.
    /// Mounting the stable directory, rather than today's socket inode, lets
    /// a client reconnect after the supervised daemon replaces a stale socket.
    pub(crate) pulse_runtime: Option<PathBuf>,
    /// The exact socket resolved under `pulse_runtime`, retained so stage 1
    /// can prove a listener is alive before it creates any namespaces.
    pub(crate) pulse_socket: Option<PathBuf>,
    pub(crate) filesystems: Vec<FilesystemGrant>,
    /// The `[Session Bus Policy]` `own` entries, in the permission file's own
    /// order, which is the canonical one its parser imposes.
    ///
    /// Carried to the broker at phase one and nowhere else: the jail does not
    /// act on these, cannot enforce them, and is not the component that
    /// decides them. It is the courier for a grant the broker applies at
    /// `RequestName`, which is why the list travels with the registration
    /// rather than with the mount plan.
    pub(crate) owned_names: Vec<String>,
    pub(crate) resources: ResolvedResourceLimits,
    pub(crate) entry: String,
    pub(crate) environment: Vec<(OsString, OsString)>,
    pub(crate) loader_library_path: Option<String>,
    /// The runtime supplies the entry's loader, so stage 1 links `/bin`,
    /// `/lib`, `/lib64` and `/sbin` into `/usr` and stage 2 proves them,
    /// whether or not the package carries a library path of its own; a
    /// static empty-runtime application gets no aliases.
    pub(crate) runtime_aliases: bool,
    pub(crate) arguments: Vec<OsString>,
    /// `devices=tty`: stage 1 acquires the launcher's fresh terminal as the
    /// session's controlling terminal and stage 2 hands it to the entry.
    pub(crate) terminal: bool,
    /// Present exactly when `terminal` is: the description stage 1 binds.
    pub(crate) terminfo: Option<ResolvedTerminfo>,
    pub(crate) outside_uid: u32,
    pub(crate) outside_gid: u32,
    pub(crate) inside_uid: u32,
    pub(crate) inside_gid: u32,
    pub(crate) isolate_network: bool,
    pub(crate) enforce_cgroup: bool,
    pub(crate) host_mode: bool,
    /// For a spec served from Flathub, the shared locks on the generation
    /// it binds and on the runtime store's `current` beside it, which
    /// stage 1 keeps open for the launch.
    pub(crate) generation: Vec<File>,
}

#[derive(Clone, Debug)]
struct ProductConfig {
    package_root: PathBuf,
    registry: PathBuf,
    ca_bundle: ResolvedFile,
    resolv_conf: PathBuf,
    /// Where the system names its zone, or `None` for a launch that must not
    /// read one. Host mode is that `None`: its inputs come from the fixture's
    /// own configuration file, so reaching for the developer's ambient
    /// `/etc/timezone` would both break the fixture-owned-input contract and
    /// refuse every empty-runtime fixture on a machine that names a zone.
    timezone: Option<PathBuf>,
    /// The terminal description database the `devices=tty` grant binds one
    /// entry of, or `None` for host mode, which refuses the grant for the
    /// same fixture-owned-input reason as the zone.
    terminfo: Option<PathBuf>,
    real_home: Option<PathBuf>,
    runtime_root: Option<PathBuf>,
    enforce_cgroup: bool,
    host_mode: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedResourceLimits {
    pub(crate) memory_high_bytes: u64,
    pub(crate) memory_max_bytes: u64,
    pub(crate) pids_max: u32,
    pub(crate) cpu_quota_usec: u64,
    pub(crate) cpu_period_usec: u64,
}

impl ResolvedResourceLimits {
    /// The launch's limits on this machine: a memory share reads its
    /// physical size from `/proc/meminfo`, and a policy without one reads
    /// nothing.
    fn from_policy(resources: ResourceLimits) -> io::Result<Self> {
        Self::from_policy_on(resources, physical_memory_bytes)
    }

    /// A host-mode launch reads no machine state, as it reads no zone or
    /// terminal database, so a share resolves against nothing: the floors.
    /// Its inputs stay the fixture's, and a build's per-process data cap
    /// does not depend on the size of the host running it.
    fn for_launch(resources: ResourceLimits, host_mode: bool) -> io::Result<Self> {
        if host_mode {
            Self::from_policy_on(resources, || Ok(0))
        } else {
            Self::from_policy(resources)
        }
    }

    fn from_policy_on(
        resources: ResourceLimits,
        physical_memory: impl FnOnce() -> io::Result<u64>,
    ) -> io::Result<Self> {
        let resources = complete_resources(resources)?;
        let physical_bytes = if resources.scales_with_memory() {
            Some(physical_memory()?)
        } else {
            None
        };
        let (memory_high_bytes, memory_max_bytes) =
            resources.resolve_memory(physical_bytes).map_err(invalid)?;
        let (Some(pids_max), Some(cpu_max)) = (resources.pids_max(), resources.cpu_max()) else {
            return Err(invalid("application resource baseline is incomplete"));
        };
        Ok(Self {
            memory_high_bytes,
            memory_max_bytes,
            pids_max,
            cpu_quota_usec: cpu_max.quota_usec(),
            cpu_period_usec: cpu_max.period_usec(),
        })
    }

    pub(crate) fn from_stage2(
        memory_high_bytes: u64,
        memory_max_bytes: u64,
        pids_max: u32,
        cpu_quota_usec: u64,
        cpu_period_usec: u64,
    ) -> io::Result<Self> {
        let policy = PermissionPolicy::new()
            .with_memory_high(memory_high_bytes)
            .and_then(|policy| policy.with_memory_max(memory_max_bytes))
            .and_then(|policy| policy.with_pids_max(pids_max))
            .and_then(|policy| policy.with_cpu_max(cpu_quota_usec, cpu_period_usec))
            .map_err(|error| invalid(format!("invalid stage-2 resource limits: {error}")))?;
        Self::from_policy_on(policy.resources(), || {
            Err(invalid("stage-2 resource limits are already resolved"))
        })
    }
}

/// The static rules of a resource policy, which hold on every machine.
fn complete_resources(resources: ResourceLimits) -> io::Result<ResourceLimits> {
    resources
        .complete_or_default()
        .map_err(|error| invalid(format!("application resource policy: {error}")))
}

const PROC_MEMINFO: &str = "/proc/meminfo";
/// Linux's meminfo is under 2 KiB; a larger file is not one to guess from.
const MAX_MEMINFO_BYTES: usize = 16 * 1024;

/// The machine's physical memory, from `MemTotal` in `/proc/meminfo`.
fn physical_memory_bytes() -> io::Result<u64> {
    let mut buffer = [0_u8; MAX_MEMINFO_BYTES];
    let mut file = File::open(PROC_MEMINFO)
        .map_err(|error| io::Error::new(error.kind(), "open /proc/meminfo for MemTotal"))?;
    let mut length = 0;
    loop {
        let Some(free) = buffer.get_mut(length..) else {
            return Err(invalid("/proc/meminfo read past its buffer"));
        };
        if free.is_empty() {
            return Err(invalid("/proc/meminfo exceeds its 16 KiB bound"));
        }
        match file.read(free) {
            Ok(0) => break,
            Ok(read) => length += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let text = buffer
        .get(..length)
        .ok_or_else(|| invalid("/proc/meminfo read past its buffer"))?;
    mem_total_bytes(text)
}

/// `MemTotal:`, spaces, a canonical decimal count, ` kB`: exactly one such
/// line, nonzero, whose byte count fits.
fn mem_total_bytes(meminfo: &[u8]) -> io::Result<u64> {
    let mut found = None;
    for line in meminfo.split(|byte| *byte == b'\n') {
        let Some(rest) = line.strip_prefix(b"MemTotal:") else {
            continue;
        };
        if found.is_some() {
            return Err(invalid("/proc/meminfo repeats MemTotal"));
        }
        let digits = rest.trim_ascii_start();
        let Some(digits) = digits.strip_suffix(b" kB") else {
            return Err(invalid("/proc/meminfo MemTotal is not in kB"));
        };
        if digits.is_empty()
            || !digits.iter().all(u8::is_ascii_digit)
            || (digits.len() > 1 && digits.first() == Some(&b'0'))
        {
            return Err(invalid("/proc/meminfo MemTotal is not a decimal count"));
        }
        let kib = std::str::from_utf8(digits)
            .ok()
            .and_then(|digits| digits.parse::<u64>().ok())
            .filter(|kib| *kib > 0)
            .ok_or_else(|| invalid("/proc/meminfo MemTotal is out of range"))?;
        found = Some(
            kib.checked_mul(1024)
                .ok_or_else(|| invalid("/proc/meminfo MemTotal is out of range"))?,
        );
    }
    found.ok_or_else(|| invalid("/proc/meminfo has no MemTotal"))
}

#[derive(Debug)]
pub(crate) struct StatePlan {
    view_policy: crate::workload_grants::ViewPolicy,
    pub(crate) real_home: PathBuf,
    pub(crate) state_root: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) config: PathBuf,
    pub(crate) cache: PathBuf,
    pub(crate) data: PathBuf,
    pub(crate) local_state: PathBuf,
    pub(crate) runtime: PathBuf,
    pub(crate) machine_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedFile {
    pub(crate) path: PathBuf,
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) size: u64,
}

/// The operator's zone as a NAME, and the compiled TZif the application's own
/// runtime carries for it.
///
/// applications/settled-questions.md answered the timezone question with "a per-user `TZ=` reading
/// the runtime's own zoneinfo is zero td code", and the split here is that answer with the
/// environment variable removed: td owns the NAME, the runtime owns the ZONE FILE, and neither has
/// to ship the other's half. glibc reads `/etc/localtime` when `TZ` is unset, so a bind is the
/// whole mechanism and no application has to be told anything.
///
/// The name is independent of native-system zoneinfo: an application's
/// compiled file must come from its own runtime, even when td's root carries
/// a file for the same name. This resolver never imports native-system zone data.
#[derive(Debug)]
pub(crate) struct ResolvedTimezone {
    pub(crate) name: String,
    pub(crate) file: ResolvedFile,
}

/// The launcher's terminal name and the one description the image's database
/// holds for it, bound at `/etc/terminfo/<c>/<name>` so a terminfo reader in
/// the jail describes the terminal it was actually given.
#[derive(Debug)]
pub(crate) struct ResolvedTerminfo {
    pub(crate) name: String,
    pub(crate) file: ResolvedFile,
}

#[derive(Debug)]
pub(crate) struct FirefoxAutotestPolicy {
    pub(crate) policy: ResolvedFile,
    pub(crate) ca: ResolvedFile,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FilesystemSourceKind {
    Directory,
    File,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FilesystemGrant {
    pub(crate) source: PathBuf,
    pub(crate) target: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) source_kind: FilesystemSourceKind,
    pub(crate) source_device: u64,
    pub(crate) source_inode: u64,
}

pub(crate) fn validate_filesystem_target(path: &Path) -> io::Result<()> {
    let text = path
        .to_str()
        .ok_or_else(|| invalid("filesystem grant target is not UTF-8"))?;
    if text.len() > 4096 || !path.is_absolute() || text == "/" {
        return Err(invalid(
            "filesystem grant target is not a bounded absolute path",
        ));
    }
    let relative = text
        .strip_prefix('/')
        .ok_or_else(|| invalid("filesystem grant target is not absolute"))?;
    if relative
        .split('/')
        .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err(invalid("filesystem grant target is not canonical"));
    }
    Ok(())
}

pub(crate) fn application_name(argv0: &OsStr) -> io::Result<&str> {
    if argv0.as_bytes().last() == Some(&b'/') {
        return Err(invalid("argv[0] has a trailing slash"));
    }
    let name = Path::new(argv0)
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| invalid("argv[0] has no UTF-8 basename"))?;
    validate_application_name(name)?;
    Ok(name)
}

/// A product launch runs only as the account the deployment assigned to
/// `name`, which td-authd's supervised start drops to before it execs
/// td-jail (applications/architecture.md#the-launcher). Any other caller, the human's shell
/// included, is refused here rather than failing later on a home, cache or
/// bus registration that is not its own.
pub(crate) fn require_application_account(name: &str) -> io::Result<()> {
    let (uid, _) = effective_identity()?;
    let policy = crate::app_policy::load()
        .map_err(|error| invalid(format!("{name}: application policy: {error}")))?;
    application_account(uid, name, &policy)
}

pub(crate) fn require_firefox_probe() -> io::Result<()> {
    require_application_account("firefox")?;
    let status = read_bounded("/proc/self/status", MAX_STATUS_BYTES)?;
    let uid = status_id(&status, "Uid:")?;
    if uid == 0
        || status_id(&status, "Gid:")? != uid
        || !crate::workload_accounts::application_groups_match(&status, uid, false, false)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Firefox probe credentials",
        ));
    }
    let (_, spec) = read_application_spec("firefox", &target_config()?)?;
    if !spec.permissions.dri() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Firefox has no devices=dri request",
        ));
    }
    Ok(())
}

/// The one rule every product-launch check applies: the human session's
/// policy assigns `uid` to `name`.
fn application_account(uid: u32, name: &str, policy: &crate::app_policy::Policy) -> io::Result<()> {
    if policy.owner() == 1000 && policy.for_name(name).is_some_and(|rule| rule.uid == uid) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{name} runs only as its own application account, not uid {uid}; td starts it from the desktop, not from a shell"
        ),
    ))
}

pub(crate) fn resolve<I>(
    admission: &impl crate::allocation::Reservations,
    name: &str,
    arguments: I,
) -> io::Result<LaunchPlan>
where
    I: Iterator<Item = OsString>,
{
    require_application_account(name)?;
    let identity = effective_identity()?;
    let mut config = target_config()?;
    config.real_home = Some(PathBuf::from(format!(
        "/var/lib/td/applications/{}",
        identity.0
    )));
    resolve_with_config(
        admission,
        name,
        arguments,
        identity,
        (APPLICATION_UID, APPLICATION_GID),
        config,
    )
}

/// That no product configuration is installed at `path`, `CONFIG_PATH`
/// but in a test: the workspace kind serves any identity but td's
/// account only on a development host.
pub(crate) fn require_no_configuration_at(path: &Path, what: &str) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{what} is unavailable when the product application configuration is installed"
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("inspect product application configuration: {error}"),
        )),
    }
}

pub(crate) fn caller_identity() -> io::Result<(u32, u32)> {
    effective_identity()
}

pub(crate) fn account_home(uid: u32) -> io::Result<PathBuf> {
    passwd_home(uid)
}

pub(crate) fn is_host_argument(argument: &OsStr) -> bool {
    argument == HOST_ARG
}

pub(crate) fn resolve_host<I>(
    admission: &impl crate::allocation::Reservations,
    config_path: &OsStr,
    name: &OsStr,
    arguments: I,
) -> io::Result<LaunchPlan>
where
    I: Iterator<Item = OsString>,
{
    let name = name
        .to_str()
        .ok_or_else(|| invalid("host application name is not UTF-8"))?;
    let outside = effective_identity()?;
    let inside = (APPLICATION_UID, APPLICATION_GID);
    let config = host_config(Path::new(config_path), outside)?;
    resolve_with_config(admission, name, arguments, outside, inside, config)
}

fn render_driver(
    spec: &ParsedSpec,
    (uid, gid): (u32, u32),
    status: &str,
    probe: Option<&OsStr>,
) -> io::Result<Option<flathub_app::GlExtension>> {
    use crate::workload_accounts::{application_groups_match, valid_render_probe};
    if gid != uid
        || status_id(status, "Uid:")? != uid
        || status_id(status, "Gid:")? != gid
        || !application_groups_match(
            status,
            uid,
            probe.is_some() || spec.web_render(),
            crate::workload_accounts::browser_keys(&spec.name, uid),
        )
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected application credentials",
        ));
    }
    let Some(value) = probe else {
        return Ok(None);
    };
    if !spec.permissions.dri() || !valid_render_probe(value.as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "missing render permission or invalid graphics probe",
        ));
    }
    spec.flathub
        .and_then(FlathubSource::driver)
        .map(Some)
        .ok_or_else(|| io::ErrorKind::PermissionDenied.into())
}

fn resolve_with_config<I>(
    admission: &impl crate::allocation::Reservations,
    name: &str,
    arguments: I,
    outside_identity: (u32, u32),
    inside_identity: (u32, u32),
    config: ProductConfig,
) -> io::Result<LaunchPlan>
where
    I: Iterator<Item = OsString>,
{
    validate_application_name(name)?;
    if outside_identity.0 == 0 || outside_identity.1 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "td-jail requires the nonzero application identity",
        ));
    }
    let arguments = collect_arguments(admission, arguments)?;
    let (package, mut spec) = read_application_spec(name, &config)?;

    let (render_probe, driver) = if config.host_mode {
        (None, None)
    } else {
        let probe = env::var_os(crate::workload_accounts::RENDER_PROBE_ENV);
        let status = read_bounded("/proc/self/status", MAX_STATUS_BYTES)?;
        let driver = render_driver(&spec, outside_identity, &status, probe.as_deref())?;
        (probe, driver)
    };
    let ResolvedTrees {
        package_files,
        runtime_files,
        generation,
        gl,
    } = resolve_trees(name, &package, &spec, &config, outside_identity.0, driver)?;

    let relative_entry = spec
        .entry
        .strip_prefix("/app/")
        .ok_or_else(|| invalid("application entry is outside /app"))?;
    let host_entry = package_files.join(relative_entry);
    let entry_metadata = fs::symlink_metadata(&host_entry).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "inspect application entry {}: {error}",
                host_entry.display()
            ),
        )
    })?;
    if !entry_metadata.file_type().is_file() || entry_metadata.mode() & 0o111 == 0 {
        return Err(invalid(format!(
            "application entry {} is not a directly executable regular file",
            host_entry.display()
        )));
    }

    let terminal = spec.permissions.terminal();
    let terminfo = if terminal {
        let name = terminal_name(std::env::var_os("TERM"))?;
        let file = resolve_terminfo_entry(config.terminfo.as_deref(), &name)?;
        Some(ResolvedTerminfo { name, file })
    } else {
        None
    };
    let mut environment = spec
        .environment
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect::<Vec<_>>();
    if gl.is_some() {
        apply_gl_profile(admission, &mut environment, &mut spec.loader_library_path)?;
    }
    if let Some(terminfo) = &terminfo {
        environment = with_terminal_environment(environment, &terminfo.name)?;
    }
    let pulse_requested = spec
        .permissions
        .sockets()
        .any(|socket| socket == PermissionSocket::PulseAudio);
    let fetch_requested = spec
        .permissions
        .sockets()
        .any(|socket| socket == PermissionSocket::Fetch);
    validate_environment_list(
        &environment,
        inside_identity.0,
        spec.loader_library_path.as_deref(),
        pulse_requested,
        terminal,
    )?;
    let (wayland_socket, bus_socket, runtime_root) = if config.host_mode {
        host_session_sockets(outside_identity, config.runtime_root.as_deref())?
    } else {
        let (display, compositor_uid, runtime_root) = stock_session(outside_identity.0, name)?;
        (
            resolved_socket(display, compositor_uid, "Wayland authority")?,
            resolved_socket(
                Path::new(crate::permissions::TD_BUS_SOCKET_PATH),
                crate::permissions::TD_BROKER_UID,
                "session bus",
            )?,
            runtime_root,
        )
    };
    let pulse = if pulse_requested {
        let (runtime, socket, identity, what) = if config.host_mode {
            (
                runtime_root.join("pulse"),
                runtime_root.join("pulse/native"),
                outside_identity,
                "host PulseAudio authority",
            )
        } else {
            (
                PathBuf::from(crate::permissions::TD_AUDIO_RUNTIME_PATH),
                PathBuf::from(crate::permissions::TD_AUDIO_SOCKET_PATH),
                (
                    crate::permissions::TD_AUDIO_UID,
                    crate::permissions::TD_AUDIO_GID,
                ),
                "td-audio authority",
            )
        };
        require_owned_directory(&runtime, identity, false)?;
        let runtime = fs::canonicalize(&runtime)
            .map_err(|error| invalid(format!("{what} runtime {}: {error}", runtime.display())))?;
        require_owned_directory(&runtime, identity, false)?;
        if !config.host_mode {
            require_exact_mode(&runtime, 0o755, "td-audio runtime")?;
        }
        let socket = resolved_socket(&socket, identity.0, what)?;
        if !config.host_mode {
            require_exact_mode(&socket, crate::permissions::TD_AUDIO_SOCKET_MODE, what)?;
        }
        if socket.parent() != Some(runtime.as_path()) {
            return Err(invalid(format!(
                "{what} socket does not belong to its validated runtime directory"
            )));
        }
        if socket == wayland_socket || socket == bus_socket {
            return Err(invalid(format!(
                "{what} resolves to another session authority socket"
            )));
        }
        Some((runtime, socket))
    } else {
        None
    };
    let (pulse_runtime, pulse_socket) = match pulse {
        Some((runtime, socket)) => (Some(runtime), Some(socket)),
        None => (None, None),
    };
    // Resolved as Pulse is: the directory validated and canonicalized, the
    // socket under it, and its liveness proved in stage 1 before any
    // namespace exists, so a jail that asked for the service never launches
    // without it. The directory is what the jail binds; the socket is what
    // stage 1 proves. Last of the session sockets, so it is compared with
    // all three. Host mode resolves it under the validated runtime root,
    // which is the same join.
    let fetch = if fetch_requested {
        let what = if config.host_mode {
            "host td-fetch authority"
        } else {
            "td-fetch authority"
        };
        let runtime = runtime_root.join(FETCH_RUNTIME_NAME);
        require_owned_directory(&runtime, outside_identity, true)
            .map_err(|error| invalid(format!("{what} runtime {}: {error}", runtime.display())))?;
        let runtime = fs::canonicalize(&runtime)
            .map_err(|error| invalid(format!("{what} runtime {}: {error}", runtime.display())))?;
        require_owned_directory(&runtime, outside_identity, true)
            .map_err(|error| invalid(format!("{what} runtime {}: {error}", runtime.display())))?;
        let socket = resolved_socket(&runtime.join(FETCH_SOCKET_FILE), outside_identity.0, what)?;
        // Mode 0600 is the whole of the service's authentication
        // (applications/updates.md#td-mail-and-td-news), checked here as Pulse's mode is, and
        // required again by the readback.
        require_exact_mode(&socket, 0o600, what)?;
        if socket.parent() != Some(runtime.as_path()) {
            return Err(invalid(format!(
                "{what} socket does not belong to its validated runtime directory"
            )));
        }
        if socket == wayland_socket
            || socket == bus_socket
            || pulse_socket.as_deref() == Some(socket.as_path())
        {
            return Err(invalid(format!(
                "{what} resolves to another session authority socket"
            )));
        }
        if pulse_runtime.as_deref() == Some(runtime.as_path()) {
            return Err(invalid(format!(
                "{what} runtime is another session authority's runtime"
            )));
        }
        Some((runtime, socket))
    } else {
        None
    };
    let (fetch_runtime, fetch_socket) = match fetch {
        Some((runtime, socket)) => (Some(runtime), Some(socket)),
        None => (None, None),
    };
    // Unconditional, like the mount it feeds: applications/jail.md's mount plan,
    // step 12, binds the bus ALWAYS, because the BROKER is the policy. A jail
    // that omitted it when a manifest asked for no bus would put that decision
    // in the component with no policy language and take it away from the one
    // that will have it.
    //
    // The broker has it: a per-caller filter keyed on the instance this jail
    // registers, authenticated reply ownership, well-known names whose grant
    // comes from the list below, match rules, admission keyed on the
    // registered instance, no host pid for a jailed caller, and a descriptor
    // budget charged per admission key. Applications ship beside Firefox —
    // mail and news (applications/updates.md#td-mail-and-td-news); what no
    // oracle yet drives is a message routed between two applications' peers,
    // and applications/bus.md says so.
    let state = prepare_state(
        name,
        outside_identity,
        config.real_home.as_deref(),
        &runtime_root,
    )?;
    let filesystems = resolve_filesystem_grants(
        admission,
        &spec.permissions,
        &state,
        &package_files,
        &runtime_files,
        &wayland_socket,
        &bus_socket,
        &runtime_root.join(FETCH_RUNTIME_NAME),
    )?;
    let resources =
        ResolvedResourceLimits::for_launch(spec.permissions.resources(), config.host_mode)?;
    let isolate_network = !spec.permissions.network();
    let resolv_conf = if isolate_network {
        None
    } else {
        resolve_optional_file(
            &config.resolv_conf,
            "application resolver configuration",
            MAX_RESOLV_CONF_BYTES,
        )?
    };
    let firefox_cmdline = if name == FIREFOX_NAME {
        Some(read_bounded(PROC_CMDLINE_PATH, MAX_PROC_CMDLINE_BYTES)?)
    } else {
        None
    };
    let firefox_autotest_policy = resolve_firefox_autotest_policy_at(
        name,
        firefox_cmdline
            .as_deref()
            .is_some_and(|cmdline| cmdline_has_exact_token(cmdline, AUTOTEST_CMDLINE_TOKEN)),
        Path::new(FIREFOX_AUTOTEST_POLICY_PATH),
        Path::new(FIREFOX_AUTOTEST_CA_PATH),
    )?;
    let firefox_seccomp_probe = if config.host_mode {
        None
    } else {
        resolve_firefox_seccomp_probe_at(
            name,
            firefox_cmdline.as_deref().is_some_and(firefox_audit_boot),
            Path::new(FIREFOX_SECCOMP_PROBE_SOURCE),
        )?
    };
    let timezone = resolve_timezone(config.timezone.as_deref(), &runtime_files)?;
    let application_filter = application_filter(
        name,
        &spec.runtime,
        spec.flathub.is_some(),
        config.host_mode,
    );

    Ok(LaunchPlan {
        name: name.to_string(),
        web_render: !config.host_mode && spec.web_render(),
        render_probe,
        package_files,
        runtime_files,
        gl,
        ca_bundle: config.ca_bundle,
        resolv_conf,
        timezone,
        firefox_autotest_policy,
        firefox_seccomp_probe,
        application_filter,
        state,
        wayland_socket,
        bus_socket,
        fetch_runtime,
        fetch_socket,
        pulse_runtime,
        pulse_socket,
        filesystems,
        // Built HERE rather than bound above it. A reviewer defeated the
        // source pin on this rule by shadowing the binding — compute the
        // grant, then `let owned_names = Vec::new();` — which kept every
        // pinned substring and gave every launch an empty own-set. A field
        // initialised in place has no binding to shadow.
        owned_names: granted_bus_names(&spec.permissions),
        resources,
        entry: spec.entry,
        environment,
        loader_library_path: spec.loader_library_path,
        runtime_aliases: spec.runtime_aliases,
        arguments,
        terminal,
        terminfo,
        outside_uid: outside_identity.0,
        outside_gid: outside_identity.1,
        inside_uid: inside_identity.0,
        inside_gid: inside_identity.1,
        isolate_network,
        enforce_cgroup: config.enforce_cgroup,
        host_mode: config.host_mode,
        generation,
    })
}

struct ResolvedTrees {
    package_files: PathBuf,
    runtime_files: PathBuf,
    generation: Vec<File>,
    gl: Option<crate::flathub::HeldGl>,
}

/// The application and runtime trees: both from `/td/store`, or, for a spec
/// naming Flathub refs, the application's from the account's cache and the
/// runtime's from the runtime store, each held (applications/updates.md#flathub-applications).
fn resolve_trees(
    name: &str,
    package: &Path,
    spec: &ParsedSpec,
    config: &ProductConfig,
    uid: u32,
    driver: Option<flathub_app::GlExtension>,
) -> io::Result<ResolvedTrees> {
    let Some(source) = spec.flathub else {
        if driver.is_some() {
            return Err(invalid("only a Flathub application can use the GL driver"));
        }
        let package_files = canonical_child_directory(package, "files", "application files")?;
        let runtime = physical_store_directory(
            &config.package_root,
            Path::new(&spec.runtime),
            "application runtime",
        )?;
        let runtime_files =
            canonical_child_directory(&runtime, "files", "application runtime files")?;
        return Ok(ResolvedTrees {
            package_files,
            runtime_files,
            generation: Vec::new(),
            gl: None,
        });
    };
    if config.host_mode {
        return Err(invalid("host mode resolves no Flathub cache"));
    }
    let home = config
        .real_home
        .as_deref()
        .ok_or_else(|| invalid("a Flathub application needs its account's home"))?;
    let generation = crate::flathub::hold_generation(source, home, uid)?;
    let selection = &generation.selection;
    if selection.name != name
        || selection.runtime.exact_ref != source.runtime.exact_ref
        || selection.application.exact_ref != source.application
    {
        return Err(invalid(format!(
            "the cache's selection does not serve {name}'s declaration"
        )));
    }
    let package_files =
        crate::flathub::tree(&generation.cache, &selection.application.commit, uid)?;
    let runtime = &generation.runtime;
    let runtime_files = crate::flathub::tree(
        &runtime.store,
        &runtime.selection.runtime.commit,
        flathub_app::RUNTIME_UID,
    )?;
    let gl = match driver {
        None => None,
        Some(driver)
            if Some(source) == flathub_app::flathub_source("firefox")
                && flathub_app::gl_extension(source.runtime) == Some(driver) =>
        {
            // Once credentials include the render group, fallback would
            // keep it. Refuse a lost lease and recheck on the next launch.
            Some(crate::flathub::hold_gl(driver, runtime)?)
        }
        Some(_) => return Err(invalid("GL driver has no profile for this application")),
    };
    Ok(ResolvedTrees {
        package_files,
        runtime_files,
        generation: generation.holds(),
        gl,
    })
}

/// Change the authenticated software environment only after holding the
/// driver. No key from the host environment is consulted.
fn apply_gl_profile(
    admission: &impl crate::allocation::Reservations,
    environment: &mut Vec<(OsString, OsString)>,
    loader: &mut Option<String>,
) -> io::Result<()> {
    if loader.as_deref() != Some(FIREFOX_LIBRARY_PATH)
        || !environment
            .iter()
            .any(|(key, value)| key == "LIBGL_ALWAYS_SOFTWARE" && value == "1")
    {
        return Err(invalid("unexpected Firefox software profile"));
    }
    let (_, value) = environment
        .iter_mut()
        .find(|(key, value)| key == "LD_LIBRARY_PATH" && value == FIREFOX_LIBRARY_PATH)
        .ok_or_else(|| invalid("missing Firefox library path"))?;
    let path = flathub_app::FIREFOX_GL_LIBRARY_PATH;
    let copy_path =
        || crate::allocation::string_in(admission, path).map_err(|_| io::ErrorKind::OutOfMemory);
    let expected = copy_path()?;
    *value = copy_path()?.into();
    *loader = Some(expected);
    environment.retain(|(key, _)| key != "LIBGL_ALWAYS_SOFTWARE");
    Ok(())
}

/// Display ownership is separate from the assigned application's runtime.
fn stock_session(owner: u32, name: &str) -> io::Result<(&'static Path, u32, PathBuf)> {
    let policy = crate::app_policy::load().map_err(invalid)?;
    application_session(owner, name, &policy)
}

fn application_session(
    owner: u32,
    name: &str,
    policy: &crate::app_policy::Policy,
) -> io::Result<(&'static Path, u32, PathBuf)> {
    application_account(owner, name, policy)?;
    Ok((
        Path::new(crate::permissions::TD_WAYLAND_SOCKET_PATH),
        crate::permissions::TD_COMPOSITOR_UID,
        PathBuf::from(format!("/run/user/{owner}")),
    ))
}

/// The names an application's permission file says it may OWN.
///
/// `see` and `talk` cannot reach this from a real launch: `parse_spec`
/// refuses a spec that carries either, so on that path this narrows a set the
/// grader has already emptied. It is a filter and not a bare `map` anyway,
/// because the day `see` lands is the day a `map` would start telling the
/// broker to grant OWNERSHIP of a name the file only said `see` about — and
/// it is a named function so that rule can be exercised directly rather than
/// only through a spec no grader will admit.
fn granted_bus_names(permissions: &PermissionPolicy) -> Vec<String> {
    permissions
        .session_bus()
        .filter(|(_, access)| *access == BusAccess::Own)
        .map(|(name, _)| name.to_string())
        .collect()
}

pub(crate) fn resolve_resource_limits(name: &str) -> io::Result<ResolvedResourceLimits> {
    let config = target_config()?;
    let (_, spec) = read_application_spec(name, &config)?;
    ResolvedResourceLimits::from_policy(spec.permissions.resources())
}

fn target_config() -> io::Result<ProductConfig> {
    let text = read_bounded(CONFIG_PATH, MAX_CONFIG_BYTES)?;
    if text != CONFIG {
        return Err(invalid(
            "application configuration is not the compiled product configuration",
        ));
    }
    let ca_bundle = resolve_product_ca_bundle(Path::new(CA_BUNDLE_PATH))?;
    Ok(ProductConfig {
        package_root: PathBuf::from(PACKAGE_ROOT),
        registry: PathBuf::from(REGISTRY_PATH),
        ca_bundle,
        resolv_conf: PathBuf::from(RESOLV_CONF_PATH),
        timezone: Some(PathBuf::from(TIMEZONE_PATH)),
        terminfo: Some(PathBuf::from(TERMINFO_PATH)),
        real_home: None,
        runtime_root: None,
        enforce_cgroup: true,
        host_mode: false,
    })
}

fn host_config(path: &Path, identity: (u32, u32)) -> io::Result<ProductConfig> {
    match fs::symlink_metadata(CONFIG_PATH) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "host mode is unavailable when the product application configuration is installed",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("inspect product application configuration: {error}"),
            ));
        }
    }
    validate_absolute_config_path(path, "host configuration")?;
    require_regular(path, "host configuration")?;
    let canonical_config = fs::canonicalize(path)?;
    if canonical_config != path {
        return Err(invalid(format!(
            "host configuration {} is not a direct regular file",
            path.display()
        )));
    }
    let text = read_bounded_path(path, MAX_CONFIG_BYTES)?;
    validate_text("host configuration", &text, MAX_CONFIG_BYTES)?;
    let mut lines = text.lines();
    let format = prefixed_line(&mut lines, FORMAT_PREFIX, "host configuration format")?;
    if format != "2" {
        return Err(invalid("host configuration requires format=2"));
    }
    let package_root = PathBuf::from(prefixed_line(
        &mut lines,
        PACKAGE_ROOT_PREFIX,
        "host package root",
    )?);
    let state_root = PathBuf::from(prefixed_line(
        &mut lines,
        STATE_ROOT_PREFIX,
        "host state root",
    )?);
    let registry = PathBuf::from(prefixed_line(
        &mut lines,
        REGISTRY_PREFIX,
        "host application registry",
    )?);
    let launcher_table = PathBuf::from(prefixed_line(
        &mut lines,
        LAUNCHER_TABLE_PREFIX,
        "host launcher table",
    )?);
    let ca_bundle = PathBuf::from(prefixed_line(
        &mut lines,
        CA_BUNDLE_PREFIX,
        "host CA bundle",
    )?);
    let resolv_conf = PathBuf::from(prefixed_line(
        &mut lines,
        RESOLV_CONF_PREFIX,
        "host resolver configuration",
    )?);
    let cgroup_root = prefixed_line(&mut lines, CGROUP_ROOT_PREFIX, "host cgroup root")?;
    if lines.next().is_some() {
        return Err(invalid("host configuration has trailing rows"));
    }
    if cgroup_root != HOST_CGROUP_ROOT {
        return Err(invalid(
            "host configuration cgroup-root must be `none' until a delegated host hierarchy is implemented",
        ));
    }

    validate_absolute_config_path(&package_root, "host package root")?;
    let canonical_package_root = canonical_directory(&package_root, "host package root")?;
    if canonical_package_root != package_root {
        return Err(invalid("host package root is not a direct directory"));
    }
    for (candidate, label) in [
        (&registry, "host application registry"),
        (&launcher_table, "host launcher table"),
    ] {
        validate_absolute_config_path(candidate, label)?;
        require_regular(candidate, label)?;
        if fs::canonicalize(candidate)? != *candidate {
            return Err(invalid(format!("{label} is not a direct regular file")));
        }
    }
    validate_absolute_config_path(&ca_bundle, "host CA bundle")?;
    let ca_bundle = resolve_direct_file(&ca_bundle, "host CA bundle", MAX_CA_BUNDLE_BYTES)?;
    validate_absolute_config_path(&resolv_conf, "host resolver configuration")?;
    validate_absolute_config_path(&state_root, "host state root")?;
    let real_home = state_root
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .filter(|home| !home.as_os_str().is_empty())
        .ok_or_else(|| invalid("host state root must end in /.td/app"))?;
    if real_home.join(STATE_ROOT) != state_root {
        return Err(invalid("host state root must end in /.td/app"));
    }
    let canonical_home = canonical_directory(&real_home, "host real home")?;
    if canonical_home != real_home {
        return Err(invalid("host real home is not a direct directory"));
    }
    require_owned_directory(&real_home, identity, false)?;

    let runtime_root = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| invalid("host mode requires XDG_RUNTIME_DIR"))?;
    validate_absolute_config_path(&runtime_root, "host runtime directory")?;
    require_owned_directory(&runtime_root, identity, true)?;
    let canonical_runtime = fs::canonicalize(&runtime_root)?;
    if canonical_runtime != runtime_root {
        return Err(invalid("host runtime directory is not a direct directory"));
    }

    Ok(ProductConfig {
        package_root,
        registry,
        ca_bundle,
        resolv_conf,
        timezone: None,
        terminfo: None,
        real_home: Some(real_home),
        runtime_root: Some(runtime_root),
        enforce_cgroup: false,
        host_mode: true,
    })
}

fn validate_absolute_config_path(path: &Path, label: &str) -> io::Result<()> {
    let raw = path.as_os_str().as_bytes();
    if raw.len() > 4096
        || !path.is_absolute()
        || path == Path::new("/")
        || raw.last() == Some(&b'/')
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(invalid(format!(
            "{label} {} is not a bounded canonical absolute path",
            path.display()
        )));
    }
    Ok(())
}

fn read_application_spec(name: &str, config: &ProductConfig) -> io::Result<(PathBuf, ParsedSpec)> {
    validate_application_name(name)?;
    let registry_text = read_bounded_path(&config.registry, MAX_APPLICATION_TABLE_BYTES)?;
    let logical_package = registry_entry(&registry_text, name)?
        .ok_or_else(|| invalid(format!("application {name:?} is not installed")))?;
    let package = physical_store_directory(
        &config.package_root,
        &logical_package,
        "application package",
    )?;
    // Installation authenticated the manifest; launch pins its immutable
    // package-layout slot without interpreting recipe metadata again.
    require_regular(&package.join("manifest"), "application manifest")?;

    let spec_path = package.join("spec");
    require_regular(&spec_path, "application spec")?;
    let spec_text = read_bounded_path(&spec_path, MAX_APPLICATION_SPEC_BYTES)?;
    let spec = parse_spec(&spec_text)?;
    if spec.name != name {
        return Err(invalid(format!(
            "application spec names {:?}, but argv[0] selected {name:?}",
            spec.name
        )));
    }
    Ok((package, spec))
}

pub(crate) fn collect_arguments<I>(
    admission: &impl crate::allocation::Reservations,
    arguments: I,
) -> io::Result<Vec<OsString>>
where
    I: Iterator<Item = OsString>,
{
    let mut out = Vec::new();
    let mut bytes = 0usize;
    for argument in arguments {
        if out.len() >= MAX_APPLICATION_ARGUMENTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "application invocation exceeds 256 arguments",
            ));
        }
        let raw = argument.as_bytes();
        if raw.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "application argument contains NUL",
            ));
        }
        bytes = bytes
            .checked_add(raw.len())
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "application argument size overflow",
                )
            })?;
        if bytes > MAX_APPLICATION_ARGUMENT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "application arguments exceed 65536 bytes",
            ));
        }
        crate::allocation::push_in(admission, &mut out, argument)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    Ok(out)
}

pub(crate) fn validate_environment_list(
    environment: &[(OsString, OsString)],
    uid: u32,
    loader_library_path: Option<&str>,
    pulse_requested: bool,
    terminal: bool,
) -> io::Result<()> {
    validate_stage2_loader_library_path(loader_library_path)?;
    if loader_library_path == Some(flathub_app::FIREFOX_GL_LIBRARY_PATH)
        && environment
            .iter()
            .any(|(key, _)| key == "LIBGL_ALWAYS_SOFTWARE")
    {
        return Err(invalid("GL profile carries a software override"));
    }
    // The grant's two derived entries sit outside the compiled spec's
    // ceilings, so a spec the compiler admitted is never refused here for
    // the launcher's own additions.
    let (max_entries, max_bytes) = if terminal {
        (
            MAX_ENVIRONMENT_ENTRIES + TERMINAL_ENVIRONMENT_ENTRIES,
            MAX_APPLICATION_SPEC_BYTES + TERMINAL_ENVIRONMENT_BYTES,
        )
    } else {
        (MAX_ENVIRONMENT_ENTRIES, MAX_APPLICATION_SPEC_BYTES)
    };
    if environment.len() > max_entries {
        return Err(invalid(format!(
            "application environment exceeds {max_entries} entries"
        )));
    }
    let mut bytes = 0usize;
    let mut previous = None;
    for (key, value) in environment {
        let key = key
            .to_str()
            .ok_or_else(|| invalid("application environment name is not UTF-8"))?;
        let value = value
            .to_str()
            .ok_or_else(|| invalid("application environment value is not UTF-8"))?;
        validate_environment_entry(key, value)?;
        if previous.is_some_and(|prior: &str| prior >= key) {
            return Err(invalid("application environment is not strictly sorted"));
        }
        bytes = bytes
            .checked_add(key.len())
            .and_then(|size| size.checked_add(value.len()))
            .and_then(|size| size.checked_add(2))
            .ok_or_else(|| invalid("application environment size overflow"))?;
        if bytes > max_bytes {
            return Err(invalid(format!(
                "application environment exceeds {max_bytes} bytes"
            )));
        }
        previous = Some(key);
    }

    for (key, expected) in [
        // The engine has compiled this into every spec since the application
        // tier existed; nothing enforced it, so a spec could name a bus this
        // jail does not mount, or mount one the app is told nothing about.
        // Both halves are now the same fact checked in one place.
        (
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path=/run/user/{uid}/bus"),
        ),
        ("HOME", "/home/td".to_string()),
        ("WAYLAND_DISPLAY", "wayland-0".to_string()),
        ("XDG_RUNTIME_DIR", format!("/run/user/{uid}")),
    ] {
        let mut actual = None;
        for (candidate, value) in environment {
            if candidate == key {
                actual = Some(value.to_string_lossy().into_owned());
                break;
            }
        }
        if actual.as_deref() != Some(expected.as_str()) {
            return Err(invalid(format!(
                "application environment {key} is {actual:?}, expected {expected:?}"
            )));
        }
    }
    if !environment
        .iter()
        .any(|(key, value)| key == "FLATPAK_ID" && !value.is_empty())
    {
        return Err(invalid("application environment lacks FLATPAK_ID"));
    }
    if terminal {
        let term = environment
            .iter()
            .find_map(|(key, value)| (key == "TERM").then(|| value.to_string_lossy().into_owned()));
        if !term.as_deref().is_some_and(valid_terminal_name) {
            return Err(invalid(format!(
                "application environment TERM is {term:?}, expected the terminal grant's name"
            )));
        }
        let terminfo = environment.iter().find_map(|(key, value)| {
            (key == "TERMINFO").then(|| value.to_string_lossy().into_owned())
        });
        if terminfo.as_deref() != Some(APPLICATION_TERMINFO_PATH) {
            return Err(invalid(format!(
                "application environment TERMINFO is {terminfo:?}, expected {APPLICATION_TERMINFO_PATH:?}"
            )));
        }
    }
    let actual_loader_library_path = environment.iter().find_map(|(key, value)| {
        (key == "LD_LIBRARY_PATH").then(|| value.to_string_lossy().into_owned())
    });
    if actual_loader_library_path.as_deref() != loader_library_path {
        return Err(invalid(format!(
            "application environment LD_LIBRARY_PATH is {actual_loader_library_path:?}, expected {loader_library_path:?}"
        )));
    }
    let pulse_server = environment.iter().find_map(|(key, value)| {
        (key == "PULSE_SERVER").then(|| value.to_string_lossy().into_owned())
    });
    let pulse_config = environment.iter().find_map(|(key, value)| {
        (key == "PULSE_CLIENTCONFIG").then(|| value.to_string_lossy().into_owned())
    });
    let expected_pulse = pulse_requested.then_some(crate::permissions::APPLICATION_PULSE_SERVER);
    let expected_config =
        pulse_requested.then_some(crate::permissions::APPLICATION_PULSE_CONFIG_PATH);
    if pulse_server.as_deref() != expected_pulse || pulse_config.as_deref() != expected_config {
        return Err(invalid(format!(
            "application Pulse environment is server {pulse_server:?}, config {pulse_config:?}; expected {expected_pulse:?}, {expected_config:?}"
        )));
    }
    Ok(())
}

/// Stage 2's working directory: a path inside the jail, not a traversal.
///
/// Stage 1 derives it from a grant it already resolved, so the authority is
/// the grant and this is a structural readback of the word — the same shape
/// a grant target must have, since that is what it is built from. Stage 2
/// still requires the directory to be present before it starts anything
/// there, so a path that passes here is a request and not a promise.
pub(crate) fn validate_stage2_working_directory(path: &Path) -> io::Result<()> {
    validate_filesystem_target(path)
        .map_err(|_| invalid("stage-2 working directory is not a bounded canonical path"))
}

pub(crate) fn validate_stage2_loader_library_path(value: Option<&str>) -> io::Result<()> {
    if matches!(
        value,
        None | Some(FIREFOX_LIBRARY_PATH | flathub_app::FIREFOX_GL_LIBRARY_PATH)
    ) {
        return Ok(());
    }
    Err(invalid(
        "stage-2 loader library path is not a reviewed target policy",
    ))
}

struct ParsedSpec {
    name: String,
    /// The declaration whose Flathub refs the spec names, if it does.
    flathub: Option<FlathubSource>,
    runtime: String,
    entry: String,
    environment: BTreeMap<String, String>,
    loader_library_path: Option<String>,
    runtime_aliases: bool,
    permissions: PermissionPolicy,
}

impl ParsedSpec {
    fn web_render(&self) -> bool {
        self.flathub.is_none()
            && self.permissions.web_render(
                &self.name,
                &self.entry,
                runtime_output_name(&self.runtime).ok(),
            )
    }
}

fn parse_spec(text: &str) -> io::Result<ParsedSpec> {
    validate_text("application spec", text, MAX_APPLICATION_SPEC_BYTES)?;
    let mut lines = text.lines().peekable();
    require_line(&mut lines, SPEC_FORMAT, "application spec format")?;
    let name = prefixed_line(&mut lines, NAME_PREFIX, "application name")?;
    validate_application_name(&name)?;
    let source = if lines
        .peek()
        .is_some_and(|line| line.starts_with(SOURCE_PREFIX))
    {
        Some(prefixed_line(
            &mut lines,
            SOURCE_PREFIX,
            "application source",
        )?)
    } else {
        None
    };
    let runtime = prefixed_line(&mut lines, RUNTIME_PREFIX, "application runtime")?;
    let flathub = flathub_app::spec_source(&name, source.as_deref(), &runtime)
        .map_err(|error| invalid(format!("application spec: {error}")))?;
    if flathub.is_none() {
        require_store_child(Path::new(&runtime), "application runtime")?;
    }
    let entry = prefixed_line(&mut lines, ENTRY_PREFIX, "application entry")?;
    validate_entry(&entry)?;
    // td-app validated the declared entry; launch no other.
    if flathub.is_some_and(|declared| declared.entry != entry) {
        return Err(invalid(format!(
            "application spec entry {entry:?} is not its Flathub declaration's"
        )));
    }
    require_line(&mut lines, "", "application spec section separator")?;
    require_line(
        &mut lines,
        ENVIRONMENT_SECTION,
        "application environment section",
    )?;

    let mut environment = BTreeMap::new();
    let mut previous = None;
    loop {
        let line = lines
            .next()
            .ok_or_else(|| invalid("application spec lacks its Wayland policy"))?;
        if line.is_empty() {
            break;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("application environment row has no `='"))?;
        validate_environment_entry(key, value)?;
        if previous.as_deref().is_some_and(|prior| prior >= key) {
            return Err(invalid("application environment is not strictly sorted"));
        }
        if environment.len() >= MAX_ENVIRONMENT_ENTRIES {
            return Err(invalid(format!(
                "application environment exceeds {MAX_ENVIRONMENT_ENTRIES} entries"
            )));
        }
        previous = Some(key.to_string());
        environment.insert(key.to_string(), value.to_string());
    }
    let mut permission_text = String::new();
    let mut permission_format = EmbeddedFormat::default();
    let mut permission_section = None;
    // Each line after a LF, so the text opens with the blank line that
    // separates the root `format` line from the first section.
    for line in lines {
        permission_text.push('\n');
        if line.starts_with('[') {
            permission_section = Some(line);
        } else if permission_section == Some("[Resources]") {
            if let Some((key, value)) = line.split_once('=') {
                permission_format.observe_resource(key, value);
            }
        }
        permission_text.push_str(line);
    }
    permission_text.push('\n');
    permission_text.insert_str(0, permission_format.line());
    let permissions = PermissionPolicy::parse(&permission_text)
        .map_err(|error| invalid(format!("application spec permissions: {error}")))?;
    if permissions.to_keyfile() != permission_text {
        return Err(invalid("application spec permissions are not canonical"));
    }
    if permissions.dri()
        && !(flathub.is_none()
            && permissions.web_render(&name, &entry, runtime_output_name(&runtime).ok()))
        && (flathub.and_then(FlathubSource::driver).is_none()
            || environment.get("LIBGL_ALWAYS_SOFTWARE").map(String::as_str) != Some("1"))
    {
        return Err(invalid(
            "devices=dri requires the static td-web or Flathub Firefox profile",
        ));
    }
    if let Some(unhonoured) = permissions.unhonoured_request() {
        return Err(invalid(format!(
            "application requests {unhonoured}, which this td-jail rung does \
             not implement"
        )));
    }
    // Static rules only: a share resolves against this machine at launch.
    complete_resources(permissions.resources())?;
    let runtime_aliases = dynamic_runtime(&runtime, flathub)?;
    let loader_library_path =
        reviewed_loader_library_path(&name, &runtime, flathub)?.map(str::to_string);
    if environment.get("LD_LIBRARY_PATH").map(String::as_str) != loader_library_path.as_deref() {
        return Err(invalid(
            "application spec does not carry its exact reviewed loader path",
        ));
    }
    Ok(ParsedSpec {
        name,
        flathub,
        runtime,
        entry,
        environment,
        loader_library_path,
        runtime_aliases,
        permissions,
    })
}

/// The runtime's canonical store output name, from the `/td/store` path the
/// spec names.
fn runtime_output_name(runtime: &str) -> io::Result<&str> {
    const STORE_HASH_ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

    let basename = runtime
        .strip_prefix("/td/store/")
        .ok_or_else(|| invalid("application runtime is not below /td/store"))?;
    let digest = basename
        .as_bytes()
        .get(..32)
        .ok_or_else(|| invalid("application runtime has no 32-character store digest"))?;
    if !digest.iter().all(|byte| STORE_HASH_ALPHABET.contains(byte))
        || basename.as_bytes().get(32) != Some(&b'-')
    {
        return Err(invalid(
            "application runtime has a malformed store basename",
        ));
    }
    basename
        .get(33..)
        .filter(|name| !name.is_empty() && !name.contains('/') && !matches!(*name, "." | ".."))
        .ok_or_else(|| invalid("application runtime has no canonical store output name"))
}

/// Whether the runtime supplies the entry's loader: the reviewed dynamic
/// platform, at its exact name or a versioned successor. Every entry on it
/// finds its interpreter through the `/lib64` alias into `/usr`, whether or
/// not the package carries a library path of its own, and a static
/// empty-runtime application has no loader to alias. A Flathub runtime ref
/// answers through the policy its declaration names.
fn dynamic_runtime(runtime: &str, flathub: Option<FlathubSource>) -> io::Result<bool> {
    let output = match flathub {
        Some(source) => source.runtime.name,
        None => runtime_output_name(runtime)?,
    };
    Ok(output == DYNAMIC_RUNTIME
        || output
            .strip_prefix(DYNAMIC_RUNTIME)
            .is_some_and(|suffix| suffix.starts_with('-')))
}

/// A narrower program for the three td-owned static applications, whose
/// realized binaries its list was read from. Host mode runs whatever the host
/// built, against the host's libc, so it keeps the standard program, and so
/// does a package of any of those names on any other runtime.
fn application_filter(
    name: &str,
    runtime: &str,
    flathub: bool,
    host_mode: bool,
) -> ApplicationFilter {
    if host_mode || flathub || runtime_output_name(runtime).ok() != Some(STATIC_RUNTIME) {
        return ApplicationFilter::Standard;
    }
    match name {
        MAIL_NAME => ApplicationFilter::Mail,
        NEWS_NAME => ApplicationFilter::News,
        WEB_NAME => ApplicationFilter::Web,
        _ => ApplicationFilter::Standard,
    }
}

fn reviewed_loader_library_path(
    name: &str,
    runtime: &str,
    flathub: Option<FlathubSource>,
) -> io::Result<Option<&'static str>> {
    Ok(match (name, dynamic_runtime(runtime, flathub)?) {
        ("firefox", true) => Some(FIREFOX_LIBRARY_PATH),
        _ => None,
    })
}

#[derive(Clone, Debug)]
struct ResolvedFilesystemPermission {
    location: String,
    source: PathBuf,
    target: PathBuf,
    access: FilesystemAccess,
    create: bool,
    implicit_xdg_create: bool,
}

#[derive(Clone, Debug)]
struct CandidateFilesystemPermission {
    location: String,
    requested_source: PathBuf,
    source: PathBuf,
    target: PathBuf,
    access: FilesystemAccess,
    create: bool,
    implicit_xdg_create: bool,
    mount_identities: BTreeSet<MountIdentity>,
    source_kind: Option<FilesystemSourceKind>,
    file_identity: Option<(u64, u64)>,
}

fn resolve_filesystem_grants(
    admission: &impl crate::allocation::Reservations,
    permissions: &PermissionPolicy,
    state: &StatePlan,
    package_files: &Path,
    runtime_files: &Path,
    wayland_socket: &Path,
    bus_socket: &Path,
    fetch_runtime: &Path,
) -> io::Result<Vec<FilesystemGrant>> {
    resolve_filesystem_grants_with_boundary(permissions, state, |mountinfo| {
        GrantBoundary::new(
            admission,
            mountinfo,
            state,
            package_files,
            runtime_files,
            wayland_socket,
            bus_socket,
            fetch_runtime,
        )
    })
}

fn resolve_filesystem_grants_with_boundary<F>(
    permissions: &PermissionPolicy,
    state: &StatePlan,
    boundary_for: F,
) -> io::Result<Vec<FilesystemGrant>>
where
    F: Fn(&str) -> io::Result<GrantBoundary>,
{
    let mut resolved = Vec::new();
    for (location, permission) in permissions.filesystems() {
        let (source, target, implicit_xdg_create) =
            filesystem_location(location, &state.real_home)?;
        validate_filesystem_target(&target)?;
        resolved.push(ResolvedFilesystemPermission {
            location: location.to_string(),
            source,
            target,
            access: permission.access(),
            create: permission.create(),
            implicit_xdg_create,
        });
    }
    if resolved.len() > MAX_FILESYSTEM_ENTRIES {
        return Err(invalid(format!(
            "application spec exceeds {MAX_FILESYSTEM_ENTRIES} filesystem permissions"
        )));
    }

    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    let boundary = boundary_for(&mountinfo)?;
    let mut candidates = Vec::new();
    for permission in resolved {
        let source = canonical_candidate(&permission.source)?;
        let mount_identities = mount_tree_identities(&mountinfo, &source)?;
        if permission.access != FilesystemAccess::Deny {
            require_grant_target(&permission.target)?;
            boundary.require_source(&source, &mount_identities)?;
        }
        let source_metadata = preflight_filesystem_source(
            &source,
            permission.access,
            permission.create || permission.implicit_xdg_create,
        )?;
        candidates.push(CandidateFilesystemPermission {
            location: permission.location,
            requested_source: permission.source,
            source,
            target: permission.target,
            access: permission.access,
            create: permission.create,
            implicit_xdg_create: permission.implicit_xdg_create,
            mount_identities,
            source_kind: source_metadata.map(|metadata| metadata.source_kind),
            file_identity: source_metadata.and_then(|metadata| metadata.file_identity()),
        });
    }
    let denied = candidates
        .iter()
        .filter(|permission| permission.access == FilesystemAccess::Deny)
        .cloned()
        .collect::<Vec<_>>();
    let mut admitted: Vec<CandidateFilesystemPermission> = Vec::new();
    for candidate in candidates
        .into_iter()
        .filter(|permission| permission.access != FilesystemAccess::Deny)
    {
        if denied
            .iter()
            .any(|denied| filesystem_permissions_overlap(&candidate, denied))
        {
            continue;
        }
        let mut merged = false;
        for grant in &mut admitted {
            if grant.source == candidate.source && grant.target == candidate.target {
                if candidate.access == FilesystemAccess::ReadOnly {
                    grant.access = FilesystemAccess::ReadOnly;
                }
                grant.create |= candidate.create;
                grant.implicit_xdg_create |= candidate.implicit_xdg_create;
                merged = true;
                break;
            }
            if filesystem_permissions_overlap(grant, &candidate) {
                return Err(invalid(format!(
                    "filesystem permission {:?} aliases or overlaps another admitted grant",
                    candidate.location
                )));
            }
        }
        if !merged {
            admitted.push(candidate);
        }
    }

    for candidate in &admitted {
        if candidate.source_kind.is_none() && !(candidate.create || candidate.implicit_xdg_create) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "preflight filesystem permission source {} does not exist",
                    candidate.source.display()
                ),
            ));
        }
        if candidate.source_kind == Some(FilesystemSourceKind::File) {
            let metadata = fs::symlink_metadata(&candidate.source)?;
            require_filesystem_source_metadata(&candidate.source, &metadata, false, true)?;
        }
    }
    for candidate in &admitted {
        if candidate.create || candidate.implicit_xdg_create {
            ensure_grant_directory(&state.real_home, &candidate.requested_source)?;
        }
    }
    let post_mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    let post_boundary = boundary_for(&post_mountinfo)?;
    let mut post_denied = Vec::new();
    for mut denied in denied {
        denied.source = canonical_candidate(&denied.requested_source)?;
        denied.mount_identities = mount_tree_identities(&post_mountinfo, &denied.source)?;
        let metadata = preflight_filesystem_source(&denied.source, FilesystemAccess::Deny, false)?;
        denied.source_kind = metadata.map(|metadata| metadata.source_kind);
        denied.file_identity = metadata.and_then(|metadata| metadata.file_identity());
        post_denied.push(denied);
    }
    let mut realized = Vec::<(FilesystemGrant, BTreeSet<MountIdentity>)>::new();
    for candidate in admitted {
        let source = fs::canonicalize(&candidate.requested_source).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "resolve filesystem permission {:?} at {}: {error}",
                    candidate.location,
                    candidate.requested_source.display()
                ),
            )
        })?;
        let mount_identities = mount_tree_identities(&post_mountinfo, &source)?;
        post_boundary.require_source(&source, &mount_identities)?;
        let metadata = fs::symlink_metadata(&source)?;
        let source_metadata = require_filesystem_source_metadata(
            &source,
            &metadata,
            candidate.create || candidate.implicit_xdg_create,
            false,
        )?;
        let realized_candidate = CandidateFilesystemPermission {
            source: source.clone(),
            mount_identities: mount_identities.clone(),
            source_kind: Some(source_metadata.source_kind),
            file_identity: source_metadata.file_identity(),
            ..candidate
        };
        if post_denied
            .iter()
            .any(|denied| filesystem_permissions_overlap(&realized_candidate, denied))
        {
            continue;
        }
        let source_kind = require_filesystem_source_metadata(
            &source,
            &metadata,
            realized_candidate.create || realized_candidate.implicit_xdg_create,
            true,
        )?
        .source_kind;
        let read_only = realized_candidate.access == FilesystemAccess::ReadOnly;
        let mut merged = false;
        for (grant, grant_mounts) in &mut realized {
            if grant.source == source && grant.target == realized_candidate.target {
                grant.read_only |= read_only;
                merged = true;
                break;
            }
            if paths_overlap(&grant.source, &source)
                || mount_identity_sets_overlap(grant_mounts, &mount_identities)
                || paths_overlap(&grant.target, &realized_candidate.target)
            {
                return Err(invalid(format!(
                    "filesystem permission {:?} aliases or overlaps another admitted grant after creation",
                    realized_candidate.location
                )));
            }
        }
        if merged {
            continue;
        }
        realized.push((
            FilesystemGrant {
                source,
                target: realized_candidate.target,
                read_only,
                source_kind,
                source_device: metadata.dev(),
                source_inode: metadata.ino(),
            },
            mount_identities,
        ));
    }
    // The account's published views join the policy's grants. A view
    // meeting one of the application's own grants by source, target or
    // mount identity is left out, said so, and the launch goes on with the
    // policy's grant; two views meeting each other, which td-authd never
    // publishes, refuse.
    let overlap = |left: (&FilesystemGrant, &BTreeSet<MountIdentity>),
                   right: (&FilesystemGrant, &BTreeSet<MountIdentity>)| {
        paths_overlap(&left.0.source, &right.0.source)
            || paths_overlap(&left.0.target, &right.0.target)
            || mount_identity_sets_overlap(left.1, right.1)
    };
    let mut views: Vec<(FilesystemGrant, BTreeSet<MountIdentity>)> = Vec::new();
    for view in &post_boundary.views {
        let candidate = (&view.grant, &view.identities);
        if realized
            .iter()
            .any(|(grant, mounts)| overlap((grant, mounts), candidate))
        {
            skip_view(
                &view.grant.target,
                "it overlaps the application's own filesystem grant",
            );
            continue;
        }
        if views
            .iter()
            .any(|(grant, mounts)| overlap((grant, mounts), candidate))
        {
            return Err(invalid(format!(
                "granted view at {} overlaps another granted view",
                view.grant.target.display()
            )));
        }
        views.push((view.grant.clone(), view.identities.clone()));
    }
    realized.extend(views);
    if realized.len() > MAX_FILESYSTEM_ENTRIES {
        return Err(invalid(format!(
            "an application launch exceeds {MAX_FILESYSTEM_ENTRIES} filesystem grants"
        )));
    }
    let mut grants = realized
        .into_iter()
        .map(|(grant, _)| grant)
        .collect::<Vec<_>>();
    grants.sort_by(|left, right| left.target.cmp(&right.target));
    Ok(grants)
}

#[derive(Clone, Copy)]
struct FilesystemSourceMetadata {
    source_kind: FilesystemSourceKind,
    device: u64,
    inode: u64,
}

impl FilesystemSourceMetadata {
    fn file_identity(self) -> Option<(u64, u64)> {
        (self.source_kind == FilesystemSourceKind::File).then_some((self.device, self.inode))
    }
}

fn preflight_filesystem_source(
    source: &Path,
    access: FilesystemAccess,
    require_directory: bool,
) -> io::Result<Option<FilesystemSourceMetadata>> {
    match fs::symlink_metadata(source) {
        Ok(metadata) => {
            if access == FilesystemAccess::Deny
                && !metadata.file_type().is_dir()
                && !metadata.file_type().is_file()
            {
                return Ok(None);
            }
            require_filesystem_source_metadata(source, &metadata, require_directory, false)
                .map(Some)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "preflight filesystem permission source {}: {error}",
                source.display()
            ),
        )),
    }
}

fn require_filesystem_source_metadata(
    source: &Path,
    metadata: &fs::Metadata,
    require_directory: bool,
    require_single_link: bool,
) -> io::Result<FilesystemSourceMetadata> {
    let source_kind = if metadata.file_type().is_dir() {
        FilesystemSourceKind::Directory
    } else if metadata.file_type().is_file() {
        if require_single_link && metadata.nlink() != 1 {
            return Err(invalid(format!(
                "filesystem permission source {} is a multiply-linked regular file",
                source.display()
            )));
        }
        FilesystemSourceKind::File
    } else {
        return Err(invalid(format!(
            "filesystem permission source {} is neither a directory nor a regular file",
            source.display()
        )));
    };
    if require_directory && source_kind != FilesystemSourceKind::Directory {
        return Err(invalid(format!(
            "filesystem create source {} is not a directory",
            source.display()
        )));
    }
    Ok(FilesystemSourceMetadata {
        source_kind,
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn filesystem_permissions_overlap(
    left: &CandidateFilesystemPermission,
    right: &CandidateFilesystemPermission,
) -> bool {
    paths_overlap(&left.source, &right.source)
        || mount_identity_sets_overlap(&left.mount_identities, &right.mount_identities)
        || paths_overlap(&left.target, &right.target)
        || left.file_identity.is_some() && left.file_identity == right.file_identity
}

fn filesystem_location(location: &str, real_home: &Path) -> io::Result<(PathBuf, PathBuf, bool)> {
    let xdg = match location {
        "xdg-download" => Some("Downloads"),
        "xdg-documents" => Some("Documents"),
        "xdg-pictures" => Some("Pictures"),
        "xdg-music" => Some("Music"),
        "xdg-videos" => Some("Videos"),
        "xdg-desktop" => Some("Desktop"),
        _ => None,
    };
    if let Some(directory) = xdg {
        return Ok((
            real_home.join(directory),
            Path::new("/home/td").join(directory),
            true,
        ));
    }
    if let Some(relative) = location.strip_prefix("~/") {
        return Ok((
            real_home.join(relative),
            Path::new("/home/td").join(relative),
            false,
        ));
    }
    let absolute = PathBuf::from(location);
    if !absolute.is_absolute() {
        return Err(invalid(format!(
            "filesystem permission location {location:?} is not absolute"
        )));
    }
    Ok((absolute.clone(), absolute, false))
}

fn canonical_candidate(path: &Path) -> io::Result<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(&existing) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = existing.file_name().ok_or_else(|| {
                    invalid(format!(
                        "filesystem permission path {} has no existing ancestor",
                        path.display()
                    ))
                })?;
                missing.push(name.to_os_string());
                existing = existing
                    .parent()
                    .ok_or_else(|| invalid("filesystem permission path has no parent"))?
                    .to_path_buf();
            }
            Err(error) => return Err(error),
        }
    }
    let mut candidate = fs::canonicalize(existing)?;
    for component in missing.into_iter().rev() {
        candidate.push(component);
    }
    Ok(candidate)
}

fn ensure_grant_directory(real_home: &Path, requested: &Path) -> io::Result<()> {
    let relative = requested.strip_prefix(real_home).map_err(|_| {
        invalid(format!(
            "filesystem create target {} is outside the real home {}",
            requested.display(),
            real_home.display()
        ))
    })?;
    let mut current = real_home.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if !metadata.file_type().is_dir() {
                    return Err(invalid(format!(
                        "filesystem create component {} is not a directory",
                        current.display()
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
        let canonical = fs::canonicalize(&current)?;
        if !path_is_same_or_child(&canonical, real_home) {
            return Err(invalid(format!(
                "filesystem create component {} resolves outside the real home {}",
                current.display(),
                real_home.display()
            )));
        }
        current = canonical;
    }
    Ok(())
}

struct GrantBoundary {
    reserved: Vec<PathBuf>,
    home_roots: Vec<PathBuf>,
    allowed_home: PathBuf,
    reserved_mounts: BTreeSet<MountIdentity>,
    home_mounts: BTreeSet<MountIdentity>,
    allowed_home_mount: MountIdentity,
    allowed_home_mounts: BTreeSet<MountIdentity>,
    other_home_mounts: BTreeSet<MountIdentity>,
    views: Vec<AdmittedView>,
}

fn private_application_home(home: &Path) -> bool {
    let Some(uid) = home
        .strip_prefix("/var/lib/td/applications")
        .ok()
        .and_then(|suffix| suffix.to_str())
        .and_then(|text| text.parse::<u32>().ok())
    else {
        return false;
    };
    crate::workload_accounts::APPLICATION_UIDS.contains(&uid)
        && home.as_os_str() == std::ffi::OsStr::new(&format!("/var/lib/td/applications/{uid}"))
}

/// A view td-authd published of one of the human's directories for this
/// launch, as its account's manifest lists it, and the identities of the
/// mounts at and below it.
#[derive(Clone, Debug)]
struct AdmittedView {
    grant: FilesystemGrant,
    identities: BTreeSet<MountIdentity>,
}

/// The views the account whose private home is `home` binds: those its
/// manifest (td-authd/DESIGN.md, "Application filesystem grants") lists,
/// each bound at `/home/td/PATH` once it shows the human's `PATH`. Only a
/// root-prepared, identity-mapped view crosses the separate-home
/// reservation, and only one the manifest names. Another home, or an
/// account with no manifest, has none.
fn granted_views(
    admission: &impl crate::allocation::Reservations,
    policy: crate::workload_grants::ViewPolicy,
    mountinfo: &str,
    home: &Path,
    reserved: &BTreeSet<MountIdentity>,
) -> io::Result<Vec<AdmittedView>> {
    if !private_application_home(home) {
        return Ok(Vec::new());
    }
    let uid = home
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse::<u32>().ok())
        .ok_or_else(|| invalid("invalid private application home"))?;
    manifest_views(
        admission,
        mountinfo,
        uid,
        ViewPlacement::Application(policy),
        require_grant_target,
        reserved,
        &|_| true,
    )
}

/// The views a sandbox's or workspace's account `uid`, of `kind`, binds
/// in its workspace jail (applications/jail.md#the-workspace-kind):
/// those its manifest lists, admitted for its kind, each at the human's
/// own path where the kind's `require_target` admits it, executable, of
/// those whose target `wanted` takes: a workspace's spec lines name the
/// views it binds, and one they do not name, another running instance's,
/// is never examined. An account with no manifest has none.
pub(crate) fn workspace_views(
    admission: &impl crate::allocation::Reservations,
    mountinfo: &str,
    uid: u32,
    kind: crate::workload_accounts::Kind,
    require_target: fn(&Path) -> io::Result<()>,
    reserved: &BTreeSet<MountIdentity>,
    wanted: &dyn Fn(&Path) -> bool,
) -> io::Result<Vec<FilesystemGrant>> {
    if !crate::workload_accounts::WORKLOAD_UIDS.contains(&uid) {
        return Err(invalid("workspace views belong to a sandbox or workspace"));
    }
    let views = manifest_views(
        admission,
        mountinfo,
        uid,
        ViewPlacement::Workspace(kind),
        require_target,
        reserved,
        wanted,
    )?;
    let mut grants = crate::allocation::with_capacity_in(admission, views.len())
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    for view in views {
        crate::allocation::push_in(admission, &mut grants, view.grant)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    }
    Ok(grants)
}

/// Where a jail binds the views its account's manifest lists, chosen by
/// the launch kind and so by the account's: an application's below its
/// private home, noexec; a sandbox's or workspace's at the human's own
/// path, where td-sandbox's shares were, executable as td-authd published
/// them. A workspace placement carries its account's kind: a workspace's
/// manifest may list td-agent's own trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewPlacement {
    Application(crate::workload_grants::ViewPolicy),
    Workspace(crate::workload_accounts::Kind),
}

impl ViewPlacement {
    fn target(self, account: &crate::primary_account::PrimaryAccount, path: &str) -> PathBuf {
        match self {
            Self::Application(_) => Path::new("/home/td").join(path),
            Self::Workspace(_) => account.persistent_home().join(path),
        }
    }

    /// Whether a view must lack execution: an application's must carry
    /// noexec; a workspace's need not, keeping one its source's mount set.
    fn executable(self) -> bool {
        matches!(self, Self::Workspace(_))
    }

    /// The kind whose manifest it reads.
    fn policy(self) -> crate::workload_grants::ViewPolicy {
        match self {
            Self::Application(policy) => policy,
            Self::Workspace(kind) => crate::workload_grants::ViewPolicy::for_kind(kind),
        }
    }
}

/// The views of `uid`'s manifest as `placement` binds them, each target
/// canonical and admitted by its kind's `require_target`; a view whose
/// target `wanted` refuses is passed over unexamined.
fn manifest_views(
    admission: &impl crate::allocation::Reservations,
    mountinfo: &str,
    uid: u32,
    placement: ViewPlacement,
    require_target: fn(&Path) -> io::Result<()>,
    reserved: &BTreeSet<MountIdentity>,
    wanted: &dyn Fn(&Path) -> bool,
) -> io::Result<Vec<AdmittedView>> {
    let Some(manifest) = read_view_manifest(uid, placement.policy())? else {
        return Ok(Vec::new());
    };
    let account = crate::primary_account::load()?;
    let directory = Path::new(crate::workload_grants::VIEW_ROOT).join(uid.to_string());
    let mut views = Vec::new();
    for (entry, target) in wanted_views(admission, &manifest, placement, &account, wanted)? {
        let view = directory.join(entry.index.to_string());
        // A target the jail keeps for itself is the table's and td-jail's
        // disagreement, not the launch's: the view is left out and said so.
        if let Err(error) =
            validate_filesystem_target(&target).and_then(|()| require_target(&target))
        {
            skip_view(&target, &error.to_string());
            continue;
        }
        let identities = admit_view(mountinfo, &view, entry, &account, reserved, placement)?;
        let metadata = fs::symlink_metadata(&view)?;
        if !metadata.file_type().is_dir() || metadata.uid() != uid || metadata.gid() != uid {
            return Err(invalid(format!(
                "grant view {} does not show the human's directory as this account's",
                view.display()
            )));
        }
        crate::allocation::push_in(
            admission,
            &mut views,
            AdmittedView {
                grant: FilesystemGrant {
                    source: view,
                    target,
                    read_only: entry.access == crate::workload_grants::Access::ReadOnly,
                    source_kind: FilesystemSourceKind::Directory,
                    source_device: metadata.dev(),
                    source_inode: metadata.ino(),
                },
                identities,
            },
        )
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    Ok(views)
}

/// The entries of `manifest` whose targets, where `placement` binds them,
/// `wanted` takes, each with that target: the only ones a launch examines.
fn wanted_views<'a>(
    admission: &impl crate::allocation::Reservations,
    manifest: &'a crate::workload_grants::Manifest,
    placement: ViewPlacement,
    account: &crate::primary_account::PrimaryAccount,
    wanted: &dyn Fn(&Path) -> bool,
) -> io::Result<Vec<(&'a crate::workload_grants::View, PathBuf)>> {
    let mut chosen = Vec::new();
    for entry in manifest.views() {
        let target = placement.target(account, &entry.path);
        if wanted(&target) {
            crate::allocation::push_in(admission, &mut chosen, (entry, target))
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        }
    }
    Ok(chosen)
}

/// One line saying a listed view is left out of this launch and why.
fn skip_view(target: &Path, why: &str) {
    let _ = crate::write_stderr_line(&format!(
        "td-jail: grant view at {} left out: {why}",
        target.display()
    ));
}

/// The view at `view` when it is what `entry` lists: one mount exactly
/// there, carrying the entry's access with nosuid, nodev, its idmap and
/// noexec exactly when it is not `executable` (td-authd publishes no
/// executable view of a source on a noexec mount, which stage 2 would
/// refuse as an executable grant), whose identity is the human's `entry.path`
/// as the mount covering the home derives it and which holds no mount
/// outside that directory or aliasing a reserved one. The identities of
/// the mounts at and below it.
fn admit_view(
    mountinfo: &str,
    view: &Path,
    entry: &crate::workload_grants::View,
    account: &crate::primary_account::PrimaryAccount,
    reserved: &BTreeSet<MountIdentity>,
    placement: ViewPlacement,
) -> io::Result<BTreeSet<MountIdentity>> {
    let executable = placement.executable();
    let required = [entry.access.as_str(), "nosuid", "nodev", "idmapped"];
    let mut found = false;
    for line in mountinfo.lines() {
        let left = line
            .split_once(" - ")
            .ok_or_else(|| invalid("invalid mount table"))?
            .0;
        let fields = left.split_whitespace().collect::<Vec<_>>();
        let path =
            decode_mountinfo_path(fields.get(4).ok_or_else(|| invalid("missing mountpoint"))?)?;
        if path.as_os_str().as_bytes() != view.as_os_str().as_bytes() {
            continue;
        }
        let options = fields
            .get(5)
            .ok_or_else(|| invalid("missing mount options"))?;
        let has = |wanted: &str| options.split(',').any(|option| option == wanted);
        if found || !required.iter().all(|required| has(required)) || has("noexec") == executable {
            return Err(invalid(format!(
                "grant view {} is stacked or lacks its access or mount restrictions",
                view.display()
            )));
        }
        found = true;
    }
    if !found {
        return Err(invalid(format!(
            "grant view {} has not been published",
            view.display()
        )));
    }
    let identity = projection_identity(
        mountinfo,
        view,
        account,
        Path::new(&entry.path),
        (placement.policy(), entry.access),
    )?;
    let identities = mount_tree_identities(mountinfo, view)?;
    require_projection_mounts(&identities, &identity, reserved)?;
    Ok(identities)
}

/// The manifest td-authd wrote for `uid`'s launch, read through
/// root-owned directories without following links: `/var/lib/td`, its
/// `grant-views`, the account's directory there (root, the account's
/// group, mode 0710) and the manifest in it (root, the account's group,
/// mode 0640, one link, bounded). None when any of the last three is
/// absent: nothing was published for the account.
fn read_view_manifest(
    uid: u32,
    policy: crate::workload_grants::ViewPolicy,
) -> io::Result<Option<crate::workload_grants::Manifest>> {
    read_view_manifest_at(
        Path::new("/var/lib/td"),
        uid,
        ((0, 0), uid),
        crate::workload_grants::VIEWS_MODE,
        policy,
    )
}

/// Linux x86-64's `O_PATH`: a descriptor that names a file without opening
/// it for reading, which needs only search permission on the way.
pub(crate) const O_PATH: i32 = 0o10_000_000;

/// `read_view_manifest` below `state`, its directories of owner and group
/// `owners.0`, the account's directory and manifest of group `owners.1`,
/// that directory at exactly `views_mode`. td-jail runs
/// as the account, which may search its view directory but not list it:
/// every directory is held as an `O_PATH` descriptor, checked by its
/// metadata, and only the manifest is opened for reading, through it.
fn read_view_manifest_at(
    state: &Path,
    uid: u32,
    owners: ((u32, u32), u32),
    views_mode: u32,
    policy: crate::workload_grants::ViewPolicy,
) -> io::Result<Option<crate::workload_grants::Manifest>> {
    let ((owner, group), account_group) = owners;
    use crate::workload_accounts::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
    use crate::workload_grants as grants;
    use std::os::fd::AsRawFd;
    let open = |path: &Path, flags: i32| {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | flags)
            .open(path)
    };
    let directory = |path: &Path| open(path, O_PATH | O_DIRECTORY);
    let pinned = |parent: &File, name: &str| {
        PathBuf::from(format!("/proc/self/fd/{}/{name}", parent.as_raw_fd()))
    };
    let root_controlled = |file: &File, gid: u32, mode: Option<u32>| -> io::Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_dir()
            || metadata.uid() != owner
            || metadata.gid() != gid
            || metadata.mode() & 0o022 != 0
            || mode.is_some_and(|mode| metadata.mode() & 0o7777 != mode)
        {
            return Err(invalid("grant view directories are not root-controlled"));
        }
        Ok(())
    };
    let absent = |result: io::Result<File>| match result {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let state = directory(state)?;
    root_controlled(&state, group, None)?;
    let Some(root) = absent(directory(&pinned(&state, grants::VIEW_ROOT_NAME)))? else {
        return Ok(None);
    };
    root_controlled(&root, group, None)?;
    let Some(account) = absent(directory(&pinned(&root, &uid.to_string())))? else {
        return Ok(None);
    };
    root_controlled(&account, account_group, Some(views_mode))?;
    let Some(file) = absent(open(&pinned(&account, grants::MANIFEST_NAME), O_NONBLOCK))? else {
        return Ok(None);
    };
    require_manifest_shape(&file.metadata()?, (owner, account_group))?;
    let mut text = String::new();
    file.take(grants::MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    grants::Manifest::parse_scoped(policy, &text)
        .map(Some)
        .map_err(invalid)
}

/// A manifest td-authd wrote for the account: a single-link regular file
/// of `owner` (root and the account's group), exactly mode 0640 so no other
/// account reads which views this one holds, within its bound.
fn require_manifest_shape(metadata: &fs::Metadata, owner: (u32, u32)) -> io::Result<()> {
    if !metadata.is_file()
        || (metadata.uid(), metadata.gid()) != owner
        || metadata.mode() & 0o7777 != crate::workload_grants::MANIFEST_MODE
        || metadata.nlink() != 1
        || metadata.len() > crate::workload_grants::MAX_MANIFEST_BYTES as u64
    {
        return Err(invalid(
            "the grant view manifest is not one bounded root-written file for this account",
        ));
    }
    Ok(())
}

/// The view's identity, when it is that of the human's `relative`
/// directory as `human_source_identity` derives it.
fn projection_identity(
    mountinfo: &str,
    view: &Path,
    account: &crate::primary_account::PrimaryAccount,
    relative: &Path,
    policy: (
        crate::workload_grants::ViewPolicy,
        crate::workload_grants::Access,
    ),
) -> io::Result<MountIdentity> {
    let identity = mount_identity_for_path(mountinfo, view)?;
    let human = human_source_identity(mountinfo, &account.persistent_home(), relative, policy)?;
    // Path equality ignores repeated separators, and the kernel shows a
    // removed directory's root as `PATH//deleted`, which would otherwise
    // equal a directory named `deleted` below PATH; the roots must also
    // match byte for byte, for a home whose covering root was removed.
    if identity
        .root
        .as_os_str()
        .as_bytes()
        .windows(2)
        .any(|pair| pair == b"//")
        || identity != human
        || identity.root.as_os_str() != human.root.as_os_str()
    {
        return Err(invalid(
            "application projection does not name its declared human directory",
        ));
    }
    Ok(identity)
}

/// What a view of the human's `relative` directory must show, by the one
/// derivation td-authd publishes by (`mount_identity::human_source_identity`),
/// once the manifest validator admits `relative` for this kind and access.
fn human_source_identity(
    mountinfo: &str,
    home: &Path,
    relative: &Path,
    policy: (
        crate::workload_grants::ViewPolicy,
        crate::workload_grants::Access,
    ),
) -> io::Result<MountIdentity> {
    policy
        .0
        .validate(policy.1, relative.as_os_str().as_bytes())
        .map_err(invalid)?;
    crate::mount_identity::human_source_identity(mountinfo, home, relative)
}

fn require_projection_mounts(
    source: &BTreeSet<MountIdentity>,
    projection: &MountIdentity,
    reserved: &BTreeSet<MountIdentity>,
) -> io::Result<()> {
    for identity in source {
        if identity.device != projection.device || !root_within(&identity.root, &projection.root) {
            return Err(invalid("human projection contains an undeclared mount"));
        }
        for protected in reserved {
            if mount_identities_overlap(identity, protected)
                && !(protected.device == projection.device
                    && protected.root.as_os_str() != projection.root.as_os_str()
                    && root_within(&projection.root, &protected.root))
            {
                return Err(invalid("human projection aliases a reserved mount"));
            }
        }
    }
    Ok(())
}

impl GrantBoundary {
    fn new(
        admission: &impl crate::allocation::Reservations,
        mountinfo: &str,
        state: &StatePlan,
        package_files: &Path,
        runtime_files: &Path,
        wayland_socket: &Path,
        bus_socket: &Path,
        fetch_runtime: &Path,
    ) -> io::Result<Self> {
        let mut reserved = vec![
            state.state_root.clone(),
            state.runtime.clone(),
            canonical_candidate(&state.real_home.join(".local/share/flatpak"))?,
            // The account's Flathub cache beside the state
            // (applications/updates.md#flathub-applications): nothing in a jail may write what a
            // later launch binds.
            canonical_candidate(&state.real_home.join(".td"))?,
            package_files.to_path_buf(),
            runtime_files.to_path_buf(),
            wayland_socket.to_path_buf(),
            bus_socket.to_path_buf(),
            // Reserved whether or not the grant is present, as the sockets
            // are: no `[Filesystem]` line aliases the service's directory.
            // Labelled, since this runs for every launch and a dangling
            // link at the path would otherwise refuse them all bare.
            canonical_candidate(fetch_runtime).map_err(|error| {
                invalid(format!(
                    "fetch service directory {}: {error}",
                    fetch_runtime.display()
                ))
            })?,
        ];
        let mut home_roots = Vec::new();
        for path in RESERVED_FILESYSTEM_TREES {
            if matches!(*path, "/home" | "/var/home")
                || (*path == "/var/lib/td" && private_application_home(&state.real_home))
            {
                match fs::canonicalize(path) {
                    Ok(path) => {
                        if !home_roots.contains(&path) {
                            home_roots.push(path);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                continue;
            }
            match fs::canonicalize(path) {
                Ok(path) => reserved.push(path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let allowed_home_mount = mount_identity_for_path(mountinfo, &state.real_home)?;
        let reserved_mounts = grant_reserved_mounts(mountinfo, &reserved, &allowed_home_mount)?;
        let home_mounts = mount_identities_for_roots(mountinfo, &home_roots)?;
        let allowed_home_mounts = mount_tree_identities(mountinfo, &state.real_home)?;
        let other_home_mounts =
            mount_identities_outside_allowed_home(mountinfo, &home_roots, &state.real_home)?;
        Ok(Self {
            views: granted_views(
                admission,
                state.view_policy,
                mountinfo,
                &state.real_home,
                &reserved_mounts,
            )?,
            reserved,
            home_roots,
            allowed_home: state.real_home.clone(),
            reserved_mounts,
            home_mounts,
            allowed_home_mount,
            allowed_home_mounts,
            other_home_mounts,
        })
    }

    #[cfg(test)]
    fn for_test(
        mountinfo: &str,
        state: &StatePlan,
        package_files: &Path,
        runtime_files: &Path,
        wayland_socket: &Path,
        bus_socket: &Path,
        fetch_runtime: &Path,
    ) -> io::Result<Self> {
        let reserved = vec![
            state.state_root.clone(),
            state.runtime.clone(),
            state.home.clone(),
            state.config.clone(),
            state.cache.clone(),
            state.data.clone(),
            state.local_state.clone(),
            package_files.to_path_buf(),
            runtime_files.to_path_buf(),
            wayland_socket.to_path_buf(),
            bus_socket.to_path_buf(),
            canonical_candidate(fetch_runtime)?,
        ];
        let allowed_home_mount = mount_identity_for_path(mountinfo, &state.real_home)?;
        Ok(Self {
            reserved_mounts: grant_reserved_mounts(mountinfo, &reserved, &allowed_home_mount)?,
            allowed_home_mount,
            allowed_home_mounts: mount_tree_identities(mountinfo, &state.real_home)?,
            reserved,
            home_roots: Vec::new(),
            allowed_home: state.real_home.clone(),
            home_mounts: BTreeSet::new(),
            other_home_mounts: BTreeSet::new(),
            views: Vec::new(),
        })
    }

    fn require_source(
        &self,
        source: &Path,
        source_mounts: &BTreeSet<MountIdentity>,
    ) -> io::Result<()> {
        if let Some(path) = self.home_roots.iter().find(|home| {
            paths_overlap(source, home) && !path_is_same_or_child(source, &self.allowed_home)
        }) {
            return Err(invalid(format!(
                "filesystem permission source {} aliases another reserved home below {}",
                source.display(),
                path.display()
            )));
        }
        if let Some(path) = self
            .reserved
            .iter()
            .find(|reserved| paths_overlap(source, reserved))
        {
            return Err(invalid(format!(
                "filesystem permission source {} aliases reserved tree {}",
                source.display(),
                path.display()
            )));
        }
        require_grant_mount_identities(
            source,
            source_mounts,
            &self.reserved_mounts,
            &self.allowed_home_mount,
            &self.home_mounts,
            &self.allowed_home_mounts,
            &self.other_home_mounts,
        )
    }
}

fn require_grant_target(target: &Path) -> io::Result<()> {
    let private_home = Path::new("/home/td");
    if target == private_home || path_is_same_or_child(private_home, target) {
        return Err(invalid(format!(
            "filesystem permission target {} replaces the private home root",
            target.display()
        )));
    }
    let config = Path::new("/home/td/.config");
    if path_is_same_or_child(config, target) {
        return Err(invalid(
            "filesystem permission target overlaps reserved jail tree /home/td/.config",
        ));
    }
    for reserved in [
        "/app",
        "/usr",
        "/run",
        "/proc",
        "/sys",
        "/dev",
        "/tmp",
        "/var/tmp",
        "/etc",
        "/boot",
        "/.flatpak-info",
        "/oldroot",
        "/root-write-probe",
        "/home/td/.cache",
        "/home/td/.local/share",
        "/home/td/.local/state",
    ] {
        if paths_overlap(target, Path::new(reserved)) {
            return Err(invalid(format!(
                "filesystem permission target {} overlaps reserved jail tree {reserved}",
                target.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn paths_overlap(left: &Path, right: &Path) -> bool {
    path_is_same_or_child(left, right) || path_is_same_or_child(right, left)
}

pub(crate) fn path_is_same_or_child(path: &Path, root: &Path) -> bool {
    path == root || path.strip_prefix(root).is_ok()
}

/// How mount root `inner` lies against `outer`, compared as the bytes
/// mountinfo shows: whether it is `outer` or below it, or None when either
/// is not a plain absolute path (an empty, `.` or `..` name, or a trailing
/// `/`). The kernel shows a removed directory's root as `PATH//deleted`,
/// which a `Path` comparison, normalising `//`, places below PATH; every
/// nesting of two mount identities is decided here, so none can.
fn root_nesting(inner: &Path, outer: &Path) -> Option<bool> {
    fn plain(path: &[u8]) -> bool {
        match path.strip_prefix(b"/".as_slice()) {
            Some([]) => true,
            Some(rest) => rest
                .split(|byte| *byte == b'/')
                .all(|name| !name.is_empty() && name != b"." && name != b".."),
            None => false,
        }
    }
    let (inner, outer) = (inner.as_os_str().as_bytes(), outer.as_os_str().as_bytes());
    if !plain(inner) || !plain(outer) {
        return None;
    }
    Some(
        inner == outer
            || outer == b"/"
            || inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.first() == Some(&b'/')),
    )
}

/// `inner` is certainly `outer` or below it: what admits.
pub(crate) fn root_within(inner: &Path, outer: &Path) -> bool {
    root_nesting(inner, outer) == Some(true)
}

/// `inner` may be `outer` or below it, certainly or for want of a plain
/// root to say otherwise: what refuses.
pub(crate) fn root_may_be_within(inner: &Path, outer: &Path) -> bool {
    root_nesting(inner, outer) != Some(false)
}

fn mount_identities_overlap(left: &MountIdentity, right: &MountIdentity) -> bool {
    left.device == right.device
        && (root_may_be_within(&left.root, &right.root)
            || root_may_be_within(&right.root, &left.root))
}

pub(crate) fn mount_identity_sets_overlap(
    left: &BTreeSet<MountIdentity>,
    right: &BTreeSet<MountIdentity>,
) -> bool {
    left.iter().any(|left| {
        right
            .iter()
            .any(|right| mount_identities_overlap(left, right))
    })
}

pub(crate) fn require_grant_mount_identities(
    source: &Path,
    source_mounts: &BTreeSet<MountIdentity>,
    reserved_mounts: &BTreeSet<MountIdentity>,
    allowed_home_mount: &MountIdentity,
    home_mounts: &BTreeSet<MountIdentity>,
    allowed_home_mounts: &BTreeSet<MountIdentity>,
    other_home_mounts: &BTreeSet<MountIdentity>,
) -> io::Result<()> {
    if let Some((source_mount, reserved_mount)) =
        reserved_alias(source_mounts, reserved_mounts, allowed_home_mount)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "filesystem permission source {} identity {}:{} aliases a reserved mount \
                 identity {}:{}",
                source.display(),
                source_mount.device,
                source_mount.root.display(),
                reserved_mount.device,
                reserved_mount.root.display()
            ),
        ));
    }
    if mount_identity_sets_overlap(source_mounts, other_home_mounts) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "filesystem permission source {} aliases another home mount",
                source.display()
            ),
        ));
    }
    for source_mount in source_mounts {
        if home_mounts
            .iter()
            .any(|home| mount_identities_overlap(source_mount, home))
            && !allowed_home_mounts.iter().any(|allowed| {
                source_mount.device == allowed.device
                    && root_within(&source_mount.root, &allowed.root)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "filesystem permission source {} aliases another home mount",
                    source.display()
                ),
            ));
        }
    }
    Ok(())
}

/// The first source identity that aliases a reserved one, and that
/// reserved one. A reserved identity that strictly contains `home` (a
/// maintenance mount of the filesystem root, as td's `/run/td-volume`)
/// does not reject a source strictly below `home`: binding one home child
/// does not carry its reserved siblings.
pub(crate) fn reserved_alias<'a>(
    source_mounts: &'a BTreeSet<MountIdentity>,
    reserved_mounts: &'a BTreeSet<MountIdentity>,
    home: &MountIdentity,
) -> Option<(&'a MountIdentity, &'a MountIdentity)> {
    source_mounts.iter().find_map(|source_mount| {
        reserved_mounts.iter().find_map(|reserved_mount| {
            if !mount_identities_overlap(source_mount, reserved_mount) {
                return None;
            }
            let reservation_contains_home = reserved_mount.device == home.device
                && reserved_mount.root.as_os_str() != home.root.as_os_str()
                && root_within(&home.root, &reserved_mount.root);
            let source_is_below_home = source_mount.device == home.device
                && source_mount.root.as_os_str() != home.root.as_os_str()
                && root_within(&source_mount.root, &home.root);
            (!(reservation_contains_home && source_is_below_home))
                .then_some((source_mount, reserved_mount))
        })
    })
}

pub(crate) fn mount_identities_outside_allowed_home(
    mountinfo: &str,
    home_roots: &[PathBuf],
    allowed_home: &Path,
) -> io::Result<BTreeSet<MountIdentity>> {
    let mut identities = BTreeSet::new();
    for line in mountinfo.lines() {
        let left = line
            .split_once(" - ")
            .ok_or_else(|| io::Error::other("mountinfo row has no separator"))?
            .0;
        let mountpoint = left
            .split_whitespace()
            .nth(4)
            .ok_or_else(|| io::Error::other("mountinfo row has no mount point"))?;
        let mountpoint = decode_mountinfo_path(mountpoint)?;
        let below_home = home_roots
            .iter()
            .any(|home| path_is_same_or_child(&mountpoint, home));
        let belongs_to_allowed_home = path_is_same_or_child(&mountpoint, allowed_home)
            || path_is_same_or_child(allowed_home, &mountpoint);
        if below_home && !belongs_to_allowed_home {
            identities.insert(mount_identity_for_path(mountinfo, &mountpoint)?);
        }
    }
    Ok(identities)
}

/// The identities a grant may not alias: every mount below the reserved
/// roots, except one showing a directory strictly below the allowed home
/// that no reserved root's own identity overlaps. Such a mount is that
/// home's data seen from a reserved tree, as a root-published grant view
/// of the human's `Downloads` is, and reserves nothing a
/// grant of the home child itself could not reach. What keeps the home's
/// reserved state (`~/.td`) refused however it is mounted is that each
/// reserved root's own identity always overlaps itself and so is never
/// dropped; keeping a view of such a root's ancestor as well is only
/// conservative.
fn grant_reserved_mounts(
    mountinfo: &str,
    reserved: &[PathBuf],
    home: &MountIdentity,
) -> io::Result<BTreeSet<MountIdentity>> {
    let anchors = reserved
        .iter()
        .map(|root| mount_identity_for_path(mountinfo, root))
        .collect::<io::Result<Vec<_>>>()?;
    let mut identities = mount_identities_for_roots(mountinfo, reserved)?;
    identities.retain(|identity| {
        let below_home = identity.device == home.device
            && identity.root.as_os_str() != home.root.as_os_str()
            && root_within(&identity.root, &home.root);
        !below_home
            || anchors
                .iter()
                .any(|anchor| mount_identities_overlap(identity, anchor))
    });
    Ok(identities)
}

fn mount_identities_for_roots(
    mountinfo: &str,
    roots: &[PathBuf],
) -> io::Result<BTreeSet<MountIdentity>> {
    let mut identities = BTreeSet::new();
    for root in roots {
        identities.extend(mount_tree_identities(mountinfo, root)?);
    }
    Ok(identities)
}

pub(crate) fn mount_tree_identities(
    mountinfo: &str,
    source: &Path,
) -> io::Result<BTreeSet<MountIdentity>> {
    let mut paths = BTreeSet::from([source.to_path_buf()]);
    for line in mountinfo.lines() {
        let left = line
            .split_once(" - ")
            .ok_or_else(|| io::Error::other("mountinfo row has no separator"))?
            .0;
        let mountpoint = left
            .split_whitespace()
            .nth(4)
            .ok_or_else(|| io::Error::other("mountinfo row has no mount point"))?;
        let mountpoint = decode_mountinfo_path(mountpoint)?;
        if path_is_same_or_child(&mountpoint, source) {
            paths.insert(mountpoint);
        }
    }
    let mut identities = BTreeSet::new();
    for path in paths {
        identities.insert(mount_identity_for_path(mountinfo, &path)?);
    }
    Ok(identities)
}

fn registry_entry(text: &str, selected: &str) -> io::Result<Option<PathBuf>> {
    validate_text("application registry", text, MAX_APPLICATION_TABLE_BYTES)?;
    let mut found = None;
    let mut previous = None;
    for (index, line) in text.lines().enumerate() {
        if index >= MAX_APPLICATIONS {
            return Err(invalid(format!(
                "application registry exceeds {MAX_APPLICATIONS} entries"
            )));
        }
        let mut fields = line.split('\t');
        let name = fields
            .next()
            .ok_or_else(|| invalid("application registry row has no name"))?;
        let path = fields
            .next()
            .ok_or_else(|| invalid("application registry row has no path"))?;
        if fields.next().is_some() {
            return Err(invalid("application registry row has extra fields"));
        }
        validate_application_name(name)?;
        if previous.is_some_and(|prior: &str| prior >= name) {
            return Err(invalid("application registry is not strictly sorted"));
        }
        require_store_child(Path::new(path), "application package")?;
        if name == selected {
            found = Some(PathBuf::from(path));
        }
        previous = Some(name);
    }
    Ok(found)
}

pub(crate) fn validate_application_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > MAX_APPLICATION_NAME_BYTES
        || name.starts_with('-')
        || name == "."
        || name.contains("..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(invalid(
            "application name is outside the compiled name grammar",
        ));
    }
    Ok(())
}

pub(crate) fn validate_entry(entry: &str) -> io::Result<()> {
    let relative = entry
        .strip_prefix("/app/")
        .ok_or_else(|| invalid("application entry is outside /app"))?;
    if relative.is_empty()
        || relative.len() > MAX_ENTRY_BYTES
        || entry.trim() != entry
        || entry.chars().any(char::is_control)
        || relative
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err(invalid("application entry is not a canonical /app path"));
    }
    Ok(())
}

/// The `TERM` a terminal grant forwards is the launcher's own: the terminal
/// it hands over is the launcher's stdio, and nothing else describes it. The
/// spec may not carry one, an absent one is refused rather than defaulted,
/// and the value must fit the closed terminal-name grammar
/// `[A-Za-z0-9._+-]{1,64}` rather than pass through as arbitrary bytes.
pub(crate) fn terminal_name(launcher_term: Option<OsString>) -> io::Result<String> {
    let value = launcher_term
        .ok_or_else(|| invalid("terminal grant requires TERM in the launcher environment"))?;
    let name = value
        .to_str()
        .ok_or_else(|| invalid("launcher TERM is not UTF-8"))?;
    if !valid_terminal_name(name) {
        return Err(invalid(format!(
            "launcher TERM {name:?} is outside the terminal-name grammar"
        )));
    }
    Ok(name.to_string())
}

/// `[A-Za-z0-9._+-]{1,64}`: a terminfo name, and by the same grammar a
/// single plain path component when it is joined onto the database.
pub(crate) fn valid_terminal_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TERMINAL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
}

/// `<c>/<name>` under a terminfo root, the layout every terminfo reader
/// expects: the first byte of the name is the directory.
pub(crate) fn terminfo_entry_relative(name: &str) -> io::Result<String> {
    if !valid_terminal_name(name) {
        return Err(invalid(
            "terminal name is outside the terminal-name grammar",
        ));
    }
    let first = name
        .get(..1)
        .ok_or_else(|| invalid("terminal name is empty"))?;
    Ok(format!("{first}/{name}"))
}

/// Under `devices=tty` the spec's environment gains `TERM`, the launcher's
/// name, and `TERMINFO`, the jail path of the one description stage 1 binds.
/// A spec that sets either is refused: the compiler refuses them first, and
/// this is the launcher's half of that agreement. Each is inserted where the
/// strict order the validator requires puts it.
pub(crate) fn with_terminal_environment(
    mut environment: Vec<(OsString, OsString)>,
    name: &str,
) -> io::Result<Vec<(OsString, OsString)>> {
    for (key, value) in [("TERM", name), ("TERMINFO", APPLICATION_TERMINFO_PATH)] {
        if environment.iter().any(|(candidate, _)| candidate == key) {
            return Err(invalid(format!(
                "application spec sets {key}, which the terminal grant supplies"
            )));
        }
        let position = environment.partition_point(|(candidate, _)| candidate.as_os_str() < key);
        environment.insert(position, (OsString::from(key), OsString::from(value)));
    }
    Ok(environment)
}

/// The description of the launcher's terminal: through the image's database
/// symlink, one bounded regular file that resolves inside the database. The
/// rest of the database never reaches the jail; an application is told about
/// the terminal it holds, not about every terminal the image knows.
fn resolve_terminfo_entry(root: Option<&Path>, name: &str) -> io::Result<ResolvedFile> {
    let root = root.ok_or_else(|| {
        invalid(
            "terminal grant needs the image's terminal description database, which host mode has none of",
        )
    })?;
    // Through the image's store symlink, like the CA bundle, to the
    // directory it names.
    let database = fs::canonicalize(root).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "resolve terminal description database {}: {error}",
                root.display()
            ),
        )
    })?;
    require_directory(&database, "terminal description database")?;
    let relative = terminfo_entry_relative(name)?;
    let entry = fs::canonicalize(database.join(&relative)).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("terminal grant: no description for TERM {name:?}: {error}"),
        )
    })?;
    if !entry.starts_with(&database) {
        return Err(invalid(format!(
            "terminal description for TERM {name:?} resolves outside the terminal description database"
        )));
    }
    resolved_regular(entry, "terminal description", MAX_TERMINFO_ENTRY_BYTES)
}

fn validate_environment_entry(key: &str, value: &str) -> io::Result<()> {
    let mut bytes = key.bytes();
    let valid_first = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
    if !valid_first
        || key.len() > MAX_ENVIRONMENT_NAME_BYTES
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || key.starts_with("TD_")
        || (key.starts_with("LD_") && key != "LD_LIBRARY_PATH")
        || value.len() > MAX_ENVIRONMENT_VALUE_BYTES
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(invalid(
            "application environment is outside the compiled grammar",
        ));
    }
    Ok(())
}

fn require_line<'a>(
    lines: &mut impl Iterator<Item = &'a str>,
    expected: &str,
    label: &str,
) -> io::Result<()> {
    let actual = lines
        .next()
        .ok_or_else(|| invalid(format!("{label} is missing")))?;
    if actual != expected {
        return Err(invalid(format!(
            "{label} is {actual:?}, expected {expected:?}"
        )));
    }
    Ok(())
}

fn prefixed_line<'a>(
    lines: &mut impl Iterator<Item = &'a str>,
    prefix: &str,
    label: &str,
) -> io::Result<String> {
    lines
        .next()
        .and_then(|line| line.strip_prefix(prefix))
        .map(str::to_string)
        .ok_or_else(|| invalid(format!("{label} is missing or out of order")))
}

fn validate_text(label: &str, text: &str, limit: usize) -> io::Result<()> {
    if text.is_empty()
        || text.len() > limit
        || !text.ends_with('\n')
        || text.contains('\r')
        || text.contains('\0')
    {
        return Err(invalid(format!("{label} has invalid bounded text shape")));
    }
    Ok(())
}

fn require_store_child(path: &Path, label: &str) -> io::Result<()> {
    let raw = path.as_os_str().as_bytes();
    let name = raw
        .strip_prefix(PACKAGE_ROOT.as_bytes())
        .and_then(|suffix| suffix.strip_prefix(b"/"))
        .unwrap_or_default();
    if raw.len() > 4096
        || name.is_empty()
        || name == b"."
        || name == b".."
        || name.contains(&b'/')
        || name.iter().any(|byte| byte.is_ascii_control())
    {
        return Err(invalid(format!(
            "{label} {} is not one canonical /td/store child",
            path.display()
        )));
    }
    Ok(())
}

fn require_regular(path: &Path, label: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("inspect {label} {}: {error}", path.display()),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(invalid(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    Ok(())
}

fn resolved_regular(path: PathBuf, label: &str, max_bytes: u64) -> io::Result<ResolvedFile> {
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("inspect {label} {}: {error}", path.display()),
        )
    })?;
    if !metadata.file_type().is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
        return Err(invalid(format!(
            "{label} {} is not a bounded nonempty regular file",
            path.display()
        )));
    }
    Ok(ResolvedFile {
        path,
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
    })
}

fn resolve_direct_file(path: &Path, label: &str, max_bytes: u64) -> io::Result<ResolvedFile> {
    require_regular(path, label)?;
    let canonical = fs::canonicalize(path)?;
    if canonical != path {
        return Err(invalid(format!("{label} is not a direct regular file")));
    }
    resolved_regular(canonical, label, max_bytes)
}

/// An IANA zone name as `/etc/timezone` spells one: `UTC`, `Europe/Berlin`,
/// `America/Argentina/Buenos_Aires`.
///
/// Closed rather than sanitised, because the name is JOINED onto a directory
/// and a rejected name never reaches the filesystem at all. Every component
/// starts with a capital, which is what refuses `.` and `..` — the containment
/// check in `resolve_zoneinfo_file` is the second line and not the first.
///
/// The capital also refuses the `posix/...` and `right/...` spellings of a
/// zone. Deliberate: they are directory prefixes rather than zone identifiers,
/// tzdb's own names are the ones an operator writes, and admitting a lowercase
/// component would put a zone name and stage 2's `absent` in one value space.
pub(crate) fn valid_timezone_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_TIMEZONE_NAME_BYTES {
        return false;
    }
    let mut components = 0usize;
    for component in name.split('/') {
        components = components.saturating_add(1);
        if components > MAX_TIMEZONE_COMPONENTS || component.is_empty() {
            return false;
        }
        // UPPERCASE, which every tzdb name has and no English word the
        // stage-2 grammar spells does: it is what keeps `--timezone absent`
        // unambiguously "no zone" rather than a zone that could be named that.
        if !component
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_uppercase())
        {
            return false;
        }
        // `Etc/GMT+1` and `America/Port-au-Prince` are real zone names, so the
        // set is the tzdb one and not an identifier's.
        if !component.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'+'
        }) {
            return false;
        }
    }
    true
}

/// The zone this machine is in, or `None` when nothing has said.
///
/// UNSET IS NOT A ZONE. An earlier draft answered `UTC` here and could not
/// then tell the two apart downstream: an unconfigured machine went looking
/// for a `UTC` zone file, which made every launch depend on the runtime
/// carrying one, and made "nobody has chosen" and "somebody chose UTC" the
/// same request. Nothing to bind is the honest answer, and it is also the
/// behaviour every launch already had — glibc's own built-in UTC.
///
/// `NotFound` is that case however it arises, including a symlink whose
/// target does not exist yet: `/etc/timezone` is destined to be a reviewed
/// `MUTABLE_ETC` link out to state that `td-firstboot` mints, and a link
/// pointing at an unminted file is "nobody has said" and not a misconfigured
/// machine. A file that IS there and says something wrong is the other fact,
/// and it is REFUSED — quietly showing UTC instead is what applications/settled-questions.md called
/// a daily irritant.
fn system_timezone_name(path: &Path) -> io::Result<Option<String>> {
    let text = match read_bounded_path(path, MAX_TIMEZONE_BYTES) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let name = text.strip_suffix('\n').unwrap_or(&text);
    if !valid_timezone_name(name) {
        return Err(invalid(format!(
            "system timezone {} is not a bounded IANA zone name",
            path.display()
        )));
    }
    Ok(Some(name.to_string()))
}

fn resolve_timezone(
    timezone_path: Option<&Path>,
    runtime_files: &Path,
) -> io::Result<Option<ResolvedTimezone>> {
    match timezone_path {
        Some(path) => resolve_timezone_at(path, runtime_files),
        None => Ok(None),
    }
}

/// The zone file to bind at `/etc/localtime`, or `None` for a launch that
/// carries no zone at all.
///
/// TWO cases, and the split is where the name is read rather than where the
/// runtime is inspected. **Nothing names a zone** — `timezone_path` is the
/// only input consulted — and the runtime is never asked anything: no bind, no
/// dependency on the runtime carrying zoneinfo, and the application keeps the
/// glibc UTC it had before this path existed. **A zone IS named** and it must
/// resolve, or the launch is refused; handing the operator UTC and saying
/// nothing is the failure this path exists to remove.
///
/// An earlier draft asked the runtime in both cases, having turned "unset"
/// into the name `UTC` first. That made an unconfigured machine's launch
/// depend on the runtime shipping a top-level `UTC` zone, which is a
/// regression risk against a runtime this branch cannot boot, and it silently
/// bound a zone on a system where nobody had chosen one.
fn resolve_timezone_at(
    timezone_path: &Path,
    runtime_files: &Path,
) -> io::Result<Option<ResolvedTimezone>> {
    let Some(name) = system_timezone_name(timezone_path)? else {
        return Ok(None);
    };
    let zoneinfo = runtime_files.join(ZONEINFO_SUBDIR);
    let root = canonical_directory(&zoneinfo, "application runtime zoneinfo").map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("system timezone {name} needs a runtime zoneinfo: {error}"),
        )
    })?;
    if !root.starts_with(runtime_files) {
        return Err(invalid(
            "application runtime zoneinfo resolves outside the runtime",
        ));
    }
    let file = resolve_zoneinfo_file(&root, &name)?;
    Ok(Some(ResolvedTimezone { name, file }))
}

/// One zone's compiled file, pinned by identity like every other file the
/// mount plan binds.
///
/// This FOLLOWS symlinks where `resolve_direct_file` refuses them, because a
/// zoneinfo tree is made of them — `UTC` links to `Etc/UTC` and `US/Eastern`
/// to `America/New_York` in an ordinary tzdb build — so refusing a link would
/// refuse most of the zones a person would name. What replaces the refusal is
/// a bound on where the link may LAND: the canonical target stays inside the
/// runtime's own zoneinfo, so a runtime cannot aim a zone name at an arbitrary
/// file and have the jail bind it into `/etc`.
fn resolve_zoneinfo_file(root: &Path, name: &str) -> io::Result<ResolvedFile> {
    let requested = root.join(name);
    let canonical = fs::canonicalize(&requested).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "resolve application timezone {}: {error}",
                requested.display()
            ),
        )
    })?;
    if !canonical.starts_with(root) {
        return Err(invalid(format!(
            "application timezone {name} resolves outside the runtime zoneinfo"
        )));
    }
    let file = resolved_regular(canonical, "application timezone", MAX_TZIF_BYTES)?;
    require_tzif(&file.path)?;
    Ok(file)
}

/// The four bytes that make a file a compiled zone.
///
/// Checked before the bind rather than only after it, because glibc reads a
/// file that is not TZif as UTC without complaining: the application would
/// show the wrong time and nothing in the launch would have failed. Stage 2
/// checks the same magic on the bound file, which is the copy it opens.
fn require_tzif(path: &Path) -> io::Result<()> {
    let mut magic = [0u8; TZIF_MAGIC.len()];
    File::open(path)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("open application timezone {}: {error}", path.display()),
            )
        })?
        .read_exact(&mut magic)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("read application timezone {}: {error}", path.display()),
            )
        })?;
    if &magic != TZIF_MAGIC {
        return Err(invalid(format!(
            "application timezone {} is not a compiled TZif zone",
            path.display()
        )));
    }
    Ok(())
}

fn resolve_optional_file(
    path: &Path,
    label: &str,
    max_bytes: u64,
) -> io::Result<Option<ResolvedFile>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("inspect {label} {}: {error}", path.display()),
        )),
        Ok(_) => resolve_direct_file(path, label, max_bytes).map(Some),
    }
}

fn cmdline_has_exact_token(cmdline: &str, token: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|argument| argument == token)
}

fn firefox_audit_boot(cmdline: &str) -> bool {
    [
        AUTOTEST_CMDLINE_TOKEN,
        FIREFOX_INPUT_CMDLINE_TOKEN,
        FIREFOX_AUDIT_CMDLINE_TOKEN,
        KERNEL_AUDIT_CMDLINE_TOKEN,
        FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN,
        FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN,
    ]
    .into_iter()
    .all(|token| cmdline_has_exact_token(cmdline, token))
}

fn resolve_firefox_seccomp_probe_at(
    application: &str,
    audit_boot: bool,
    path: &Path,
) -> io::Result<Option<ResolvedFile>> {
    if application != FIREFOX_NAME || !audit_boot {
        return Ok(None);
    }
    let probe = resolve_direct_file(
        path,
        "Firefox outer-filter probe",
        MAX_FIREFOX_SECCOMP_PROBE_BYTES,
    )?;
    let metadata = fs::symlink_metadata(&probe.path)?;
    if !is_root_executable(metadata.uid(), metadata.gid(), metadata.mode()) {
        return Err(invalid(format!(
            "Firefox outer-filter probe {} is not root-owned mode 0555",
            probe.path.display()
        )));
    }
    Ok(Some(probe))
}

fn resolve_firefox_autotest_policy_at(
    application: &str,
    autotest_boot: bool,
    policy_path: &Path,
    ca_path: &Path,
) -> io::Result<Option<FirefoxAutotestPolicy>> {
    if application != FIREFOX_NAME || !autotest_boot {
        return Ok(None);
    }
    let policy = resolve_optional_file(
        policy_path,
        "Firefox autotest policy",
        MAX_FIREFOX_AUTOTEST_POLICY_BYTES,
    )?;
    let ca = resolve_optional_file(
        ca_path,
        "Firefox autotest CA",
        MAX_FIREFOX_AUTOTEST_CA_BYTES,
    )?;
    let Some((policy, ca)) = pair_firefox_autotest_files(policy, ca)? else {
        return Ok(None);
    };
    require_root_read_only(&policy, "Firefox autotest policy")?;
    require_root_read_only(&ca, "Firefox autotest CA")?;
    let policy_text = read_bounded_path(
        &policy.path,
        usize::try_from(MAX_FIREFOX_AUTOTEST_POLICY_BYTES)
            .map_err(|_| invalid("Firefox autotest policy bound is not representable"))?,
    )?;
    let ca_text = read_bounded_path(
        &ca.path,
        usize::try_from(MAX_FIREFOX_AUTOTEST_CA_BYTES)
            .map_err(|_| invalid("Firefox autotest CA bound is not representable"))?,
    )?;
    validate_firefox_autotest_contents(&policy_text, &ca_text)?;
    Ok(Some(FirefoxAutotestPolicy { policy, ca }))
}

fn pair_firefox_autotest_files(
    policy: Option<ResolvedFile>,
    ca: Option<ResolvedFile>,
) -> io::Result<Option<(ResolvedFile, ResolvedFile)>> {
    match (policy, ca) {
        (Some(policy), Some(ca)) => Ok(Some((policy, ca))),
        (None, None) => Ok(None),
        _ => Err(invalid(
            "Firefox autotest policy and CA must either both exist or both be absent",
        )),
    }
}

fn validate_firefox_autotest_contents(policy: &str, ca: &str) -> io::Result<()> {
    if policy != FIREFOX_AUTOTEST_POLICY {
        return Err(invalid(
            "Firefox autotest policy is not the compiled certificate policy",
        ));
    }
    if !ca.starts_with("-----BEGIN CERTIFICATE-----\n")
        || !ca.ends_with("-----END CERTIFICATE-----\n")
        || ca.matches("-----BEGIN CERTIFICATE-----").count() != 1
    {
        return Err(invalid(
            "Firefox autotest CA is not one bounded PEM certificate",
        ));
    }
    Ok(())
}

fn require_root_read_only(file: &ResolvedFile, label: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(&file.path)?;
    if !is_root_read_only(metadata.uid(), metadata.gid(), metadata.mode()) {
        return Err(invalid(format!(
            "{label} {} is not root-owned mode 0444",
            file.path.display()
        )));
    }
    Ok(())
}

fn is_root_read_only(uid: u32, gid: u32, mode: u32) -> bool {
    uid == 0 && gid == 0 && mode & 0o7777 == 0o444
}

fn is_root_executable(uid: u32, gid: u32, mode: u32) -> bool {
    uid == 0 && gid == 0 && mode & 0o7777 == 0o555
}

fn resolve_product_ca_bundle(path: &Path) -> io::Result<ResolvedFile> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("inspect application CA bundle {}: {error}", path.display()),
        )
    })?;
    if !metadata.file_type().is_symlink() {
        return Err(invalid(
            "application CA bundle is not the image's immutable store symlink",
        ));
    }
    let canonical = fs::canonicalize(path)?;
    let relative = canonical
        .strip_prefix(PACKAGE_ROOT)
        .map_err(|_| invalid("application CA bundle does not resolve into the product store"))?;
    let object = relative
        .components()
        .next()
        .ok_or_else(|| invalid("application CA bundle has no store object"))?;
    require_store_child(
        &Path::new(PACKAGE_ROOT).join(object.as_os_str()),
        "application CA bundle store object",
    )?;
    if relative.components().nth(1).is_none() {
        return Err(invalid(
            "application CA bundle resolves to a store object rather than a file",
        ));
    }
    resolved_regular(canonical, "application CA bundle", MAX_CA_BUNDLE_BYTES)
}

fn require_directory(path: &Path, label: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("inspect {label} {}: {error}", path.display()),
        )
    })?;
    if !metadata.file_type().is_dir() {
        return Err(invalid(format!(
            "{label} {} is not a directory",
            path.display()
        )));
    }
    Ok(())
}

fn canonical_directory(path: &Path, label: &str) -> io::Result<PathBuf> {
    require_directory(path, label)?;
    let canonical = fs::canonicalize(path)?;
    require_directory(&canonical, label)?;
    Ok(canonical)
}

fn physical_store_directory(
    package_root: &Path,
    logical_path: &Path,
    label: &str,
) -> io::Result<PathBuf> {
    require_store_child(logical_path, label)?;
    let name = logical_path
        .file_name()
        .ok_or_else(|| invalid(format!("{label} has no store object name")))?;
    let expected = package_root.join(name);
    let canonical = canonical_directory(&expected, label)?;
    if canonical != expected {
        return Err(invalid(format!(
            "{label} {} resolves outside the configured package root",
            expected.display()
        )));
    }
    Ok(canonical)
}

fn canonical_child_directory(parent: &Path, name: &str, label: &str) -> io::Result<PathBuf> {
    let expected = parent.join(name);
    let canonical = canonical_directory(&expected, label)?;
    if canonical != expected {
        return Err(invalid(format!(
            "{label} {} resolves outside its immutable store object",
            expected.display()
        )));
    }
    Ok(canonical)
}

/// One socket owned by the caller-selected service identity, resolved.
///
/// Checked before and after `canonicalize`, and it is worth being exact about
/// what each check does and does not buy, because a draft of this comment
/// claimed more than either delivers.
///
/// The FIRST check is the one that closes a case. `symlink_metadata` does not
/// follow the final component, so a `bus` that is a symlink to somebody else's
/// socket is seen as a link, is not a socket, and is refused here. Drop this
/// check and `canonicalize` resolves the link, the post-check sees a perfectly
/// good uid-owned socket at the far end, and the jail binds it.
///
/// The SECOND check closes no case of its own. Once the first has run there is
/// no symlink left for it to catch, and its test — type and owner — cannot tell
/// the right socket from any other socket the same uid owns. All it does is
/// narrow the window between the `symlink_metadata` lookup and `canonicalize`.
/// It is kept because narrowing that window is free and because the canonical
/// path is what gets bound, so verifying the name actually used costs nothing;
/// it is NOT a second boundary and a draft of this comment described it as one.
///
/// Neither closes a time-of-check-to-time-of-use gap. A process running as this
/// same uid that can write the runtime directory can swap the socket after both
/// checks and before the `mount`. What holds the bind to its source afterwards
/// is `require_bind_source`, which compares mount IDENTITIES out of
/// `/proc/self/mountinfo` once the bind exists rather than pathnames before it.
/// For stock service runtimes, those writers are root and the owning
/// service; human processes cannot replace the entries. Host-mode sockets,
/// including PulseAudio under XDG_RUNTIME_DIR, retain their human writer.
fn resolved_socket(path: &Path, uid: u32, what: &str) -> io::Result<PathBuf> {
    require_session_socket(path, uid, what)?;
    // Labelled rather than propagated bare. The likeliest failure on this path
    // is now "the broker has not bound yet", and `main` prints `td-jail: {e}` —
    // so a bare `ENOENT` would reach an operator as `No such file or directory`
    // with no path and no noun, ambiguous between two sockets since there are
    // two. `require_regular` and `require_directory` in this file already say
    // which thing they were looking at; this is that habit applied here.
    let path = fs::canonicalize(path)
        .map_err(|error| invalid(format!("{what} {}: {error}", path.display())))?;
    require_session_socket(&path, uid, what)?;
    Ok(path)
}

fn host_session_sockets(
    identity: (u32, u32),
    runtime_root: Option<&Path>,
) -> io::Result<(PathBuf, PathBuf, PathBuf)> {
    let runtime_root =
        runtime_root.ok_or_else(|| invalid("host mode has no validated runtime directory"))?;
    let display = env::var_os("WAYLAND_DISPLAY")
        .ok_or_else(|| invalid("host mode requires WAYLAND_DISPLAY"))?;
    let display_path = Path::new(&display);
    if display_path.components().count() != 1
        || display_path.as_os_str().is_empty()
        || display_path.as_os_str().as_bytes().len() > 255
        || display_path
            .as_os_str()
            .as_bytes()
            .iter()
            .any(|byte| byte.is_ascii_control())
    {
        return Err(invalid(
            "host WAYLAND_DISPLAY is not one bounded runtime-directory entry",
        ));
    }
    let wayland = runtime_root.join(display_path);
    require_session_socket(&wayland, identity.0, "host Wayland authority")?;
    let wayland = fs::canonicalize(&wayland).map_err(|error| {
        invalid(format!(
            "host Wayland authority {}: {error}",
            wayland.display()
        ))
    })?;
    require_session_socket(&wayland, identity.0, "host Wayland authority")?;

    let bus = runtime_root.join("bus");
    require_session_socket(&bus, identity.0, "host td-busd authority")?;
    let bus = fs::canonicalize(&bus)
        .map_err(|error| invalid(format!("host td-busd authority {}: {error}", bus.display())))?;
    require_session_socket(&bus, identity.0, "host td-busd authority")?;
    if wayland == bus {
        return Err(invalid(
            "host Wayland and td-busd authorities resolve to the same socket",
        ));
    }
    Ok((wayland, bus, runtime_root.to_path_buf()))
}

fn require_session_socket(path: &Path, uid: u32, what: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| invalid(format!("{what} {}: {error}", path.display())))?;
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err(invalid(format!(
            "{what} {} is not a socket owned by uid {uid}",
            path.display()
        )));
    }
    Ok(())
}

fn require_exact_mode(path: &Path, expected: u32, what: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| invalid(format!("{what} {}: {error}", path.display())))?;
    let actual = metadata.mode() & 0o7777;
    if actual != expected {
        return Err(invalid(format!(
            "{what} {} has mode {actual:04o}, expected {expected:04o}",
            path.display()
        )));
    }
    Ok(())
}

fn effective_identity() -> io::Result<(u32, u32)> {
    let status = read_bounded("/proc/self/status", MAX_STATUS_BYTES)?;
    Ok((status_id(&status, "Uid:")?, status_id(&status, "Gid:")?))
}

fn status_id(status: &str, key: &str) -> io::Result<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|fields| fields.split_whitespace().nth(1))
        .ok_or_else(|| invalid(format!("/proc/self/status lacks an effective {key} field")))?
        .parse()
        .map_err(|error| invalid(format!("invalid /proc/self/status {key} field: {error}")))
}

fn prepare_state(
    name: &str,
    identity: (u32, u32),
    configured_home: Option<&Path>,
    runtime_root: &Path,
) -> io::Result<StatePlan> {
    let home = match configured_home {
        Some(home) => home.to_path_buf(),
        None => passwd_home(identity.0)?,
    };
    require_owned_directory(&home, identity, false)?;
    let home = fs::canonicalize(&home)?;
    require_owned_directory(&home, identity, false)?;
    let (state_parent, state_applications) = STATE_ROOT
        .split_once('/')
        .ok_or_else(|| invalid("compiled state root is not canonical"))?;
    let td = ensure_state_component(&home, state_parent, identity, false)?;
    let applications = ensure_state_component(&td, state_applications, identity, true)?;
    let application = ensure_state_component(&applications, name, identity, true)?;
    let machine_id = ensure_application_machine_id(&application, identity)?;
    let private_home = ensure_state_component(&application, "home", identity, true)?;
    // These empty children are bind targets; persistent contents live in the
    // sibling config, cache, data, and state trees.
    ensure_state_component(&private_home, ".config", identity, true)?;
    ensure_state_component(&private_home, ".cache", identity, true)?;
    let local = ensure_state_component(&private_home, ".local", identity, true)?;
    ensure_state_component(&local, "share", identity, true)?;
    ensure_state_component(&local, "state", identity, true)?;
    let config = ensure_state_component(&application, "config", identity, true)?;
    let cache = ensure_state_component(&application, "cache", identity, true)?;
    ensure_state_component(&cache, "tmp", identity, true)?;
    let data = ensure_state_component(&application, "data", identity, true)?;
    let local_state = ensure_state_component(&application, "state", identity, true)?;
    require_owned_directory(runtime_root, identity, true)?;
    let runtime_applications =
        ensure_state_component(runtime_root, RUNTIME_ROOT_NAME, identity, true)?;
    let runtime = ensure_state_component(&runtime_applications, name, identity, true)?;
    Ok(StatePlan {
        view_policy: crate::workload_grants::ViewPolicy::for_account(
            crate::workload_accounts::Kind::Application,
            name,
        ),
        real_home: home,
        state_root: applications,
        home: private_home,
        config,
        cache,
        data,
        local_state,
        runtime,
        machine_id,
    })
}

fn ensure_application_machine_id(application: &Path, identity: (u32, u32)) -> io::Result<String> {
    let directory = File::open(application).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "open application state directory {}: {error}",
                application.display()
            ),
        )
    })?;
    File::lock(&directory).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "lock application state directory {}: {error}",
                application.display()
            ),
        )
    })?;

    let path = application.join("machine-id");
    let staged = application.join(".machine-id.tmp");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => match read_application_machine_id(&path, identity) {
            Ok(machine_id) => return Ok(machine_id),
            Err(error) => {
                if recover_published_machine_id(&path, &staged, &metadata, identity, &directory)? {
                    return read_application_machine_id(&path, identity);
                }
                return Err(error);
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("inspect application machine id {}: {error}", path.display()),
            ));
        }
    }

    remove_staged_machine_id(&staged, identity, &directory)?;
    let machine_id = mint_machine_id()?;
    let initialized = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&staged)?;
        file.write_all(machine_id.as_bytes())?;
        file.sync_all()?;
        file.set_permissions(fs::Permissions::from_mode(0o444))?;
        file.sync_all()?;
        fs::hard_link(&staged, &path)?;
        fs::remove_file(&staged)?;
        directory.sync_all()
    })();
    if let Err(error) = initialized {
        let _ = fs::remove_file(&staged);
        return Err(io::Error::new(
            error.kind(),
            format!(
                "initialize application machine id {}: {error}",
                path.display()
            ),
        ));
    }
    read_application_machine_id(&path, identity)
}

fn recover_published_machine_id(
    path: &Path,
    staged: &Path,
    metadata: &fs::Metadata,
    identity: (u32, u32),
    directory: &File,
) -> io::Result<bool> {
    if !interrupted_machine_id(metadata, identity, &[0o444]) || metadata.nlink() != 2 {
        return Ok(false);
    }
    let staged_metadata = match fs::symlink_metadata(staged) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if staged_metadata.dev() != metadata.dev()
        || staged_metadata.ino() != metadata.ino()
        || staged_metadata.nlink() != 2
        || read_application_machine_id_with_links(path, identity, 2).is_err()
    {
        return Ok(false);
    }
    fs::remove_file(staged)?;
    directory.sync_all()?;
    Ok(true)
}

fn remove_staged_machine_id(
    staged: &Path,
    identity: (u32, u32),
    directory: &File,
) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(staged) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !interrupted_machine_id(&metadata, identity, &[0o400, 0o444]) {
        return Err(invalid(format!(
            "staged application machine id {} is not an initializer-owned file",
            staged.display()
        )));
    }
    fs::remove_file(staged)?;
    directory.sync_all()
}

fn interrupted_machine_id(metadata: &fs::Metadata, identity: (u32, u32), modes: &[u32]) -> bool {
    metadata.file_type().is_file()
        && metadata.uid() == identity.0
        && metadata.gid() == identity.1
        && metadata.nlink() >= 1
        && metadata.nlink() <= 2
        && metadata.len() <= 33
        && modes.contains(&(metadata.mode() & 0o7777))
}

fn mint_machine_id() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut machine_id = String::with_capacity(33);
    for byte in bytes {
        machine_id
            .push(char::from_digit(u32::from(byte >> 4), 16).ok_or_else(|| {
                io::Error::other("machine-id high nibble is outside hexadecimal")
            })?);
        machine_id.push(
            char::from_digit(u32::from(byte & 0x0f), 16)
                .ok_or_else(|| io::Error::other("machine-id low nibble is outside hexadecimal"))?,
        );
    }
    machine_id.push('\n');
    Ok(machine_id)
}

fn read_application_machine_id(path: &Path, identity: (u32, u32)) -> io::Result<String> {
    read_application_machine_id_with_links(path, identity, 1)
}

fn read_application_machine_id_with_links(
    path: &Path,
    identity: (u32, u32),
    links: u64,
) -> io::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file()
        || metadata.uid() != identity.0
        || metadata.gid() != identity.1
        || metadata.nlink() != links
        || metadata.mode() & 0o7777 != 0o444
    {
        return Err(invalid(format!(
            "application machine id {} is not one immutable identity-owned file",
            path.display()
        )));
    }
    let text = read_bounded_path(path, 33)?;
    if !valid_machine_id(&text) {
        return Err(invalid(format!(
            "application machine id {} is not 32 lowercase hexadecimal digits",
            path.display()
        )));
    }
    Ok(text)
}

pub(crate) fn valid_machine_id(text: &str) -> bool {
    text.len() == 33
        && text.as_bytes().get(32) == Some(&b'\n')
        && text.as_bytes().get(..32).is_some_and(|id| {
            id.iter()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        })
}

fn passwd_home(application_uid: u32) -> io::Result<PathBuf> {
    let passwd = read_bounded("/etc/passwd", MAX_PASSWD_BYTES)?;
    let mut home = None;
    for line in passwd.lines() {
        let fields = line.split(':').collect::<Vec<_>>();
        if fields.len() != 7 {
            return Err(invalid("/etc/passwd contains a noncanonical row"));
        }
        let Some(uid) = fields.get(2).and_then(|value| value.parse::<u32>().ok()) else {
            return Err(invalid("/etc/passwd contains an invalid uid"));
        };
        if uid != application_uid {
            continue;
        }
        if home.is_some() {
            return Err(invalid(
                "/etc/passwd maps the application uid more than once",
            ));
        }
        let value = fields
            .get(5)
            .ok_or_else(|| invalid("/etc/passwd row has no home directory"))?;
        home = Some(PathBuf::from(value));
    }
    home.ok_or_else(|| invalid("application uid has no /etc/passwd entry"))
}

fn ensure_state_component(
    parent: &Path,
    name: &str,
    identity: (u32, u32),
    private: bool,
) -> io::Result<PathBuf> {
    let path = parent.join(name);
    let mut initialized = false;
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&path) {
                Ok(()) => initialized = true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let before = require_owned_directory_identity(&path, identity)?;
    if private || initialized {
        let directory = OpenOptions::new().read(true).open(&path)?;
        let opened = directory.metadata()?;
        if !opened.file_type().is_dir()
            || opened.uid() != identity.0
            || opened.gid() != identity.1
            || opened.dev() != before.dev()
            || opened.ino() != before.ino()
        {
            return Err(invalid(format!(
                "state directory {} changed during validation",
                path.display()
            )));
        }
        directory.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    require_owned_directory(&path, identity, private)?;
    fs::canonicalize(path)
}

fn require_owned_directory_identity(path: &Path, identity: (u32, u32)) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != identity.0
        || metadata.gid() != identity.1
    {
        return Err(invalid(format!(
            "state directory {} is not application-owned",
            path.display()
        )));
    }
    Ok(metadata)
}

fn require_owned_directory(path: &Path, identity: (u32, u32), private: bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != identity.0
        || metadata.gid() != identity.1
        || metadata.mode() & 0o022 != 0
        || (private && metadata.mode() & 0o7777 != 0o700)
    {
        return Err(invalid(format!(
            "state directory {} is not a private application-owned directory",
            path.display()
        )));
    }
    Ok(())
}

fn read_bounded(path: &str, limit: usize) -> io::Result<String> {
    read_bounded_path(Path::new(path), limit)
}

fn read_bounded_path(path: &Path, limit: usize) -> io::Result<String> {
    let file = OpenOptions::new().read(true).open(path).map_err(|error| {
        io::Error::new(error.kind(), format!("open {}: {error}", path.display()))
    })?;
    require_open_regular(&file, path)?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid(format!(
            "{} exceeds the {limit}-byte limit",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map_err(|error| invalid(format!("{} is not UTF-8: {error}", path.display())))
}

fn require_open_regular(file: &File, path: &Path) -> io::Result<()> {
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid(format!("{} is not a regular file", path.display())));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
pub(crate) fn test_parse_spec(text: &str) -> io::Result<()> {
    parse_spec(text).map(|_| ())
}

#[cfg(test)]
pub(crate) fn test_registry_entry(text: &str, selected: &str) -> io::Result<Option<PathBuf>> {
    registry_entry(text, selected)
}

/// The environment CONTRACT over a spec's own text, for the recipe check that
/// holds the engine and this crate to one value.
///
/// `test_parse_spec` is the grammar and nothing else, so a check built on it
/// alone passes while the two sides drift apart in value. This runs the same
/// `validate_environment_list` a launch runs, which is the only thing that can
/// notice.
#[cfg(test)]
pub(crate) fn test_validate_spec_environment(text: &str, uid: u32) -> io::Result<()> {
    let spec = parse_spec(text)?;
    let environment = spec
        .environment
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect::<Vec<_>>();
    let pulse_requested = spec
        .permissions
        .sockets()
        .any(|socket| socket == PermissionSocket::PulseAudio);
    validate_environment_list(
        &environment,
        uid,
        spec.loader_library_path.as_deref(),
        pulse_requested,
        false,
    )
}

#[cfg(test)]
pub(crate) fn test_limits() -> [usize; 8] {
    [
        MAX_APPLICATION_SPEC_BYTES,
        MAX_APPLICATION_TABLE_BYTES,
        MAX_APPLICATIONS,
        MAX_APPLICATION_NAME_BYTES,
        MAX_ENVIRONMENT_ENTRIES,
        MAX_ENVIRONMENT_NAME_BYTES,
        MAX_ENVIRONMENT_VALUE_BYTES,
        MAX_ENTRY_BYTES,
    ]
}

#[cfg(test)]
pub(crate) fn test_validate_application_name(name: &str) -> io::Result<()> {
    validate_application_name(name)
}

#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod grant_temp;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::permissions::PermissionSocket;
    use crate::workload_accounts::Kind;
    const APPLICATION_VIEW: (
        crate::workload_grants::ViewPolicy,
        crate::workload_grants::Access,
    ) = (
        crate::workload_grants::ViewPolicy::for_kind(Kind::Application),
        crate::workload_grants::Access::ReadWrite,
    );
    use std::ops::Deref;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn selected_account_home_resolves_to_its_own_mount_identity() {
        let mounts = "1 0 0:1 / / rw - erofs none rw\n2 1 0:9 /@var /var rw,nosuid,nodev - btrfs none rw\n3 2 0:9 /@var/home/alice/Downloads /var/lib/td/applications/65536/Downloads rw,nosuid,nodev,noexec - btrfs none rw\n";
        let view = Path::new("/var/lib/td/applications/65536/Downloads");
        for name in ["alice", "tester"] {
            let account = crate::primary_account::parse(&format!(
                "{name}:x:1000:1000:human:/home/{name}:/bin/sh\n"
            ))
            .unwrap();
            let source =
                mount_identity_for_path(mounts, &account.persistent_home().join("Downloads"))
                    .unwrap();
            assert_eq!(source.device, "0:9");
            assert_eq!(
                source.root,
                Path::new(&format!("/@var/home/{name}/Downloads"))
            );
            let admitted = projection_identity(
                mounts,
                view,
                &account,
                Path::new("Downloads"),
                APPLICATION_VIEW,
            );
            if name == "alice" {
                assert_eq!(admitted.unwrap(), source);
            } else {
                assert!(admitted.is_err());
            }
        }
    }

    /// A personal application's grant of the human's `Downloads` is not
    /// refused because root also publishes a view of that directory for
    /// Firefox below the reserved `/var/lib/td`; the table is a stock boot's.
    #[test]
    fn a_projection_of_the_home_into_a_reserved_tree_does_not_reserve_it() {
        let stock = "\
23 24 0:19 / /run/td-volume ro,nosuid,nodev,noexec,relatime - btrfs none rw\n\
22 2 7:0 / / ro,relatime - erofs /dev/loop0 ro\n\
25 22 0:19 /@var /var rw,nosuid,nodev,relatime - btrfs none rw\n\
24 22 0:22 / /run rw,relatime - tmpfs tmpfs rw,mode=755\n\
21 22 0:18 / /tmp rw,relatime - tmpfs tmpfs rw\n\
33 25 0:19 /@var/home/timmy/Downloads /var/td-portal-files/1000/Downloads ro,nosuid,nodev,noexec,relatime,idmapped - btrfs none rw\n\
34 25 0:19 /@var/lib/td/applications/65536/Opened /var/td-portal-files/1000/Opened rw,nosuid,nodev,noexec,relatime,idmapped - btrfs none rw\n\
35 25 0:19 /@var/home/timmy/Downloads /var/lib/td/grant-views/65536/0 rw,nosuid,nodev,noexec,relatime,idmapped - btrfs none rw\n";
        let home = Path::new("/var/home/timmy");
        let reserved = [
            home.join(".td/app"),
            home.join(".td"),
            home.join(".local/share/flatpak"),
            PathBuf::from("/run"),
            PathBuf::from("/tmp"),
            PathBuf::from("/var/lib/td"),
        ];
        let home_roots = [PathBuf::from("/var/home")];
        let source = home.join("Downloads");
        let admit = |mounts: &str| {
            let allowed = mount_identity_for_path(mounts, home).unwrap();
            let reserved_mounts = grant_reserved_mounts(mounts, &reserved, &allowed).unwrap();
            require_grant_mount_identities(
                &source,
                &mount_tree_identities(mounts, &source).unwrap(),
                &reserved_mounts,
                &allowed,
                &mount_identities_for_roots(mounts, &home_roots).unwrap(),
                &mount_tree_identities(mounts, home).unwrap(),
                &mount_identities_outside_allowed_home(mounts, &home_roots, home).unwrap(),
            )
        };
        admit(stock).unwrap();
        // Every reserved mount but the projection stays reserved, and the
        // unfiltered set refuses the grant as the stock boot did.
        let allowed = mount_identity_for_path(stock, home).unwrap();
        let mut unfiltered = mount_identities_for_roots(stock, &reserved).unwrap();
        let projection = MountIdentity {
            device: "0:19".into(),
            root: "/@var/home/timmy/Downloads".into(),
        };
        let error = require_grant_mount_identities(
            &source,
            &BTreeSet::from([projection.clone()]),
            &unfiltered,
            &allowed,
            &mount_identities_for_roots(stock, &home_roots).unwrap(),
            &mount_tree_identities(stock, home).unwrap(),
            &mount_identities_outside_allowed_home(stock, &home_roots, home).unwrap(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.ends_with("aliases a reserved mount identity 0:19:/@var/home/timmy/Downloads")
        );
        assert!(unfiltered.remove(&projection));
        assert_eq!(
            grant_reserved_mounts(stock, &reserved, &allowed).unwrap(),
            unfiltered
        );
        // A reserved tree's view of the home's own reserved state or an
        // ancestor of it (`.local` above the flatpak root), of the home
        // itself or of anything outside it stays reserved, and a grant
        // carrying such a mount below it is refused.
        for shown in [
            "/@var/home/timmy/.td",
            "/@var/home/timmy/.td/app/mail",
            "/@var/home/timmy/.local",
            "/@var/home/timmy",
            "/@var",
            "/",
        ] {
            let aliased = format!(
                "{stock}36 25 0:19 {shown} /var/lib/td/applications/65537/alias rw,nosuid,nodev - btrfs none rw\n\
                 37 25 0:19 {shown} /var/home/timmy/Downloads/alias rw,nosuid,nodev - btrfs none rw\n"
            );
            let view = mount_identity_for_path(
                &aliased,
                Path::new("/var/lib/td/applications/65537/alias"),
            )
            .unwrap();
            assert_eq!(view.root, Path::new(shown));
            assert!(grant_reserved_mounts(&aliased, &reserved, &allowed)
                .unwrap()
                .contains(&view));
            let error = admit(&aliased).unwrap_err().to_string();
            assert!(
                error.contains("aliases a reserved mount"),
                "{shown}: {error}"
            );
        }
    }

    /// Mount roots nest by their bytes; a root that is not plain, as a
    /// removed one's `PATH//deleted`, is never inside another and never
    /// apart from it.
    #[test]
    fn mount_roots_nest_bytewise_and_an_irregular_root_admits_nothing() {
        let path = Path::new;
        assert!(root_within(path("/a/b"), path("/a")));
        assert!(root_within(path("/a"), path("/a")));
        assert!(root_within(path("/a"), path("/")));
        assert!(!root_within(path("/ab"), path("/a")));
        assert!(!root_within(path("/a"), path("/a/b")));
        assert!(!root_may_be_within(path("/ab"), path("/a")));
        for irregular in ["/a//deleted", "/a/./b", "/a/../b", "/a/", "a/b", ""] {
            assert!(!root_within(path(irregular), path("/a")), "{irregular}");
            assert!(!root_within(path("/a/b"), path(irregular)), "{irregular}");
            assert!(
                root_may_be_within(path(irregular), path("/a")),
                "{irregular}"
            );
        }
        let identity = |root: &str| MountIdentity {
            device: "0:9".into(),
            root: root.into(),
        };
        // Identities compare by bytes: a removed directory is not its live
        // namesake, and a set keeps both.
        assert_ne!(identity("/a//deleted"), identity("/a/deleted"));
        assert_eq!(
            BTreeSet::from([identity("/a//deleted"), identity("/a/deleted")]).len(),
            2
        );
        assert!(mount_identities_overlap(
            &identity("/x//deleted"),
            &identity("/y")
        ));
        assert!(!mount_identities_overlap(
            &identity("/x/a"),
            &identity("/y")
        ));
        // A removed mount inside a view is not inside its directory.
        let projection = identity("/@var/home/alice/Downloads");
        assert!(require_projection_mounts(
            &BTreeSet::from([
                projection.clone(),
                identity("/@var/home/alice/Downloads//deleted")
            ]),
            &projection,
            &BTreeSet::new()
        )
        .is_err());
    }

    /// td-jail admits a view by the derivation td-authd published it by:
    /// on the stock layout the home is a plain directory below the `/var`
    /// subvolume's mount, and both name its offset (td-authd's
    /// `the_derivation_keeps_the_homes_offset_below_its_mount` holds the
    /// same literal). What the table refuses, td-jail refuses too.
    #[test]
    fn a_view_identity_is_the_one_td_authd_publishes_by() {
        let stock = "22 1 0:19 /@ / rw,relatime shared:1 - btrfs /dev/vda2 rw\n\
                     25 22 0:19 /@var /var rw,relatime shared:2 - btrfs /dev/vda2 rw\n";
        let home = Path::new("/var/home/alice");
        let identity =
            human_source_identity(stock, home, Path::new("Downloads"), APPLICATION_VIEW).unwrap();
        assert_eq!(
            identity,
            crate::mount_identity::human_source_identity(stock, home, Path::new("Downloads"))
                .unwrap()
        );
        assert_eq!(identity.device, "0:19");
        assert_eq!(
            identity.root.as_os_str().as_bytes(),
            b"/@var/home/alice/Downloads"
        );
        for refused in [".td-update", ".config/foo", ".local/bin", ".gnupg"] {
            assert!(
                human_source_identity(stock, home, Path::new(refused), APPLICATION_VIEW).is_err(),
                "{refused}"
            );
        }
    }

    /// The account reads its manifest through a view directory it may
    /// search but not list (0710 root:UID in production; 0100 here, where
    /// the test's user owns it): every directory is held by `O_PATH`, so
    /// the read succeeds without read permission on the directory.
    #[test]
    fn a_manifest_is_read_through_a_directory_the_account_cannot_list() {
        let guard = super::grant_temp::TempDir::new("authority-views").unwrap();
        let state = guard.path().join("state");
        let account = state.join("grant-views/65536");
        fs::create_dir_all(&account).unwrap();
        for directory in [state.clone(), state.join("grant-views")] {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manifest = account.join("manifest");
        fs::write(&manifest, "td-grant-views-v1\n2\trw\tDownloads\n").unwrap();
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o640)).unwrap();
        let shown = fs::symlink_metadata(&manifest).unwrap();
        let owner = ((shown.uid(), shown.gid()), shown.gid());
        let read = |mode: u32| {
            fs::set_permissions(&account, fs::Permissions::from_mode(mode)).unwrap();
            let result = read_view_manifest_at(
                &state,
                65536,
                owner,
                mode,
                crate::workload_grants::ViewPolicy::for_kind(Kind::Application),
            );
            fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
            result
        };
        // The jail ships on GNU. On the musl recipe host std masks
        // O_PATH out of custom_flags with O_ACCMODE. Probe separately
        // so a toolchain preserving O_PATH must pass the full test.
        let masked = if cfg!(target_env = "musl") && shown.uid() != 0 {
            fs::set_permissions(&account, fs::Permissions::from_mode(0o100)).unwrap();
            let probe = OpenOptions::new()
                .read(true)
                .custom_flags(O_PATH)
                .open(&account);
            fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
            matches!(probe, Err(e) if e.kind() == io::ErrorKind::PermissionDenied)
        } else {
            false
        };
        for mode in [0o100, 0o710] {
            let result = read(mode);
            if masked && mode == 0o100 {
                assert_eq!(
                    result.err().map(|e| e.kind()),
                    Some(io::ErrorKind::PermissionDenied)
                );
                continue;
            }
            let listed = result.unwrap().unwrap();
            assert_eq!(listed.views().len(), 1, "{mode:o}");
            assert_eq!(
                listed.views().first().map(|view| view.path.as_str()),
                Some("Downloads")
            );
        }
        // A directory the account cannot even search holds no manifest it
        // can read (root's override aside).
        if owner.0 .0 != 0 {
            assert!(read(0o000).is_err());
        }
        // A mode other than the one required, another owner, and no
        // manifest or no account directory.
        fs::set_permissions(&account, fs::Permissions::from_mode(0o710)).unwrap();
        assert!(read_view_manifest_at(
            &state,
            65536,
            owner,
            0o750,
            crate::workload_grants::ViewPolicy::for_kind(Kind::Application)
        )
        .is_err());
        assert!(read_view_manifest_at(
            &state,
            65536,
            (owner.0, owner.1.wrapping_add(1)),
            0o710,
            crate::workload_grants::ViewPolicy::for_kind(Kind::Application)
        )
        .is_err());
        assert!(read_view_manifest_at(
            &state,
            65537,
            owner,
            0o710,
            crate::workload_grants::ViewPolicy::for_kind(Kind::Application)
        )
        .unwrap()
        .is_none());
        // td-agent's own trees: a workspace's manifest lists them, no other
        // kind's does.
        fs::write(
            &manifest,
            "td-grant-views-v1\n0\trw\t.local/share/td-agent/ws/w/r.git\n",
        )
        .unwrap();
        for kind in [Kind::Application, Kind::Sandbox] {
            assert!(read_view_manifest_at(
                &state,
                65536,
                owner,
                0o710,
                crate::workload_grants::ViewPolicy::for_kind(kind)
            )
            .is_err());
        }
        let listed = read_view_manifest_at(
            &state,
            65536,
            owner,
            0o710,
            crate::workload_grants::ViewPolicy::for_kind(Kind::Workspace),
        )
        .unwrap()
        .unwrap();
        assert_eq!(listed.views().len(), 1);
        fs::remove_file(&manifest).unwrap();
        assert!(read(0o710).unwrap().is_none());
        let missing = read(0o100);
        if masked {
            assert_eq!(
                missing.err().map(|e| e.kind()),
                Some(io::ErrorKind::PermissionDenied)
            );
        } else {
            assert!(missing.unwrap().is_none());
        }
        fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Only the account and root may read which views it holds, and only
    /// root writes the list.
    #[test]
    fn a_view_manifest_is_one_private_file_of_root_and_the_account() {
        use std::os::unix::fs::symlink;
        let guard = super::grant_temp::TempDir::new("authority-manifest").unwrap();
        let path = guard.path().join("manifest");
        fs::write(&path, "td-grant-views-v1\n").unwrap();
        let metadata = |path: &Path| fs::symlink_metadata(path).unwrap();
        let shown = metadata(&path);
        let owner = (shown.uid(), shown.gid());
        for (mode, admitted) in [
            (0o640, true),
            (0o644, false),
            (0o660, false),
            (0o600, false),
            (0o4640, false),
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                require_manifest_shape(&metadata(&path), owner).is_ok(),
                admitted,
                "{mode:o}"
            );
        }
        for other in [
            (owner.0.wrapping_add(1), owner.1),
            (owner.0, owner.1.wrapping_add(1)),
        ] {
            assert!(require_manifest_shape(&metadata(&path), other).is_err());
        }
        let linked = guard.path().join("linked");
        fs::hard_link(&path, &linked).unwrap();
        assert!(require_manifest_shape(&metadata(&path), owner).is_err());
        fs::remove_file(&linked).unwrap();
        symlink("manifest", &linked).unwrap();
        assert!(require_manifest_shape(&metadata(&linked), owner).is_err());
        fs::write(
            &path,
            "x".repeat(crate::workload_grants::MAX_MANIFEST_BYTES + 1),
        )
        .unwrap();
        assert!(require_manifest_shape(&metadata(&path), owner).is_err());
    }

    /// td-jail binds a view only as the manifest lists it: one mount at
    /// its path with the entry's access, nosuid, nodev, noexec and its
    /// idmap, showing the human's directory and nothing beside it.
    #[test]
    fn a_granted_view_is_admitted_only_as_its_manifest_lists_it() {
        use crate::workload_grants::{Access, View};
        let account =
            crate::primary_account::parse("alice:x:1000:1000:human:/home/alice:/bin/sh\n").unwrap();
        let base = "\
22 2 7:0 / / ro,relatime - erofs /dev/loop0 ro\n\
24 22 0:22 / /run rw,relatime - tmpfs tmpfs rw,mode=755\n\
25 22 0:19 /@var /var rw,nosuid,nodev,relatime - btrfs none rw\n";
        let view = Path::new("/var/lib/td/grant-views/65536/0");
        let published = |options: &str, shown: &str| {
            format!(
                "{base}35 25 0:19 {shown} {} {options} - btrfs none rw\n",
                view.display()
            )
        };
        let rw = "rw,nosuid,nodev,noexec,relatime,idmapped";
        let ro = "ro,nosuid,nodev,noexec,relatime,idmapped";
        let entry = |access, path: &str| View {
            index: 0,
            access,
            path: path.into(),
        };
        let downloads = entry(Access::ReadWrite, "Downloads");
        let documents = entry(Access::ReadOnly, "Documents");
        let none = BTreeSet::new();
        let shown = MountIdentity {
            device: "0:19".into(),
            root: "/@var/home/alice/Downloads".into(),
        };
        let one = published(rw, "/@var/home/alice/Downloads");
        assert_eq!(
            admit_view(
                &one,
                view,
                &downloads,
                &account,
                &none,
                ViewPlacement::Application(APPLICATION_VIEW.0)
            )
            .unwrap(),
            BTreeSet::from([shown.clone()])
        );
        admit_view(
            &published(ro, "/@var/home/alice/Documents"),
            view,
            &documents,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0),
        )
        .unwrap();
        // The access must be the entry's, both ways.
        assert!(admit_view(
            &published(rw, "/@var/home/alice/Documents"),
            view,
            &documents,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        assert!(admit_view(
            &published(ro, "/@var/home/alice/Downloads"),
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        for missing in ["nosuid", "nodev", "noexec", "idmapped"] {
            let options = rw
                .split(',')
                .filter(|option| *option != missing)
                .collect::<Vec<_>>()
                .join(",");
            assert!(
                admit_view(
                    &published(&options, "/@var/home/alice/Downloads"),
                    view,
                    &downloads,
                    &account,
                    &none,
                    ViewPlacement::Application(APPLICATION_VIEW.0)
                )
                .is_err(),
                "{missing}"
            );
        }
        // Unpublished, stacked, another directory, another view's path.
        assert!(admit_view(
            base,
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        let stacked = format!(
            "{one}36 35 0:19 /@var/home/alice/Downloads {} {rw} - btrfs none rw\n",
            view.display()
        );
        assert!(admit_view(
            &stacked,
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        assert!(admit_view(
            &published(rw, "/@var/home/alice/src"),
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        assert!(admit_view(
            &one,
            Path::new("/var/lib/td/grant-views/65536/1"),
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        // A mount below the view that is not the human's directory, and a
        // reserved mount the directory lies in.
        let nested = format!(
            "{one}36 35 0:30 / {}/x rw,nosuid,nodev,noexec - tmpfs tmpfs rw\n",
            view.display()
        );
        assert!(admit_view(
            &nested,
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        assert!(admit_view(
            &one,
            view,
            &downloads,
            &account,
            &BTreeSet::from([shown]),
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        // A sandbox's or workspace's view is executable: admitted without
        // noexec only where the placement says so, and never with it,
        // which stage 2 would refuse; an application's must carry it.
        let executable = published(
            "rw,nosuid,nodev,relatime,idmapped",
            "/@var/home/alice/Downloads",
        );
        assert!(admit_view(
            &executable,
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
        assert!(admit_view(
            &executable,
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Workspace(Kind::Sandbox)
        )
        .is_ok());
        assert!(admit_view(
            &one,
            view,
            &downloads,
            &account,
            &none,
            ViewPlacement::Workspace(Kind::Sandbox)
        )
        .is_err());
        for missing in ["nosuid", "nodev", "idmapped", "rw"] {
            let options = "rw,nosuid,nodev,relatime,idmapped"
                .split(',')
                .filter(|option| *option != missing)
                .collect::<Vec<_>>()
                .join(",");
            assert!(
                admit_view(
                    &published(&options, "/@var/home/alice/Downloads"),
                    view,
                    &downloads,
                    &account,
                    &none,
                    ViewPlacement::Workspace(Kind::Sandbox)
                )
                .is_err(),
                "{missing}"
            );
        }
        assert!(!ViewPlacement::Application(APPLICATION_VIEW.0).executable());
        assert!(ViewPlacement::Workspace(crate::workload_accounts::Kind::Sandbox).executable());
        // An application's view lies below its private home, a workspace's
        // at the human's own path.
        assert_eq!(
            ViewPlacement::Application(APPLICATION_VIEW.0).target(&account, "src/x"),
            Path::new("/home/td/src/x")
        );
        assert_eq!(
            ViewPlacement::Workspace(crate::workload_accounts::Kind::Workspace)
                .target(&account, "src/x"),
            Path::new("/var/home/alice/src/x")
        );
        // A workspace launch examines only the views its lines name: one
        // another running instance holds, released or not yet published,
        // is passed over.
        let listed = crate::workload_grants::Manifest::parse_for(
            Kind::Workspace,
            "td-grant-views-v1\n0\trw\tsrc\n1\tro\tgone\n2\trw\tnew\n",
        )
        .unwrap();
        let placement = ViewPlacement::Workspace(Kind::Workspace);
        let named = |target: &Path| target == Path::new("/var/home/alice/src");
        let chosen = {
            let allow = |n| crate::allocation::Alloc::new(n);
            assert_eq!(
                wanted_views(&allow(0), &listed, placement, &account, &named)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::OutOfMemory
            );
            assert!(
                wanted_views(&allow(0), &listed, placement, &account, &|_| false)
                    .unwrap()
                    .is_empty()
            );
            wanted_views(&allow(1), &listed, placement, &account, &named).unwrap()
        };
        let chosen: Vec<(usize, &Path)> = chosen
            .iter()
            .map(|(entry, target)| (entry.index, target.as_path()))
            .collect();
        assert_eq!(chosen, [(0, Path::new("/var/home/alice/src"))]);
        assert_eq!(
            wanted_views(
                &crate::allocation::Alloc::new(3),
                &listed,
                placement,
                &account,
                &|_| true
            )
            .unwrap()
            .len(),
            3
        );
        // Only the filter stands between the manifest and admission.
        let views = include_str!("authority.rs")
            .split("fn manifest_views(")
            .nth(1)
            .unwrap();
        assert!(
            views
                .find("wanted_views(admission, &manifest, placement, &account, wanted)?")
                .unwrap()
                < views.find("admit_view(").unwrap()
        );
        // A tree the jail's private home reserves is no target.
        assert!(admit_view(
            &published(rw, "/@var/home/alice/.cache/x"),
            view,
            &entry(Access::ReadWrite, ".cache/x"),
            &account,
            &none,
            ViewPlacement::Application(APPLICATION_VIEW.0)
        )
        .is_err());
    }

    #[test]
    fn configuration_views_require_the_named_application_and_the_human_source() {
        use crate::workload_grants::{Access, View, ViewPolicy};
        let account =
            crate::primary_account::parse("alice:x:1000:1000:human:/home/alice:/bin/sh\n").unwrap();
        let view = Path::new("/var/lib/td/grant-views/65537/0");
        for (name, path) in [("mail", ".config/td-mail"), ("news", ".config/td-news")] {
            let entry = View {
                index: 0,
                access: Access::ReadWrite,
                path: path.into(),
            };
            let mounts = format!("22 2 7:0 / / ro,relatime - erofs /dev/loop0 ro\n25 22 0:19 /@var /var rw,nosuid,nodev,relatime - btrfs none rw\n35 25 0:19 /@var/home/alice/{path} {} rw,nosuid,nodev,noexec,idmapped - btrfs none rw\n", view.display());
            let placement =
                ViewPlacement::Application(ViewPolicy::for_account(Kind::Application, name));
            require_grant_target(&placement.target(&account, path)).unwrap();
            admit_view(&mounts, view, &entry, &account, &BTreeSet::new(), placement).unwrap();
            for other in ["firefox", if name == "mail" { "news" } else { "mail" }] {
                assert!(admit_view(
                    &mounts,
                    view,
                    &entry,
                    &account,
                    &BTreeSet::new(),
                    ViewPlacement::Application(ViewPolicy::for_account(Kind::Application, other))
                )
                .is_err());
            }
            assert!(admit_view(
                &mounts.replace("/home/alice/", "/home/other/"),
                view,
                &entry,
                &account,
                &BTreeSet::new(),
                placement
            )
            .is_err());
            assert!(admit_view(
                &mounts.replace(",noexec", ""),
                view,
                &entry,
                &account,
                &BTreeSet::new(),
                placement
            )
            .is_err());
        }
    }

    /// Identity validation must use the same kind/access policy as the
    /// manifest. The generic human-directory validator refuses these
    /// reserved paths even when root correctly published their views.
    #[test]
    fn workspace_view_identity_admits_only_its_exact_agent_trees() {
        use crate::workload_grants::{Access, View};
        let account =
            crate::primary_account::parse("alice:x:1000:1000:human:/home/alice:/bin/sh\n").unwrap();
        let base = "22 1 0:19 /@ / rw - btrfs none rw\n25 22 0:19 /@var /var rw,nosuid,nodev - btrfs none rw\n";
        let view = Path::new("/var/lib/td/grant-views/98304/0");
        let admitted = |path: &str, access: Access, kind: Kind| {
            let noexec = if kind == Kind::Application {
                ",noexec"
            } else {
                ""
            };
            let mounts = format!(
                "{base}35 25 0:19 /@var/home/alice/{path} {} {},nosuid,nodev,idmapped{noexec} - btrfs none rw\n",
                view.display(), access.as_str(),
            );
            let placement = if kind == Kind::Application {
                ViewPlacement::Application(APPLICATION_VIEW.0)
            } else {
                ViewPlacement::Workspace(kind)
            };
            admit_view(
                &mounts,
                view,
                &View {
                    index: 0,
                    access,
                    path: path.into(),
                },
                &account,
                &BTreeSet::new(),
                placement,
            )
        };
        let objects = ".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef/review/review.git/objects";
        for (path, access) in [
            (
                ".local/state/td-agent/review-runs/review-1/source",
                Access::ReadWrite,
            ),
            (
                ".local/state/td-agent/review-runs/review-1/source",
                Access::ReadOnly,
            ),
            (
                ".local/state/td-agent/review-runs/review-1/repository.git",
                Access::ReadWrite,
            ),
            (
                ".local/state/td-agent/review-runs/review-1/repository.git",
                Access::ReadOnly,
            ),
            (
                ".local/state/td-agent/review-runs/review-1/scratch",
                Access::ReadWrite,
            ),
            (objects, Access::ReadOnly),
            (".local/share/td-agent/ws/work/repo.git", Access::ReadWrite),
            (
                ".local/share/td-agent/store/repo.git/objects",
                Access::ReadOnly,
            ),
        ] {
            assert_eq!(
                admitted(path, access, Kind::Workspace).unwrap(),
                BTreeSet::from([MountIdentity {
                    device: "0:19".into(),
                    root: format!("/@var/home/alice/{path}").into()
                }])
            );
            for kind in [Kind::Application, Kind::Sandbox] {
                assert!(admitted(path, access, kind).is_err(), "{kind:?}: {path}");
            }
        }
        assert!(admitted(objects, Access::ReadWrite, Kind::Workspace).is_err());
        for path in [
            ".local/state/td-agent/review-runs/review-1",
            ".local/state/td-agent/review-runs/review-1/source/child",
            ".local/state/td-agent/review-slots/review-1",
            ".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef/review/review.git",
            ".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef/review/review.git/config",
            ".config/td-agent",
        ] {
            for access in [Access::ReadOnly, Access::ReadWrite] {
                assert!(admitted(path, access, Kind::Workspace).is_err(), "{path}");
            }
        }
    }

    #[test]
    fn human_projection_cannot_smuggle_sibling_or_reserved_mounts() {
        let identity = |device: &str, path: &str| MountIdentity {
            device: device.into(),
            root: path.into(),
        };
        let projection = identity("0:9", "/@var/home/tester/Downloads");
        let backing = BTreeSet::from([identity("0:9", "/")]);
        assert!(require_projection_mounts(
            &BTreeSet::from([projection.clone()]),
            &projection,
            &backing
        )
        .is_ok());
        let child = identity("0:9", "/@var/home/tester/Downloads/nested");
        assert!(
            require_projection_mounts(&BTreeSet::from([child.clone()]), &projection, &backing)
                .is_ok()
        );
        for wrong in [
            identity("0:9", "/@var/lib/td/secrets"),
            identity("0:9", "/@var/home/tester/src"),
            identity("0:8", "/@var/home/tester/Downloads"),
            identity("0:9", "/@var/home/tester"),
        ] {
            assert!(require_projection_mounts(
                &BTreeSet::from([projection.clone(), wrong]),
                &projection,
                &backing
            )
            .is_err());
        }
        for protected in [projection.clone(), child] {
            assert!(require_projection_mounts(
                &BTreeSet::from([projection.clone()]),
                &projection,
                &BTreeSet::from([protected])
            )
            .is_err());
        }

        // The view's source identity is derived from the mount covering the
        // human's home; nothing is mounted at the source. Views of any other
        // tree, and views of a mount stacked over the source, are refused.
        let account =
            crate::primary_account::parse("alice:x:1000:1000:human:/home/alice:/bin/sh\n").unwrap();
        let base = "\
22 2 7:0 / / ro,relatime - erofs /dev/loop0 ro\n\
24 22 0:22 / /run rw,relatime - tmpfs tmpfs rw,mode=755\n\
23 24 0:19 / /run/td-volume ro,nosuid,nodev,noexec,relatime - btrfs none rw\n\
25 22 0:19 /@var /var rw,nosuid,nodev,relatime - btrfs none rw\n";
        let view = Path::new("/var/lib/td/applications/65536/Downloads");
        let published = |extra: &str, device: &str, shown: &str| {
            format!(
                "{base}{extra}35 25 {device} {shown} {} rw,nosuid,nodev,noexec,relatime,idmapped - btrfs none rw\n",
                view.display()
            )
        };
        let downloads = Path::new("Downloads");
        let admitted = projection_identity(
            &published("", "0:19", "/@var/home/alice/Downloads"),
            view,
            &account,
            downloads,
            APPLICATION_VIEW,
        )
        .unwrap();
        assert_eq!(admitted, identity("0:19", "/@var/home/alice/Downloads"));
        // A home on a mount of its own is that mount's directory, and the
        // directory the mount hides is not the human's.
        let own = "26 25 0:19 /@alice /var/home/alice rw,nosuid,nodev - btrfs none rw\n";
        assert_eq!(
            projection_identity(
                &published(own, "0:19", "/@alice/Downloads"),
                view,
                &account,
                downloads,
                APPLICATION_VIEW
            )
            .unwrap(),
            identity("0:19", "/@alice/Downloads")
        );
        assert!(projection_identity(
            &published(own, "0:19", "/@var/home/alice/Downloads"),
            view,
            &account,
            downloads,
            APPLICATION_VIEW
        )
        .is_err());
        for (device, shown) in [
            ("0:19", "/@var/home/alice/src"),
            ("0:19", "/@var/home/alice"),
            ("0:19", "/@var/home/alice/Downloads/nested"),
            ("0:19", "/@var/home/bob/Downloads"),
            ("0:19", "/@var/home/alice/.td"),
            ("0:19", "/@var/lib/td/secrets"),
            ("0:19", "/"),
            ("0:8", "/@var/home/alice/Downloads"),
            // The source renamed away after its view was published, and the
            // source removed (the kernel's spelling of a deleted root).
            ("0:19", "/@var/home/alice/old"),
            ("0:19", "/@var/home/alice/Downloads//deleted"),
        ] {
            assert!(
                projection_identity(
                    &published("", device, shown),
                    view,
                    &account,
                    downloads,
                    APPLICATION_VIEW
                )
                .is_err(),
                "{device} {shown}"
            );
        }
        // A removed `Downloads` is refused even where the declared directory
        // is a child named `deleted`, which Path equality cannot tell apart.
        assert!(projection_identity(
            &published("", "0:19", "/@var/home/alice/Downloads//deleted"),
            view,
            &account,
            Path::new("Downloads/deleted"),
            APPLICATION_VIEW
        )
        .is_err());
        assert!(projection_identity(
            &published("", "0:19", "/@var/home/alice/Downloads/deleted"),
            view,
            &account,
            Path::new("Downloads/deleted"),
            APPLICATION_VIEW
        )
        .is_ok());
        // Mounts at the home or above it are its covering mount: the topmost
        // of two stacked at the home, or one stacked at an ancestor.
        for (covering, admitted, hidden) in [
            (
                "26 25 0:19 /@alice /var/home/alice rw,nosuid,nodev - btrfs none rw\n\
                 27 26 0:30 /two /var/home/alice rw,nosuid,nodev - btrfs other rw\n",
                ("0:30", "/two/Downloads"),
                ("0:19", "/@alice/Downloads"),
            ),
            (
                "26 25 0:40 /homes /var/home rw,nosuid,nodev - btrfs homes rw\n",
                ("0:40", "/homes/alice/Downloads"),
                ("0:19", "/@var/home/alice/Downloads"),
            ),
        ] {
            assert_eq!(
                projection_identity(
                    &published(covering, admitted.0, admitted.1),
                    view,
                    &account,
                    downloads,
                    APPLICATION_VIEW
                )
                .unwrap(),
                identity(admitted.0, admitted.1)
            );
            assert!(projection_identity(
                &published(covering, hidden.0, hidden.1),
                view,
                &account,
                downloads,
                APPLICATION_VIEW
            )
            .is_err());
        }
        // A home whose covering mount's root was removed derives
        // `/@alice//deleted/Downloads`, which no view of a live directory
        // named `deleted` may match.
        assert!(projection_identity(
            &published(
                "26 25 0:19 /@alice//deleted /var/home/alice rw,nosuid,nodev - btrfs none rw\n",
                "0:19",
                "/@alice/deleted/Downloads"
            ),
            view,
            &account,
            downloads,
            APPLICATION_VIEW
        )
        .is_err());
        // A directory deeper below the home: a mount at an intermediate
        // directory does not stand in for the home's tree.
        let music = Path::new("Music/new");
        let intermediate = "26 25 0:30 / /var/home/alice/Music rw,nosuid,nodev - tmpfs tmpfs rw\n";
        for extra in ["", intermediate] {
            assert_eq!(
                projection_identity(
                    &published(extra, "0:19", "/@var/home/alice/Music/new"),
                    view,
                    &account,
                    music,
                    APPLICATION_VIEW
                )
                .unwrap(),
                identity("0:19", "/@var/home/alice/Music/new")
            );
        }
        assert!(projection_identity(
            &published(intermediate, "0:30", "/new"),
            view,
            &account,
            music,
            APPLICATION_VIEW
        )
        .is_err());
        // A mount stacked over the source is not the human's directory,
        // whether another filesystem or another tree of the same one.
        for (stacked, device, root) in [
            (
                "26 25 0:30 / /var/home/alice/Downloads rw,nosuid,nodev - tmpfs tmpfs rw\n",
                "0:30",
                "/",
            ),
            (
                "26 25 0:19 /@var/lib/td/secrets /var/home/alice/Downloads rw,nosuid,nodev - btrfs none rw\n",
                "0:19",
                "/@var/lib/td/secrets",
            ),
        ] {
            let mounts = published(stacked, device, root);
            assert_eq!(
                mount_identity_for_path(&mounts, Path::new("/var/home/alice/Downloads")).unwrap(),
                identity(device, root)
            );
            assert!(
                projection_identity(&mounts, view, &account, downloads, APPLICATION_VIEW).is_err(),
                "{stacked}"
            );
        }
        for relative in [
            "",
            "/Downloads",
            "../Downloads",
            "Downloads/../.td",
            "./Downloads",
            "Downloads/",
            "Downloads//x",
            "Downloads/.",
            "a/./b",
            "a//b",
            "a\0b",
            "a\tb",
        ] {
            assert!(
                human_source_identity(
                    base,
                    Path::new("/var/home/alice"),
                    Path::new(relative),
                    APPLICATION_VIEW
                )
                .is_err(),
                "{relative:?}"
            );
        }
        // The grant table's one validator decides (its own tests hold its
        // bounds): a reserved tree of the home is no human directory here.
        for reserved in [".ssh", ".td/app", ".config/td-mail", ".local"] {
            assert!(
                human_source_identity(
                    base,
                    Path::new("/var/home/alice"),
                    Path::new(reserved),
                    APPLICATION_VIEW
                )
                .is_err(),
                "{reserved}"
            );
        }
        assert!(private_application_home(Path::new(
            "/var/lib/td/applications/65536"
        )));
        for path in [
            "/var/lib/td/applications/065536",
            "/var/lib/td/applications/1000",
            "/var/lib/td/applications/65536/child",
            "/var/lib/td/applications/65536/",
            "/tmp/65536",
        ] {
            assert!(!private_application_home(Path::new(path)));
        }
    }

    #[test]
    fn mail_and_news_have_distinct_account_runtimes_and_refuse_the_human() {
        let policy = crate::app_policy::Policy::from_tables(
            "td-bus-applications-v2\t1000\nfirefox\tservice\t\nmail\tservice\t\nnews\tservice\t\n",
            LEDGER,
        )
        .unwrap();
        for (name, assigned) in [("mail", 65537), ("news", 65538)] {
            application_account(assigned, name, &policy).unwrap();
            assert_eq!(
                application_session(assigned, name, &policy).unwrap().2,
                PathBuf::from(format!("/run/user/{assigned}"))
            );
            for uid in [0, 991, 1000, 1001, 65536, 65537, 65538] {
                if uid != assigned {
                    assert!(application_account(uid, name, &policy).is_err());
                    assert!(application_session(uid, name, &policy).is_err());
                }
            }
        }
        assert!(application_account(1000, "firefox", &policy).is_err());
        assert!(application_account(1000, "absent", &policy).is_err());
    }

    /// The ledger's carried application rows.
    const LEDGER: &str = "td-accounts-v1\napplication\tfirefox\t65536\napplication\tmail\t65537\napplication\tnews\t65538\napplication\tweb\t65540\n";
    const SERVICE: &str =
        "td-bus-applications-v2\t1000\nfirefox\tservice\torg.mozilla.firefox\nmail\tservice\t\n";

    #[test]
    fn stock_display_belongs_to_compositor_and_runtime_to_the_assigned_app() {
        let policy = crate::app_policy::Policy::from_tables(SERVICE, LEDGER).unwrap();
        let (display, uid, runtime) = application_session(65536, "firefox", &policy).unwrap();
        assert_eq!(display, Path::new("/run/td-compositor/1000/wayland-0"));
        assert_eq!(uid, 993);
        assert_eq!(runtime, Path::new("/run/user/65536"));
        for owner in [0, 993, 1000, 1001, 65537, u32::MAX] {
            assert!(application_session(owner, "firefox", &policy).is_err());
        }
        assert!(application_session(65536, "mail", &policy).is_err());
    }

    #[test]
    fn a_product_launch_admits_only_the_application_account_assigned_its_name() {
        let policy = crate::app_policy::Policy::from_tables(SERVICE, LEDGER).unwrap();
        application_account(65536, "firefox", &policy).unwrap();
        application_account(65537, "mail", &policy).unwrap();
        // The account is the ledger's row, not a uid the image spells.
        let moved = crate::app_policy::Policy::from_tables(
            SERVICE,
            &LEDGER.replace("firefox\t65536", "firefox\t70000"),
        )
        .unwrap();
        application_account(70000, "firefox", &moved).unwrap();
        assert!(application_account(65536, "firefox", &moved).is_err());
        let absent = crate::app_policy::Policy::from_tables(
            SERVICE,
            "td-accounts-v1\napplication\tmail\t65537\n",
        )
        .unwrap();
        assert!(application_account(65536, "firefox", &absent).is_err());
        for (uid, name) in [
            (1000, "firefox"),
            (0, "firefox"),
            (65537, "firefox"),
            (65536, "mail"),
            (65538, "news"),
        ] {
            let error = application_account(uid, name, &policy).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(
                error.to_string(),
                format!(
                    "{name} runs only as its own application account, not uid {uid}; td starts it from the desktop, not from a shell"
                )
            );
        }
    }

    #[test]
    fn resolved_display_accepts_shared_mode_but_requires_its_selected_owner() {
        let root = TestDirectory::new("shared-display").unwrap();
        let path = root.join("wayland-0");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        let owner = fs::symlink_metadata(&path).unwrap().uid();
        assert_eq!(
            resolved_socket(&path, owner, "display").unwrap(),
            fs::canonicalize(&path).unwrap()
        );
        let other = if owner == 0 { 1 } else { 0 };
        assert!(resolved_socket(&path, other, "display").is_err());
    }

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> io::Result<Self> {
            loop {
                let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("td-jail-{label}-{}-{sequence}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self(path)),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }

    impl Deref for TestDirectory {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Only `own` entries become a grant, and every one of them does.
    ///
    /// Exercised on the policy directly rather than through a spec, because
    /// `parse_spec` refuses `see` and `talk` outright — so the rule that
    /// separates them is unreachable from that direction and would sit here
    /// unexercised until the day it started mattering, which is the worst
    /// time to find out it was a `map`.
    #[test]
    fn only_own_entries_become_a_bus_grant() {
        let policy = PermissionPolicy::new()
            .with_session_bus("org.mozilla.firefox", BusAccess::Own)
            .unwrap()
            .with_session_bus("org.freedesktop.FileManager1", BusAccess::Talk)
            .unwrap()
            .with_session_bus("org.a11y.Bus", BusAccess::See)
            .unwrap()
            .with_session_bus("org.example.Second", BusAccess::Own)
            .unwrap();
        assert_eq!(
            granted_bus_names(&policy),
            vec![
                "org.example.Second".to_string(),
                "org.mozilla.firefox".to_string(),
            ],
            "the grant is the `own' entries, in the file's canonical order"
        );
        assert!(granted_bus_names(&PermissionPolicy::new()).is_empty());
    }

    #[test]
    fn argv0_names_are_closed_and_path_independent() {
        assert!(test_validate_application_name("td-jail-fixture").is_ok());
        assert_eq!(
            application_name(OsStr::new("/bin/td-jail-fixture")).unwrap(),
            "td-jail-fixture"
        );
        for value in ["/bin/-app", "/bin/a..b", "/bin/name/", "/bin/💣"] {
            assert!(
                application_name(OsStr::new(value)).is_err(),
                "accepted {value:?}"
            );
        }
    }

    #[test]
    fn arguments_are_bounded_without_requiring_utf8() {
        assert_eq!(
            collect_arguments(
                &crate::allocation::Alloc::UNLIMITED,
                [OsString::from("--flag")].into_iter()
            )
            .unwrap()
            .len(),
            1
        );
        for limit in 0..=2 {
            let result = collect_arguments(
                &crate::allocation::Alloc::new(limit),
                (0..5).map(|_| OsString::from("x")),
            );
            if limit < 2 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            } else {
                assert_eq!(result.unwrap().len(), 5);
            }
        }
        for bad in [
            OsString::from("a\0b"),
            OsString::from("x".repeat(MAX_APPLICATION_ARGUMENT_BYTES)),
        ] {
            assert_eq!(
                collect_arguments(&crate::allocation::Alloc::new(0), [bad].into_iter())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let many = (0..=MAX_APPLICATION_ARGUMENTS).map(|_| OsString::from("x"));
        assert!(collect_arguments(&crate::allocation::Alloc::UNLIMITED, many).is_err());
        assert!(collect_arguments(
            &crate::allocation::Alloc::UNLIMITED,
            [OsString::from("x".repeat(MAX_APPLICATION_ARGUMENT_BYTES))].into_iter()
        )
        .is_err());
    }

    #[test]
    fn firefox_autotest_trust_is_one_exact_policy_and_certificate() {
        let ca = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        validate_firefox_autotest_contents(FIREFOX_AUTOTEST_POLICY, ca).unwrap();
        assert!(validate_firefox_autotest_contents("{}\n", ca).is_err());
        assert!(validate_firefox_autotest_contents(
            FIREFOX_AUTOTEST_POLICY,
            "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n\
             -----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----\n",
        )
        .is_err());
        assert!(cmdline_has_exact_token(
            "console=ttyS0 td.autotest=1 td.persist=write",
            AUTOTEST_CMDLINE_TOKEN,
        ));
        assert!(!cmdline_has_exact_token(
            "console=ttyS0 td.autotest=10 td.persist=write",
            AUTOTEST_CMDLINE_TOKEN,
        ));
        let missing = Path::new("/definitely/missing/td-firefox-autotest");
        assert!(
            resolve_firefox_autotest_policy_at("not-firefox", true, missing, missing,)
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_firefox_autotest_policy_at(FIREFOX_NAME, false, missing, missing,)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn only_the_three_static_applications_in_product_mode_get_an_allowlist() {
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-static-runtime-1";
        let other = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08";
        assert_eq!(
            application_filter("mail", runtime, false, false),
            ApplicationFilter::Mail
        );
        assert_eq!(
            application_filter("news", runtime, false, false),
            ApplicationFilter::News
        );
        assert_eq!(
            application_filter("web", runtime, false, false),
            ApplicationFilter::Web
        );
        for (name, runtime, flathub, host_mode) in [
            ("firefox", runtime, false, false),
            ("mail", runtime, false, true),
            ("news", runtime, false, true),
            ("web", runtime, false, true),
            ("mail", runtime, true, false),
            ("web", runtime, true, false),
            ("mail", other, false, false),
            ("web", other, false, false),
            ("mail", "/td/store/not-a-store-path", false, false),
            ("mailx", runtime, false, false),
        ] {
            assert_eq!(
                application_filter(name, runtime, flathub, host_mode),
                ApplicationFilter::Standard,
                "{name} {runtime} {flathub} {host_mode}"
            );
        }
    }

    #[test]
    fn firefox_seccomp_probe_is_selected_only_by_the_complete_audit_plan() {
        assert_eq!(FIREFOX_AUDIT_CMDLINE_TOKEN, "td.firefox-seccomp-audit=1");
        let complete = "console=ttyS0 td.autotest=1 td.firefox-input=1 \
                        td.firefox-seccomp-audit=1 audit=1 \
                        audit_backlog_limit=8192 log_buf_len=8M";
        assert!(firefox_audit_boot(complete));
        for incomplete in [
            "console=ttyS0 td.firefox-input=1 td.firefox-seccomp-audit=1 \
             audit=1 audit_backlog_limit=8192 log_buf_len=8M",
            "console=ttyS0 td.autotest=1 td.firefox-seccomp-audit=1 audit=1 \
             audit_backlog_limit=8192 log_buf_len=8M",
            "console=ttyS0 td.autotest=1 td.firefox-input=1 audit=1 \
             audit_backlog_limit=8192 log_buf_len=8M",
            "console=ttyS0 td.autotest=1 td.firefox-input=1 \
             td.firefox-seccomp-audit=1 \
             audit_backlog_limit=8192 log_buf_len=8M",
            "console=ttyS0 td.autotest=1 td.firefox-input=1 \
             td.firefox-seccomp-audit=1 audit=1 \
             log_buf_len=8M",
            "console=ttyS0 td.autotest=1 td.firefox-input=1 \
             td.firefox-seccomp-audit=1 audit=1 \
             audit_backlog_limit=8192",
            "console=ttyS0 td.autotest=1 td.firefox-input=1 \
             td.firefox-seccomp-audit=10 audit=1 \
             audit_backlog_limit=8192 log_buf_len=8M",
            "console=ttyS0 td.autotest=1 td.firefox-input=1 \
             td.firefox-seccomp-audit=1 audit=10 \
             audit_backlog_limit=8192 log_buf_len=8M",
        ] {
            assert!(!firefox_audit_boot(incomplete), "accepted {incomplete:?}");
        }
        let missing = Path::new("/definitely/missing/td-jail-seccomp-probe");
        assert!(
            resolve_firefox_seccomp_probe_at("not-firefox", true, missing)
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_firefox_seccomp_probe_at(FIREFOX_NAME, false, missing)
                .unwrap()
                .is_none()
        );
        assert!(resolve_firefox_seccomp_probe_at(FIREFOX_NAME, true, missing).is_err());
        assert!(is_root_executable(0, 0, 0o100555));
        assert!(!is_root_executable(1000, 0, 0o100555));
        assert!(!is_root_executable(0, 1000, 0o100555));
        assert!(!is_root_executable(0, 0, 0o100755));
    }

    #[test]
    fn firefox_autotest_trust_refuses_partial_pairs_and_wrong_ownership() {
        let file = ResolvedFile {
            path: PathBuf::from("/unused"),
            device: 1,
            inode: 2,
            size: 3,
        };
        assert!(pair_firefox_autotest_files(Some(file.clone()), None).is_err());
        assert!(pair_firefox_autotest_files(None, Some(file)).is_err());
        assert!(pair_firefox_autotest_files(None, None).unwrap().is_none());
        assert!(is_root_read_only(0, 0, 0o100444));
        assert!(!is_root_read_only(1000, 0, 0o100444));
        assert!(!is_root_read_only(0, 1000, 0o100444));
        assert!(!is_root_read_only(0, 0, 0o100644));
    }

    #[test]
    fn product_configuration_is_exact() {
        assert!(CONFIG.ends_with("cgroup-root=/sys/fs/cgroup/td-user-1000\n"));
        assert_eq!(PACKAGE_ROOT, "/td/store");
        assert_eq!(REGISTRY_PATH, "/etc/td-applications.tsv");
        assert_eq!(CGROUP_ROOT, "/sys/fs/cgroup/td-user-1000");
        assert_eq!(RUNTIME_ROOT_NAME, "td-app");
        assert_eq!(test_limits().len(), 8);
    }

    #[test]
    fn bounded_read_errors_name_the_path() {
        let path = std::env::temp_dir().join(format!(
            "td-jail-missing-authority-file-{}",
            std::process::id()
        ));
        let error = read_bounded_path(&path, 1).unwrap_err();
        assert!(error.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn configured_package_root_relocates_only_direct_store_children() {
        use std::os::unix::fs::symlink;

        let root = TestDirectory::new("host-packages").unwrap();
        let name = "00000000000000000000000000000000-fixture-1";
        let physical = root.join(name);
        fs::create_dir(&physical).unwrap();
        let logical = PathBuf::from(PACKAGE_ROOT).join(name);
        assert_eq!(
            physical_store_directory(&root, &logical, "fixture").unwrap(),
            physical
        );

        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let alias_name = "00000000000000000000000000000000-alias-1";
        symlink("elsewhere", root.join(alias_name)).unwrap();
        assert!(physical_store_directory(
            &root,
            &PathBuf::from(PACKAGE_ROOT).join(alias_name),
            "fixture alias",
        )
        .is_err());
        assert!(
            physical_store_directory(&root, Path::new("/elsewhere/object"), "fixture").is_err()
        );
    }

    /// The zone-name grammar, which is a PATH COMPONENT set before it is a
    /// name set: everything refused here is something that would otherwise be
    /// joined onto the runtime's own zoneinfo directory.
    #[test]
    fn zone_names_are_bounded_capitalised_tzdb_names() {
        for name in [
            "UTC",
            "GMT",
            "Zulu",
            "EST5EDT",
            "W-SU",
            "Europe/Berlin",
            "America/New_York",
            "America/Port-au-Prince",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+1",
        ] {
            assert!(valid_timezone_name(name), "{name} is a real tzdb zone");
        }
        for name in [
            "",
            "/",
            "/UTC",
            "UTC/",
            "..",
            "../../etc/shadow",
            "Europe//Berlin",
            "Europe/../Berlin",
            // Stage 2 spells "this launch carries no zone" as `absent`, so a
            // lowercase first byte has to be refused or the sentinel and a
            // zone name are the same argument.
            "absent",
            "europe/Berlin",
            "Etc/gmt",
            "Europe/Berlin\n",
            "Europe/Berlin\0",
            "Europe/Berlin ",
            // One component past the deepest name tzdb actually ships.
            "A/B/C/D",
        ] {
            assert!(!valid_timezone_name(name), "{name:?} is not a zone name");
        }
        assert!(valid_timezone_name(&"A".repeat(MAX_TIMEZONE_NAME_BYTES)));
        assert!(!valid_timezone_name(
            &"A".repeat(MAX_TIMEZONE_NAME_BYTES.saturating_add(1))
        ));
    }

    /// A machine nobody has configured and a machine configured WRONGLY must
    /// not look the same. The first is UTC; the second is a refusal, because
    /// the quiet UTC is the answer applications/settled-questions.md called a daily irritant.
    #[test]
    fn an_unset_zone_is_no_zone_and_a_malformed_one_is_a_refusal() {
        use std::os::unix::fs::symlink;

        let root = TestDirectory::new("timezone-name").unwrap();
        let path = root.join("timezone");
        assert_eq!(system_timezone_name(&path).unwrap(), None);
        fs::write(&path, b"Europe/Berlin\n").unwrap();
        assert_eq!(
            system_timezone_name(&path).unwrap().as_deref(),
            Some("Europe/Berlin")
        );
        // One trailing newline is the file's, not the name's, and a file
        // written without one names the same zone.
        fs::write(&path, b"Europe/Berlin").unwrap();
        assert_eq!(
            system_timezone_name(&path).unwrap().as_deref(),
            Some("Europe/Berlin")
        );
        // The shape `/etc/timezone` is destined to have: a reviewed link out
        // to per-machine state. Before anything mints that state the link
        // dangles, and a machine whose state has not been written yet has
        // NOT been misconfigured — it has said nothing.
        let dangling = root.join("dangling");
        symlink(root.join("not-minted-yet"), &dangling).unwrap();
        assert_eq!(system_timezone_name(&dangling).unwrap(), None);
        // A link to a file that DOES exist is read through, so the state file
        // is what names the zone once it is there.
        let minted = root.join("minted");
        fs::write(&minted, b"Etc/UTC\n").unwrap();
        let link = root.join("link");
        symlink(&minted, &link).unwrap();
        assert_eq!(
            system_timezone_name(&link).unwrap().as_deref(),
            Some("Etc/UTC")
        );
        for malformed in [
            &b""[..],
            b"\n",
            b"../../etc/shadow\n",
            b"Europe/Berlin\nEurope/Paris\n",
            b"Europe/Berlin\n\n",
        ] {
            fs::write(&path, malformed).unwrap();
            assert!(
                system_timezone_name(&path).is_err(),
                "{malformed:?} was accepted as a zone name"
            );
        }
        // Present but not a file at all is a refusal too, not an absence.
        let directory = root.join("directory-timezone");
        fs::create_dir(&directory).unwrap();
        assert!(system_timezone_name(&directory).is_err());
    }

    /// The plan pins the file the rules are IN, not the name that reached it,
    /// and a zone may not name anything outside the runtime's zoneinfo.
    #[test]
    fn a_zone_resolves_to_the_runtimes_own_file_and_cannot_leave_its_zoneinfo() {
        use std::os::unix::fs::symlink;

        let root = TestDirectory::new("timezone-zoneinfo").unwrap();
        let runtime = root.join("files");
        let zoneinfo = runtime.join("share/zoneinfo");
        fs::create_dir_all(zoneinfo.join("Europe")).unwrap();
        fs::create_dir_all(zoneinfo.join("Etc")).unwrap();
        fs::write(zoneinfo.join("Europe/Berlin"), b"TZif2 Berlin").unwrap();
        fs::write(zoneinfo.join("Etc/UTC"), b"TZif2 UTC").unwrap();
        // The name a person writes is routinely a link to the file that holds
        // the rules, which is why resolution follows one.
        symlink("Etc/UTC", zoneinfo.join("UTC")).unwrap();
        let outside = root.join("outside-tzif");
        fs::write(&outside, b"TZif2 outside").unwrap();
        symlink(&outside, zoneinfo.join("Escape")).unwrap();
        fs::write(zoneinfo.join("Bogus"), b"not a compiled zone").unwrap();
        // The production caller hands over a canonical runtime, so the test
        // does too rather than proving something about an uncanonical one.
        let runtime = fs::canonicalize(&runtime).unwrap();
        let named = root.join("timezone");
        let resolve = |zone: &str| {
            fs::write(&named, format!("{zone}\n")).unwrap();
            resolve_timezone_at(&named, &runtime)
        };

        let berlin = fs::canonicalize(zoneinfo.join("Europe/Berlin")).unwrap();
        let berlin_metadata = fs::symlink_metadata(&berlin).unwrap();
        let resolved = resolve("Europe/Berlin").unwrap().unwrap();
        assert_eq!(resolved.name, "Europe/Berlin");
        assert_eq!(resolved.file.path, berlin);
        assert_eq!(resolved.file.inode, berlin_metadata.ino());
        assert_eq!(resolved.file.size, berlin_metadata.len());

        // A link resolves to what it names, and the plan pins THAT file: the
        // bind stage 2 reads back has the target's inode, not the link's.
        let utc = fs::canonicalize(zoneinfo.join("Etc/UTC")).unwrap();
        let resolved = resolve("UTC").unwrap().unwrap();
        assert_eq!(resolved.name, "UTC");
        assert_eq!(resolved.file.path, utc);
        assert_eq!(
            resolved.file.inode,
            fs::symlink_metadata(&utc).unwrap().ino()
        );

        // Outside the tree, not a compiled zone, and not there at all.
        assert!(resolve("Escape").is_err());
        assert!(resolve("Bogus").is_err());
        assert!(resolve("Europe/Nowhere").is_err());
    }

    /// A runtime with no zoneinfo can supply no zone. The DEFAULT is then a
    /// bind-free launch — glibc's own UTC, which is exactly what the
    /// application already had — and a zone somebody CHOSE is a refusal.
    #[test]
    fn an_unset_zone_never_asks_the_runtime_and_a_named_one_must_be_answered() {
        let root = TestDirectory::new("timezone-bare-runtime").unwrap();
        let runtime = root.join("files");
        fs::create_dir(&runtime).unwrap();
        let runtime = fs::canonicalize(&runtime).unwrap();
        let named = root.join("timezone");
        // No zone named: the runtime carries no zoneinfo and is never asked
        // for one, so a launch on a minimal runtime is unaffected. This is
        // the case EVERY launch takes until the writer for `/etc/timezone`
        // lands, which is what makes this landing incapable of regressing a
        // runtime this branch cannot boot.
        assert!(resolve_timezone_at(&named, &runtime).unwrap().is_none());
        // A named zone must be answerable, and `UTC` is not special: naming
        // it is still a choice, and a runtime that cannot supply it is a
        // refusal rather than a silent fall back to the same clock.
        for chosen in [&b"UTC\n"[..], b"Europe/Berlin\n"] {
            fs::write(&named, chosen).unwrap();
            assert!(
                resolve_timezone_at(&named, &runtime).is_err(),
                "{chosen:?} resolved against a runtime with no zoneinfo"
            );
        }
    }

    /// The containment check covers the zoneinfo ROOT and not only the zone.
    /// A runtime whose `share/zoneinfo` is a link out of the runtime would
    /// otherwise make every zone name inside it a legal bind source.
    #[test]
    fn a_zoneinfo_that_leaves_the_runtime_is_refused_whole() {
        use std::os::unix::fs::symlink;

        let root = TestDirectory::new("timezone-foreign-zoneinfo").unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(elsewhere.join("zoneinfo")).unwrap();
        fs::write(elsewhere.join("zoneinfo/UTC"), b"TZif2 UTC").unwrap();
        let runtime = root.join("files");
        fs::create_dir(&runtime).unwrap();
        // The escape is through an INTERMEDIATE component. A link at
        // `zoneinfo` itself is refused a step earlier, by
        // `canonical_directory`'s own direct-directory rule, so a test built
        // that way passes with the containment check deleted and proves
        // nothing about it. A real `zoneinfo` reached through a linked
        // `share` is the shape only `starts_with` catches.
        symlink(&elsewhere, runtime.join("share")).unwrap();
        let runtime = fs::canonicalize(&runtime).unwrap();
        let named = root.join("timezone");
        fs::write(&named, b"UTC\n").unwrap();
        assert!(resolve_timezone_at(&named, &runtime).is_err());
    }

    #[test]
    fn existing_private_state_mode_is_repaired_without_following_symlinks() {
        use std::os::unix::fs::symlink;

        let root =
            std::env::temp_dir().join(format!("td-jail-authority-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let metadata = fs::symlink_metadata(&root).unwrap();
        let identity = (metadata.uid(), metadata.gid());
        let application = root.join("application");
        fs::create_dir(&application).unwrap();
        fs::set_permissions(&application, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            ensure_state_component(&root, "application", identity, true).unwrap(),
            application
        );
        assert_eq!(
            fs::symlink_metadata(&application).unwrap().mode() & 0o7777,
            0o700
        );

        let initialized = ensure_state_component(&root, "initialized", identity, false).unwrap();
        assert_eq!(
            fs::symlink_metadata(&initialized).unwrap().mode() & 0o7777,
            0o700
        );
        let unsafe_existing = root.join("unsafe-existing");
        fs::create_dir(&unsafe_existing).unwrap();
        fs::set_permissions(&unsafe_existing, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(ensure_state_component(&root, "unsafe-existing", identity, false).is_err());
        assert_eq!(
            fs::symlink_metadata(&unsafe_existing).unwrap().mode() & 0o7777,
            0o775
        );

        symlink(&application, root.join("alias")).unwrap();
        assert!(ensure_state_component(&root, "alias", identity, true).is_err());

        let physical_parent = root.join("physical-parent");
        fs::create_dir(&physical_parent).unwrap();
        let parent_alias = root.join("parent-alias");
        symlink("physical-parent", &parent_alias).unwrap();
        assert_eq!(
            ensure_state_component(&parent_alias, "state", identity, true).unwrap(),
            physical_parent.join("state")
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn application_machine_id_is_minted_once_and_revalidated() {
        let application = TestDirectory::new("machine-id").unwrap();
        let identity = effective_identity().unwrap();
        let first = ensure_application_machine_id(&application, identity).unwrap();
        let second = ensure_application_machine_id(&application, identity).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 33);
        assert!(first.ends_with('\n'));

        let path = application.join("machine-id");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(ensure_application_machine_id(&application, identity).is_err());
        fs::write(&path, b"0123456789ABCDEF0123456789ABCDEF\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(ensure_application_machine_id(&application, identity).is_err());
    }

    #[test]
    fn application_machine_id_recovers_only_interrupted_initialization() {
        let application = TestDirectory::new("machine-id-interrupted").unwrap();
        let identity = effective_identity().unwrap();
        let path = application.join("machine-id");
        fs::write(&path, b"partial").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();

        assert!(ensure_application_machine_id(&application, identity).is_err());

        fs::remove_file(&path).unwrap();
        let staged = application.join(".machine-id.tmp");
        fs::write(&staged, b"partial").unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o400)).unwrap();
        let recovered = ensure_application_machine_id(&application, identity).unwrap();
        assert!(valid_machine_id(&recovered));
        assert_eq!(fs::symlink_metadata(&path).unwrap().nlink(), 1);

        fs::remove_file(&path).unwrap();
        fs::write(&staged, b"0123456789abcdef0123456789abcdef\n").unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o444)).unwrap();
        fs::hard_link(&staged, &path).unwrap();
        let recovered = ensure_application_machine_id(&application, identity).unwrap();
        assert_eq!(recovered, "0123456789abcdef0123456789abcdef\n");
        assert!(!staged.exists());
        assert_eq!(fs::symlink_metadata(&path).unwrap().nlink(), 1);
    }

    #[test]
    fn concurrent_machine_id_initializers_publish_one_value() {
        let application = TestDirectory::new("machine-id-concurrent").unwrap();
        let identity = effective_identity().unwrap();
        let application_path = std::sync::Arc::new(application.0.clone());
        let mut workers = Vec::new();
        for _ in 0..4 {
            let application_path = std::sync::Arc::clone(&application_path);
            workers.push(std::thread::spawn(move || {
                ensure_application_machine_id(&application_path, identity)
            }));
        }
        let mut values = Vec::new();
        for worker in workers {
            values.push(worker.join().unwrap().unwrap());
        }
        assert!(values.windows(2).all(|pair| pair.first() == pair.get(1)));
        assert_eq!(
            fs::symlink_metadata(application_path.join("machine-id"))
                .unwrap()
                .nlink(),
            1
        );
    }

    #[test]
    fn web_render_requires_the_static_entry_explicit_permission_and_own_groups() {
        let web = "format=1\nname=web\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-static-runtime-1\nentry=/app/bin/td-web\n\n[Environment]\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nHOME=/home/td\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nsockets=wayland;fetch\ndevices=dri\n";
        let spec = parse_spec(web).unwrap();
        assert!(spec.web_render());
        let identity = (65540, 65540);
        let status =
            "Uid: 65540 65540 65540 65540\nGid: 65540 65540 65540 65540\nGroups: 978 983 65540\n";
        assert!(render_driver(&spec, identity, status, None)
            .unwrap()
            .is_none());
        for groups in ["", "978 ", "65536 "] {
            assert!(render_driver(
                &spec,
                identity,
                &status.replace("978 ", &format!("{groups}{groups}")),
                None
            )
            .is_err());
        }
        for groups in ["", "10 983 "] {
            assert!(render_driver(&spec, identity, &status.replace("983 ", groups), None).is_err());
        }
        assert!(
            render_driver(&spec, identity, status, Some(OsStr::new(&"a".repeat(176)))).is_err()
        );
        let cpu = parse_spec(&web.replace("devices=dri\n", "")).unwrap();
        assert!(render_driver(&cpu, identity, status, None).is_err());
        for text in [
            web.replace("name=web", "name=mail"),
            web.replace("td-web", "td-mail"),
            web.replace("static-runtime-1", "empty-runtime-1"),
        ] {
            assert!(parse_spec(&text).is_err());
        }
    }

    #[test]
    fn spec_parser_accepts_only_the_closed_canonical_subset() {
        let text = "format=1\nname=fixture\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1\nentry=/app/bin/fixture\n\n[Environment]\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nHOME=/home/td\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nsockets=wayland\n";
        assert!(test_parse_spec(text).is_ok());
        let spec = parse_spec(text).unwrap();
        assert_eq!(spec.name, "fixture");
        assert_eq!(spec.entry, "/app/bin/fixture");
        assert_eq!(spec.environment.len(), 4);
        // A static empty runtime has no loader to alias.
        assert!(!spec.runtime_aliases);

        let shared_network = text.replace("sockets=wayland\n", "shared=network\nsockets=wayland\n");
        let spec = parse_spec(&shared_network).unwrap();
        assert!(spec.permissions.network());

        let filesystem = text.replace(
            "sockets=wayland\n",
            "sockets=wayland\n\n[Filesystem]\nxdg-download=rw:create\nxdg-pictures=ro:create\n",
        );
        let spec = parse_spec(&filesystem).unwrap();
        assert_eq!(spec.permissions.filesystems().count(), 2);

        let resources = text.replace(
            "sockets=wayland\n",
            "sockets=wayland\n\n[Resources]\nmemory-high=50331648\nmemory-max=67108864\npids-max=32\ncpu-max=50000 100000\n",
        );
        let spec = parse_spec(&resources).unwrap();
        assert_eq!(
            ResolvedResourceLimits::from_policy(spec.permissions.resources()).unwrap(),
            ResolvedResourceLimits {
                memory_high_bytes: 50_331_648,
                memory_max_bytes: 67_108_864,
                pids_max: 32,
                cpu_quota_usec: 50_000,
                cpu_period_usec: 100_000,
            }
        );
        // The defaults: the floors on a small machine, shares on another.
        let defaults = parse_spec(text).unwrap().permissions.resources();
        for (machine, high, max) in [
            (
                2 << 30,
                crate::permissions::DEFAULT_MEMORY_HIGH_BYTES,
                crate::permissions::DEFAULT_MEMORY_MAX_BYTES,
            ),
            (20 << 30, 5 << 30, 7 << 30),
        ] {
            assert_eq!(
                ResolvedResourceLimits::from_policy_on(defaults, || Ok(machine)).unwrap(),
                ResolvedResourceLimits {
                    memory_high_bytes: high,
                    memory_max_bytes: max,
                    pids_max: crate::permissions::DEFAULT_PIDS_MAX,
                    cpu_quota_usec: crate::permissions::DEFAULT_CPU_QUOTA_USEC,
                    cpu_period_usec: crate::permissions::DEFAULT_CPU_PERIOD_USEC,
                }
            );
        }

        assert_eq!(
            ResolvedResourceLimits::from_stage2(50_331_648, 67_108_864, 32, 50_000, 100_000)
                .unwrap(),
            ResolvedResourceLimits {
                memory_high_bytes: 50_331_648,
                memory_max_bytes: 67_108_864,
                pids_max: 32,
                cpu_quota_usec: 50_000,
                cpu_period_usec: 100_000,
            }
        );
        assert!(ResolvedResourceLimits::from_stage2(4096, u64::MAX, 1, 50_000, 100_000).is_err());
        assert!(
            ResolvedResourceLimits::from_stage2(4096, 8192, u32::MAX, 50_000, 100_000).is_err()
        );
        assert!(ResolvedResourceLimits::from_stage2(4096, 8192, 1, 999, 100_000).is_err());

        let partial = text.replace(
            "sockets=wayland\n",
            "sockets=wayland\n\n[Resources]\npids-max=4\n",
        );
        assert!(parse_spec(&partial)
            .err()
            .map(|error| error.to_string())
            .unwrap()
            .contains("must set memory-high, memory-max and pids-max"));

        let misplaced_cpu = text.replace(
            "sockets=wayland\n",
            "sockets=wayland\n\n[Filesystem]\ncpu-max=ro\n",
        );
        let misplaced_error = parse_spec(&misplaced_cpu).err().unwrap().to_string();
        assert!(misplaced_error.contains("filesystem location"));
        assert!(!misplaced_error.contains("format=2 requires cpu-max"));
        let unaligned = text.replace(
            "sockets=wayland\n",
            "sockets=wayland\n\n[Resources]\nmemory-high=50331649\nmemory-max=67108864\npids-max=32\n",
        );
        assert!(parse_spec(&unaligned)
            .err()
            .map(|error| error.to_string())
            .unwrap()
            .contains("4096-byte target page size"));

        for invalid in [
            text.replace(
                "HOME=/home/td\nWAYLAND_DISPLAY=wayland-0",
                "WAYLAND_DISPLAY=wayland-0\nHOME=/home/td",
            ),
            text.replace("HOME=/home/td", "HOME= /home/td"),
            partial,
            unaligned,
            text.replace("/app/bin/fixture", "/app/bin/../fixture"),
            filesystem.replace(
                "xdg-download=rw:create\nxdg-pictures=ro:create",
                "xdg-pictures=ro:create\nxdg-download=rw:create",
            ),
        ] {
            assert!(parse_spec(&invalid).is_err(), "accepted {invalid:?}");
        }
    }

    #[test]
    fn gl_profile_replaces_only_the_software_settings() {
        let alloc = crate::allocation::Alloc::UNLIMITED;
        let mut env = vec![
            (OsString::from("HOME"), OsString::from("/home/td")),
            ("LD_LIBRARY_PATH".into(), FIREFOX_LIBRARY_PATH.into()),
            ("LIBGL_ALWAYS_SOFTWARE".into(), "1".into()),
        ];
        let mut loader = Some(FIREFOX_LIBRARY_PATH.to_string());
        let original = env.clone();
        for limit in 0..2 {
            let error =
                apply_gl_profile(&crate::allocation::Alloc::new(limit), &mut env, &mut loader)
                    .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        }
        assert_eq!(env, original);
        assert_eq!(loader.as_deref(), Some(FIREFOX_LIBRARY_PATH));
        apply_gl_profile(&alloc, &mut env, &mut loader).unwrap();
        assert_eq!(
            loader.as_deref(),
            Some(flathub_app::FIREFOX_GL_LIBRARY_PATH)
        );
        assert_eq!(
            env,
            [
                ("HOME".into(), "/home/td".into()),
                (
                    "LD_LIBRARY_PATH".into(),
                    flathub_app::FIREFOX_GL_LIBRARY_PATH.into()
                ),
            ]
        );
        validate_stage2_loader_library_path(loader.as_deref()).unwrap();
        assert!(apply_gl_profile(&alloc, &mut env, &mut loader).is_err());
    }

    #[test]
    fn firefox_loader_path_is_bound_to_the_exact_runtime_pair() {
        let text = "format=1\nname=firefox\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08-25.08\nentry=/app/bin/firefox\n\n[Environment]\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nFLATPAK_ID=org.mozilla.firefox\nHOME=/home/td\nLD_LIBRARY_PATH=/app/lib:/app/lib/firefox\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nshared=network\nsockets=wayland\n\n[Filesystem]\nxdg-download=rw:create\n\n[Session Bus Policy]\norg.mozilla.firefox=own\n";
        let spec = parse_spec(text).unwrap();
        assert_eq!(
            spec.loader_library_path.as_deref(),
            Some(FIREFOX_LIBRARY_PATH)
        );
        assert!(spec.runtime_aliases);
        for altered in [
            text.replace("LD_LIBRARY_PATH=/app/lib:/app/lib/firefox\n", ""),
            text.replace(FIREFOX_LIBRARY_PATH, "/app/lib"),
            text.replace(FIREFOX_LIBRARY_PATH, flathub_app::FIREFOX_GL_LIBRARY_PATH),
            text.replace("name=firefox\n", "name=other\n"),
            text.replace("freedesktop-platform-25-08-25.08", "empty-runtime-1"),
            text.replace(
                "0123456789abcdfghijklmnpqrsvwxyz-",
                "0123456789abcdfghijklmnpqrsvwxyz_",
            ),
            text.replacen("runtime=/td/store/0", "runtime=/td/store/e", 1),
        ] {
            assert!(parse_spec(&altered).is_err(), "accepted {altered:?}");
        }
        assert!(validate_stage2_loader_library_path(Some(FIREFOX_LIBRARY_PATH)).is_ok());
        assert!(validate_stage2_loader_library_path(Some("/app/lib")).is_err());
    }

    /// The Flathub form (applications/updates.md#flathub-applications): the declared refs in place
    /// of store paths, with the same loader policy as the store form.
    #[test]
    fn a_spec_may_name_its_declared_flathub_refs() {
        let store =
            "runtime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08-25.08\n";
        let refs = "source=app/org.mozilla.firefox/x86_64/stable\nruntime=runtime/org.freedesktop.Platform/x86_64/25.08\n";
        let firefox = "format=1\nname=firefox\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08-25.08\nentry=/app/bin/firefox\n\n[Environment]\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nFLATPAK_ID=org.mozilla.firefox\nHOME=/home/td\nLD_LIBRARY_PATH=/app/lib:/app/lib/firefox\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nshared=network\nsockets=wayland\n".replace(store, refs);
        let spec = parse_spec(&firefox).unwrap();
        assert_eq!(spec.flathub, flathub_app::flathub_source("firefox"));
        let without_fallback = format!("{firefox}devices=dri\n");
        assert!(parse_spec(&without_fallback).is_err());
        let requested = without_fallback.replace(
            "WAYLAND_DISPLAY=",
            "LIBGL_ALWAYS_SOFTWARE=1\nWAYLAND_DISPLAY=",
        );
        assert!(parse_spec(&requested.replace(refs, store)).is_err());
        let dri = parse_spec(&requested).unwrap();
        let probe = "a".repeat(crate::workload_accounts::RENDER_PROBE_BYTES);
        let value = Some(OsStr::new(&probe));
        let uid = (65536, 65536);
        let plain = "Groups: 978 65536\n";
        let granted = "Groups:\t978 983 65536 \n";
        let render_driver = |spec: &ParsedSpec, identity, groups: &str, probe: Option<&OsStr>| {
            let status =
                format!("Uid: 65536 65536 65536 65536\nGid: 65536 65536 65536 65536\n{groups}");
            render_driver(spec, identity, &status, probe)
        };
        let other = parse_spec(&firefox.replace(refs, store)).unwrap();
        assert!(render_driver(&other, uid, granted, value).is_err());
        assert!(render_driver(&other, uid, plain, None).unwrap().is_none());
        assert!(render_driver(&dri, (65536, 983), plain, None).is_err());
        assert!(render_driver(&dri, (65537, 65537), "Groups: 65537", None).is_err());
        for bad in ["", "Groups:", "Groups: 65536 1", "Groups: 983 65536"] {
            assert!(render_driver(&dri, uid, bad, None).is_err());
        }
        for bad in [OsStr::new(""), OsStr::from_bytes(&[0xff; 176])] {
            assert!(render_driver(&dri, uid, granted, Some(bad)).is_err());
        }
        assert_eq!(render_driver(&dri, uid, plain, None).unwrap(), None);
        assert!(render_driver(&dri, uid, granted, value).unwrap().is_some());
        assert!(render_driver(&spec, uid, granted, value).is_err());
        assert!(render_driver(&dri, uid, granted, None).is_err());
        assert!(render_driver(&dri, (65536, 983), granted, value).is_err());
        for bad in [
            plain,
            "",
            "Groups: 983",
            "Groups: 983 65537",
            "Groups: 65536 983",
            "Groups: 983 983 65536",
            "Groups: 983 65536 1",
        ] {
            assert!(render_driver(&dri, uid, bad, value).is_err());
        }
        for bad in [
            "a".repeat(175),
            "0".repeat(177),
            "A".repeat(176),
            "g".repeat(176),
        ] {
            assert!(render_driver(&dri, uid, granted, Some(OsStr::new(&bad))).is_err());
        }
        assert_eq!(
            spec.loader_library_path.as_deref(),
            Some(FIREFOX_LIBRARY_PATH)
        );
        assert!(spec.runtime_aliases);
        let undeclared = "format=1\nname=mail\nsource=app/org.mozilla.firefox/x86_64/stable\nruntime=runtime/org.freedesktop.Platform/x86_64/25.08\nentry=/app/bin/mail\n\n[Environment]\nHOME=/home/td\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nshared=network\nsockets=wayland\n";
        for altered in [
            // Firefox's declaration names its app ref, so its spec must.
            requested.replace("name=firefox", "name=mail"),
            firefox.replace("source=app/org.mozilla.firefox/x86_64/stable\n", ""),
            // Out of order.
            firefox.replace(refs, "runtime=runtime/org.freedesktop.Platform/x86_64/25.08\nsource=app/org.mozilla.firefox/x86_64/stable\n"),
            // A source with a store runtime.
            firefox.replace(refs, &format!("source=app/org.mozilla.firefox/x86_64/stable\n{store}")),
            // Another runtime ref, or an undeclared application source.
            firefox.replace("x86_64/25.08", "x86_64/24.08"),
            firefox.replace(
                "app/org.mozilla.firefox/x86_64/stable",
                "app/org.example.Other/x86_64/stable",
            ),
            // An application with no declaration.
            undeclared.to_string(),
            // An entry td-app never validated.
            firefox.replace("entry=/app/bin/firefox\n", "entry=/app/bin/other\n"),
        ] {
            assert!(parse_spec(&altered).is_err(), "accepted {altered:?}");
        }
    }

    /// The aliases follow the runtime, not the package library path: the
    /// dynamic platform's loader is what every entry on it needs, and an
    /// empty runtime has none to alias. A boot oracle once found stage 2
    /// keying them on Firefox's library path instead.
    #[test]
    fn runtime_aliases_follow_the_runtime() {
        const DIGEST: &str = "0123456789abcdfghijklmnpqrsvwxyz";
        for (runtime, expected) in [
            ("freedesktop-platform-25-08", true),
            ("freedesktop-platform-25-08-25.08", true),
            ("freedesktop-platform-25-089", false),
            ("empty-runtime-1", false),
        ] {
            assert_eq!(
                dynamic_runtime(&format!("/td/store/{DIGEST}-{runtime}"), None).unwrap(),
                expected,
                "{runtime}"
            );
        }
        assert!(dynamic_runtime("/usr/lib/runtime", None).is_err());
        let firefox = flathub_app::flathub_source("firefox").unwrap();
        assert!(dynamic_runtime(firefox.runtime.exact_ref, Some(firefox)).unwrap());
    }

    /// An application with no reviewed loader path is held to carrying NONE:
    /// the compiler omits the variable for such a policy, and an empty
    /// `LD_LIBRARY_PATH=` is refused here exactly as a borrowed one is.
    #[test]
    fn an_application_without_a_reviewed_loader_path_carries_none() {
        let text = "format=1\nname=fixture\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08-25.08\nentry=/app/bin/fixture\n\n[Environment]\nDISABLE_UPDATES=1\nHOME=/home/td\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nshared=network\nsockets=wayland\n\n[Filesystem]\n~/src=rw:create\n";
        let spec = parse_spec(text).unwrap();
        assert_eq!(spec.loader_library_path, None);
        assert!(spec.runtime_aliases, "a dynamic runtime aliases its loader");
        for altered in [
            text.replace(
                "DISABLE_UPDATES=1\n",
                "DISABLE_UPDATES=1\nLD_LIBRARY_PATH=\n",
            ),
            text.replace(
                "DISABLE_UPDATES=1\n",
                "DISABLE_UPDATES=1\nLD_LIBRARY_PATH=/app/lib\n",
            ),
        ] {
            assert_ne!(altered, text);
            assert!(parse_spec(&altered).is_err(), "accepted {altered:?}");
        }
    }

    #[test]
    fn filesystem_grants_resolve_create_merge_deny_and_reserved_aliases() {
        use std::os::unix::fs::symlink;

        let guard = super::grant_temp::TempDir::new("authority-grants").unwrap();
        let root = guard.path();
        for directory in [
            root.join("home"),
            root.join("home/state-root"),
            root.join("private-home"),
            root.join("config"),
            root.join("cache"),
            root.join("data"),
            root.join("local-state"),
            root.join("runtime-state"),
            root.join("package"),
            root.join("runtime"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        let real_home = fs::canonicalize(root.join("home")).unwrap();
        let state_root = fs::canonicalize(root.join("home/state-root")).unwrap();
        let state = StatePlan {
            real_home: real_home.clone(),
            view_policy: crate::workload_grants::ViewPolicy::for_kind(
                crate::workload_accounts::Kind::Application,
            ),
            state_root: state_root.clone(),
            home: fs::canonicalize(root.join("private-home")).unwrap(),
            config: fs::canonicalize(root.join("config")).unwrap(),
            cache: fs::canonicalize(root.join("cache")).unwrap(),
            data: fs::canonicalize(root.join("data")).unwrap(),
            local_state: fs::canonicalize(root.join("local-state")).unwrap(),
            runtime: fs::canonicalize(root.join("runtime-state")).unwrap(),
            machine_id: "0123456789abcdef0123456789abcdef\n".to_string(),
        };
        let package = fs::canonicalize(root.join("package")).unwrap();
        let runtime = fs::canonicalize(root.join("runtime")).unwrap();
        let display_runtime = root.join("run/td-compositor/1000");
        let human_runtime = root.join("run/user/1000");
        fs::create_dir_all(&display_runtime).unwrap();
        fs::create_dir_all(&human_runtime).unwrap();
        let fetch_runtime = human_runtime.join(FETCH_RUNTIME_NAME);
        fs::create_dir(&fetch_runtime).unwrap();
        let wayland = display_runtime.join("wayland-0");
        fs::write(&wayland, b"socket-placeholder").unwrap();
        let bus = human_runtime.join("bus");
        fs::write(&bus, b"socket-placeholder").unwrap();
        let resolve = |policy: &PermissionPolicy| {
            resolve_filesystem_grants_with_boundary(policy, &state, |mountinfo| {
                GrantBoundary::for_test(
                    mountinfo,
                    &state,
                    &package,
                    &runtime,
                    &wayland,
                    &bus,
                    &fetch_runtime,
                )
            })
        };

        let policy = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("xdg-download", FilesystemAccess::ReadWrite, false)
            .unwrap()
            .with_filesystem("~/Downloads", FilesystemAccess::ReadOnly, false)
            .unwrap()
            .with_filesystem("xdg-pictures", FilesystemAccess::ReadOnly, true)
            .unwrap();
        let grants = resolve(&policy).unwrap();
        assert_eq!(grants.len(), 2);
        let download = grants.first().unwrap();
        assert_eq!(download.target, Path::new("/home/td/Downloads"));
        assert!(download.read_only);
        let pictures = grants.get(1).unwrap();
        assert_eq!(pictures.target, Path::new("/home/td/Pictures"));
        assert!(pictures.read_only);
        assert!(real_home.join("Downloads").is_dir());
        assert!(real_home.join("Pictures").is_dir());

        // A published view joins the policy's grants, ordered by target;
        // one meeting a grant or another view is refused.
        let view = |target: &str, root: &str| AdmittedView {
            grant: FilesystemGrant {
                source: Path::new("/var/lib/td/grant-views/65536").join(root),
                target: PathBuf::from(target),
                read_only: false,
                source_kind: FilesystemSourceKind::Directory,
                source_device: 0,
                source_inode: 0,
            },
            identities: BTreeSet::from([MountIdentity {
                device: "0:4242".into(),
                root: Path::new("/@var/home/alice").join(root),
            }]),
        };
        let with_views = |views: Vec<AdmittedView>| {
            resolve_filesystem_grants_with_boundary(&policy, &state, |mountinfo| {
                let mut boundary = GrantBoundary::for_test(
                    mountinfo,
                    &state,
                    &package,
                    &runtime,
                    &wayland,
                    &bus,
                    &fetch_runtime,
                )?;
                boundary.views = views.clone();
                Ok(boundary)
            })
        };
        let joined = with_views(vec![view("/home/td/Music", "0")]).unwrap();
        assert_eq!(
            joined
                .iter()
                .map(|grant| grant.target.clone())
                .collect::<Vec<_>>(),
            ["/home/td/Downloads", "/home/td/Music", "/home/td/Pictures"].map(PathBuf::from)
        );
        // A view meeting the application's own grant is left out and the
        // launch goes on with the policy's grants.
        let policy_only = with_views(Vec::new()).unwrap();
        for target in ["/home/td/Downloads", "/home/td/Pictures/x", "/home/td"] {
            assert_eq!(
                with_views(vec![view(target, "0")]).unwrap(),
                policy_only,
                "{target}"
            );
        }
        assert!(with_views(vec![
            view("/home/td/Music", "0"),
            view("/home/td/Music/a", "1")
        ])
        .is_err());

        let denied = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("xdg-download", FilesystemAccess::ReadWrite, false)
            .unwrap()
            .with_filesystem("~/Downloads/private", FilesystemAccess::Deny, false)
            .unwrap();
        assert!(resolve(&denied).unwrap().is_empty());

        let denied_create = real_home.join("DeniedCreate");
        let denied = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/DeniedCreate", FilesystemAccess::ReadWrite, true)
            .unwrap()
            .with_filesystem("~/DeniedCreate/private", FilesystemAccess::Deny, false)
            .unwrap();
        assert!(resolve(&denied).unwrap().is_empty());
        assert!(!denied_create.exists());

        let reserved_create = state_root.join("new");
        let reserved = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/state-root/new", FilesystemAccess::ReadWrite, true)
            .unwrap();
        assert!(resolve(&reserved)
            .unwrap_err()
            .to_string()
            .contains("aliases reserved tree"));
        assert!(!reserved_create.exists());

        let overlapping = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/Projects", FilesystemAccess::ReadOnly, true)
            .unwrap()
            .with_filesystem("~/Projects/code", FilesystemAccess::ReadOnly, true)
            .unwrap();
        assert!(resolve(&overlapping).is_err());

        symlink(&state_root, real_home.join("state-alias")).unwrap();
        let reserved = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/state-alias", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&reserved)
            .unwrap_err()
            .to_string()
            .contains("aliases reserved tree"));

        symlink(&fetch_runtime, real_home.join("fetch-alias")).unwrap();
        let fetch_alias = PermissionPolicy::new()
            .with_filesystem("~/fetch-alias", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&fetch_alias)
            .unwrap_err()
            .to_string()
            .contains("aliases reserved tree"));

        let private_state = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/.config", FilesystemAccess::ReadOnly, true)
            .unwrap();
        assert!(resolve(&private_state)
            .unwrap_err()
            .to_string()
            .contains("overlaps reserved jail tree"));
        assert!(!real_home.join(".config").exists());
        let personal = PermissionPolicy::new()
            .with_filesystem("~/.config/td-mail", FilesystemAccess::ReadWrite, true)
            .unwrap();
        let grants = resolve(&personal).unwrap();
        assert_eq!(grants.len(), 1);
        let grant = grants.first().unwrap();
        assert_eq!(grant.source, real_home.join(".config/td-mail"));
        assert_eq!(grant.target, Path::new("/home/td/.config/td-mail"));
        assert!(!real_home.join(".config/td-news").exists());

        let preflight_create = real_home.join("A-PreflightCreate");
        let invalid_after_create = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/A-PreflightCreate", FilesystemAccess::ReadWrite, true)
            .unwrap()
            .with_filesystem("~/Z-MissingRequired", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&invalid_after_create)
            .unwrap_err()
            .to_string()
            .contains("preflight filesystem permission source"));
        assert!(!preflight_create.exists());

        let nondirectory = real_home.join("NotDirectory");
        fs::write(&nondirectory, b"file").unwrap();
        let invalid_create_kind = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/NotDirectory", FilesystemAccess::ReadWrite, true)
            .unwrap();
        assert!(resolve(&invalid_create_kind)
            .unwrap_err()
            .to_string()
            .contains("is not a directory"));

        let special_source = real_home.join("SpecialSocket");
        let _listener = UnixListener::bind(&special_source).unwrap();
        let special_create = real_home.join("SpecialCreate");
        let invalid_special = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/SpecialCreate", FilesystemAccess::ReadWrite, true)
            .unwrap()
            .with_filesystem("~/SpecialSocket", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&invalid_special)
            .unwrap_err()
            .to_string()
            .contains("is neither a directory nor a regular file"));
        assert!(!special_create.exists());

        let single_file = real_home.join("SingleFile");
        fs::write(&single_file, b"single").unwrap();
        let single_file_policy = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/SingleFile", FilesystemAccess::ReadOnly, false)
            .unwrap();
        let single_file_grants = resolve(&single_file_policy).unwrap();
        assert_eq!(single_file_grants.len(), 1);
        assert_eq!(
            single_file_grants.first().unwrap().source_kind,
            FilesystemSourceKind::File
        );

        let denied_file = real_home.join("DeniedFile");
        let allowed_file = real_home.join("AllowedFile");
        fs::write(&denied_file, b"denied").unwrap();
        fs::hard_link(&denied_file, &allowed_file).unwrap();
        let hardlink_deny = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/AllowedFile", FilesystemAccess::ReadOnly, false)
            .unwrap()
            .with_filesystem("~/DeniedFile", FilesystemAccess::Deny, false)
            .unwrap();
        assert!(resolve(&hardlink_deny).unwrap().is_empty());

        let admitted_hardlink = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/AllowedFile", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&admitted_hardlink)
            .unwrap_err()
            .to_string()
            .contains("multiply-linked regular file"));

        let late_hardlink = real_home.join("Z-Hardlink");
        fs::hard_link(&denied_file, &late_hardlink).unwrap();
        let hardlink_create = real_home.join("A-HardlinkCreate");
        let invalid_hardlink_after_create = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/A-HardlinkCreate", FilesystemAccess::ReadWrite, true)
            .unwrap()
            .with_filesystem("~/Z-Hardlink", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&invalid_hardlink_after_create)
            .unwrap_err()
            .to_string()
            .contains("multiply-linked regular file"));
        assert!(!hardlink_create.exists());

        let reserved_file = state_root.join("reserved-file");
        let reserved_file_alias = real_home.join("reserved-file-alias");
        fs::write(&reserved_file, b"reserved").unwrap();
        fs::hard_link(&reserved_file, &reserved_file_alias).unwrap();
        let hardlink_reserved = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("~/reserved-file-alias", FilesystemAccess::ReadOnly, false)
            .unwrap();
        assert!(resolve(&hardlink_reserved)
            .unwrap_err()
            .to_string()
            .contains("multiply-linked regular file"));
    }

    #[test]
    fn filesystem_grant_targets_reserve_stage2_internal_paths() {
        for target in ["/oldroot", "/oldroot/child", "/root-write-probe"] {
            assert!(require_grant_target(Path::new(target)).is_err());
        }
    }

    #[test]
    fn grant_overlap_includes_underlying_mount_identity() {
        let candidate = |source: &str, target: &str, root: &str| CandidateFilesystemPermission {
            location: source.into(),
            requested_source: PathBuf::from(source),
            source: PathBuf::from(source),
            target: PathBuf::from(target),
            access: FilesystemAccess::ReadOnly,
            create: false,
            implicit_xdg_create: false,
            mount_identities: BTreeSet::from([MountIdentity {
                device: "8:1".into(),
                root: PathBuf::from(root),
            }]),
            source_kind: Some(FilesystemSourceKind::Directory),
            file_identity: None,
        };
        let direct = candidate(
            "/home/test/Pictures",
            "/home/td/Pictures",
            "/home/test/Pictures",
        );
        let alias = candidate("/mnt/pics", "/mnt/pics", "/home/test/Pictures");
        let sibling = candidate("/mnt/music", "/mnt/music", "/home/test/Music");
        assert!(filesystem_permissions_overlap(&direct, &alias));
        assert!(!filesystem_permissions_overlap(&direct, &sibling));
    }

    #[test]
    fn registry_parser_is_sorted_canonical_and_selective() {
        let text = "alpha\t/td/store/0123456789abcdefghijklmnopqrstuv-alpha-1\nfixture\t/td/store/0123456789abcdefghijklmnopqrstuv-fixture-1\n";
        assert_eq!(
            registry_entry(text, "fixture").unwrap(),
            Some(PathBuf::from(
                "/td/store/0123456789abcdefghijklmnopqrstuv-fixture-1"
            ))
        );
        assert_eq!(test_registry_entry(text, "missing").unwrap(), None);
        assert_eq!(registry_entry(text, "missing").unwrap(), None);
        assert!(registry_entry(&text.replace("alpha\t", "zeta\t"), "fixture").is_err());
        assert!(registry_entry(
            "fixture\t/td/store//0123456789abcdefghijklmnopqrstuv-fixture-1\n",
            "fixture"
        )
        .is_err());
    }

    #[test]
    fn the_terminal_grant_forwards_the_launcher_term_under_a_closed_grammar() {
        let base = || {
            vec![
                (OsString::from("HOME"), OsString::from("/home/td")),
                (
                    OsString::from("XDG_RUNTIME_DIR"),
                    OsString::from("/run/user/1000"),
                ),
            ]
        };
        let name = terminal_name(Some(OsString::from("td-term"))).unwrap();
        let forwarded = with_terminal_environment(base(), &name).unwrap();
        assert_eq!(
            forwarded
                .iter()
                .map(|(key, value)| (key.to_str().unwrap(), value.to_str().unwrap()))
                .collect::<Vec<_>>(),
            [
                ("HOME", "/home/td"),
                ("TERM", "td-term"),
                ("TERMINFO", "/etc/terminfo"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ]
        );
        // Sorted where the strict-order validator expects them, whatever the
        // neighbours are.
        let late = with_terminal_environment(
            vec![(OsString::from("A"), OsString::from("1"))],
            "xterm-256color",
        )
        .unwrap();
        assert_eq!(
            late.iter()
                .map(|(key, _)| key.as_os_str())
                .collect::<Vec<_>>(),
            ["A", "TERM", "TERMINFO"]
        );
        let early =
            with_terminal_environment(vec![(OsString::from("ZZ"), OsString::from("1"))], "vt100")
                .unwrap();
        assert_eq!(
            early
                .iter()
                .map(|(key, _)| key.as_os_str())
                .collect::<Vec<_>>(),
            ["TERM", "TERMINFO", "ZZ"]
        );
        for (term, reason) in [
            (None, "requires TERM"),
            (Some(OsString::from("")), "terminal-name grammar"),
            (
                Some(OsString::from("a".repeat(65))),
                "terminal-name grammar",
            ),
            (Some(OsString::from("td term")), "terminal-name grammar"),
            (Some(OsString::from("xterm;id")), "terminal-name grammar"),
            (Some(OsString::from("../vt100")), "terminal-name grammar"),
            (
                Some(std::os::unix::ffi::OsStringExt::from_vec(vec![b'v', 0xff])),
                "not UTF-8",
            ),
        ] {
            let error = terminal_name(term.clone()).unwrap_err();
            assert!(error.to_string().contains(reason), "{term:?}: {error}");
        }
        assert!(terminal_name(Some(OsString::from("a".repeat(64)))).is_ok());
        assert_eq!(terminfo_entry_relative("td-term").unwrap(), "t/td-term");
        assert_eq!(terminfo_entry_relative("xterm").unwrap(), "x/xterm");
        assert!(terminfo_entry_relative("").is_err());
        assert!(terminfo_entry_relative("../t").is_err());
        for preset_key in ["TERM", "TERMINFO"] {
            let mut preset = base();
            preset.push((OsString::from(preset_key), OsString::from("dumb")));
            let error = with_terminal_environment(preset, "td-term").unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("spec sets {preset_key}")),
                "{error}"
            );
        }
    }

    /// The grant's entries are the launcher's: outside the compiled spec's
    /// ceilings, and required exactly when the grant is present.
    #[test]
    fn the_terminal_grant_requires_its_entries_beyond_the_spec_ceilings() {
        let required = |term: Option<&str>, terminfo: Option<&str>| {
            let mut environment = vec![
                (
                    OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                    OsString::from("unix:path=/run/user/1000/bus"),
                ),
                (
                    OsString::from("FLATPAK_ID"),
                    OsString::from("org.td.Fixture"),
                ),
                (OsString::from("HOME"), OsString::from("/home/td")),
            ];
            if let Some(term) = term {
                environment.push((OsString::from("TERM"), OsString::from(term)));
            }
            if let Some(terminfo) = terminfo {
                environment.push((OsString::from("TERMINFO"), OsString::from(terminfo)));
            }
            environment.push((
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-0"),
            ));
            environment.push((
                OsString::from("XDG_RUNTIME_DIR"),
                OsString::from("/run/user/1000"),
            ));
            environment
        };
        let granted = required(Some("td-term"), Some("/etc/terminfo"));
        assert!(validate_environment_list(&granted, 1000, None, false, true).is_ok());
        // Without the grant the same two names are a spec's own business.
        assert!(validate_environment_list(&granted, 1000, None, false, false).is_ok());
        for (term, terminfo) in [
            (None, Some("/etc/terminfo")),
            (Some("td-term"), None),
            (Some("td term"), Some("/etc/terminfo")),
            (Some("td-term"), Some("/usr/share/terminfo")),
        ] {
            let short = required(term, terminfo);
            assert!(
                validate_environment_list(&short, 1000, None, false, true).is_err(),
                "{term:?} {terminfo:?}"
            );
            assert!(validate_environment_list(&short, 1000, None, false, false).is_ok());
        }
        // A spec at the entry ceiling still admits the two derived entries,
        // and only those two.
        let mut full = required(None, None);
        let fillers = MAX_ENVIRONMENT_ENTRIES - full.len();
        for index in 0..fillers {
            full.push((OsString::from(format!("E{index:03}")), OsString::from("1")));
        }
        full.sort();
        assert_eq!(full.len(), MAX_ENVIRONMENT_ENTRIES);
        assert!(validate_environment_list(&full, 1000, None, false, false).is_ok());
        let derived = with_terminal_environment(full.clone(), "td-term").unwrap();
        assert_eq!(
            derived.len(),
            MAX_ENVIRONMENT_ENTRIES + TERMINAL_ENVIRONMENT_ENTRIES
        );
        assert!(validate_environment_list(&derived, 1000, None, false, true).is_ok());
        assert!(validate_environment_list(&derived, 1000, None, false, false).is_err());
        let mut over = derived.clone();
        over.push((OsString::from("ZZZ"), OsString::from("1")));
        assert!(validate_environment_list(&over, 1000, None, false, true).is_err());
    }

    /// One bounded regular file, reached through the image's symlink and
    /// resolving inside the database, or no grant.
    #[test]
    fn the_terminal_description_is_one_bounded_entry_of_the_image_database() {
        let root =
            std::env::temp_dir().join(format!("td-jail-authority-terminfo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("database/t")).unwrap();
        fs::write(root.join("database/t/td-term"), b"td-term|td terminal,\n").unwrap();
        fs::create_dir_all(root.join("database/e")).unwrap();
        std::os::unix::fs::symlink("../t/td-term", root.join("database/e/echo")).unwrap();
        fs::create_dir_all(root.join("database/o")).unwrap();
        fs::write(root.join("outside"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("database/o/outside")).unwrap();
        fs::write(
            root.join("database/t/tall"),
            vec![b'x'; usize::try_from(MAX_TERMINFO_ENTRY_BYTES).unwrap() + 1],
        )
        .unwrap();
        std::os::unix::fs::symlink("database", root.join("etc-terminfo")).unwrap();
        let database = Some(root.join("etc-terminfo"));

        let entry = resolve_terminfo_entry(database.as_deref(), "td-term").unwrap();
        assert_eq!(
            entry.path,
            fs::canonicalize(root.join("database/t/td-term")).unwrap()
        );
        // An alias that resolves inside the database is that entry; one that
        // resolves outside is refused however it is spelled.
        assert_eq!(
            resolve_terminfo_entry(database.as_deref(), "echo")
                .unwrap()
                .path,
            entry.path
        );
        let error = resolve_terminfo_entry(database.as_deref(), "outside").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("outside the terminal description database"),
            "{error}"
        );
        let error = resolve_terminfo_entry(database.as_deref(), "vt100").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no description for TERM \"vt100\""),
            "{error}"
        );
        assert!(resolve_terminfo_entry(database.as_deref(), "tall").is_err());
        assert!(resolve_terminfo_entry(database.as_deref(), "../t/td-term").is_err());
        let error = resolve_terminfo_entry(None, "td-term").unwrap_err();
        assert!(error.to_string().contains("host mode"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn required_environment_is_exact_for_the_effective_uid() {
        let environment = [
            (
                OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                OsString::from("unix:path=/run/user/1000/bus"),
            ),
            (
                OsString::from("FLATPAK_ID"),
                OsString::from("org.td.Fixture"),
            ),
            (OsString::from("HOME"), OsString::from("/home/td")),
            (
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-0"),
            ),
            (
                OsString::from("XDG_RUNTIME_DIR"),
                OsString::from("/run/user/1000"),
            ),
        ];
        assert!(validate_environment_list(&environment, 1000, None, false, false).is_ok());
        // A DIFFERENT uid fails on every uid-derived value at once, the bus
        // address among them: an app told to reach /run/user/1000/bus while
        // running as 1001 would find a socket it cannot use, or somebody
        // else's.
        assert!(validate_environment_list(&environment, 1001, None, false, false).is_err());
        // Each required name is required ON ITS OWN. A draft sliced the front
        // of the array instead, which drops one name and then two, so the
        // second assertion passed for the first one's reason and no name after
        // `FLATPAK_ID` was ever exercised alone.
        for dropped in [
            "DBUS_SESSION_BUS_ADDRESS",
            "FLATPAK_ID",
            "HOME",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
        ] {
            let without = environment
                .iter()
                .filter(|(key, _)| key != dropped)
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(
                without.len(),
                environment.len() - 1,
                "{dropped} was not there"
            );
            assert!(
                validate_environment_list(&without, 1000, None, false, false).is_err(),
                "a spec missing {dropped} was accepted"
            );
        }

        // A bus address that is well formed and points somewhere ELSE is the
        // case the uid check cannot see: same uid, different socket. It is
        // refused because the address is not advice — td-jail binds one socket
        // into the jail at one path, and a spec naming another either sends the
        // app to a socket the mount namespace has no bind for, or names a bus
        // outside the runtime directory that the app has no business reaching.
        // The value is checked, not merely the key's presence.
        let elsewhere = environment
            .iter()
            .map(|(key, value)| {
                if key == "DBUS_SESSION_BUS_ADDRESS" {
                    (key.clone(), OsString::from("unix:path=/tmp/bus"))
                } else {
                    (key.clone(), value.clone())
                }
            })
            .collect::<Vec<_>>();
        assert!(
            validate_environment_list(&elsewhere, 1000, None, false, false).is_err(),
            "a spec may not point the app at a bus this jail does not mount"
        );

        let unsorted = [
            (
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-0"),
            ),
            (OsString::from("HOME"), OsString::from("/home/td")),
        ];
        assert!(validate_environment_list(&unsorted, 1000, None, false, false).is_err());
    }

    #[test]
    fn pulse_environment_is_exactly_bound_to_the_permission() {
        let mut environment = vec![
            (
                OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                OsString::from("unix:path=/run/user/1000/bus"),
            ),
            (
                OsString::from("FLATPAK_ID"),
                OsString::from("org.td.Fixture"),
            ),
            (OsString::from("HOME"), OsString::from("/home/td")),
            (
                OsString::from("PULSE_CLIENTCONFIG"),
                OsString::from(crate::permissions::APPLICATION_PULSE_CONFIG_PATH),
            ),
            (
                OsString::from("PULSE_SERVER"),
                OsString::from(crate::permissions::APPLICATION_PULSE_SERVER),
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
        assert!(validate_environment_list(&environment, 1000, None, true, false).is_ok());
        assert!(validate_environment_list(&environment, 1000, None, false, false).is_err());
        environment.retain(|(key, _)| key != "PULSE_SERVER");
        assert!(validate_environment_list(&environment, 1000, None, true, false).is_err());
    }

    #[test]
    fn target_audio_socket_mode_is_exact() {
        let scratch = TestDirectory::new("audio-socket-mode").unwrap();
        let path = scratch.join("native");
        let listener = UnixListener::bind(&path).unwrap();
        drop(listener);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(require_exact_mode(&path, 0o666, "audio").is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(require_exact_mode(&path, 0o666, "audio").is_err());
    }

    /// The shim the td-jail recipe check reaches across the crate boundary
    /// with, exercised on THIS side too.
    ///
    /// Not because that check would miss a broken shim. A draft of this comment
    /// said it could not tell a working shim from one that answers `Ok` to
    /// everything, and that is false: the negative case beside it — the same
    /// spec with the bus moved one path over — fails an always-`Ok` shim.
    ///
    /// What the recipe check cannot do is exercise the contract against a spec
    /// the ENGINE does not compile. The uid it is evaluated against is the
    /// shim's own argument and no compiled spec varies it, so the uid case
    /// below exists only here; and the wiring — text through `parse_spec` into
    /// `validate_environment_list` — is pinned on the side that owns both.
    #[test]
    fn the_spec_environment_shim_runs_the_contract_it_names() {
        let text = "format=1\nname=fixture\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1\nentry=/app/bin/fixture\n\n[Environment]\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nFLATPAK_ID=org.td.Fixture\nHOME=/home/td\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nsockets=wayland\n";
        assert!(
            test_validate_spec_environment(text, 1000).is_ok(),
            "a complete spec must be accepted"
        );
        assert!(
            test_validate_spec_environment(text, 1001).is_err(),
            "the shim must evaluate the contract against the uid it is given"
        );
        assert!(
            test_validate_spec_environment(
                &text.replace("/run/user/1000/bus", "/run/user/1000/elsewhere"),
                1000,
            )
            .is_err(),
            "the shim must reach the VALUE check and not stop at the grammar"
        );
    }

    const SCALED_SPEC: &str = "format=1\nname=fixture\nruntime=/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1\nentry=/app/bin/fixture\n\n[Environment]\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nHOME=/home/td\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n\n[Context]\nsockets=wayland\n\n[Resources]\nmemory-high=1073741824 25%\nmemory-max=1879048192 35%\npids-max=1024\ncpu-max=400000 100000\n";

    #[test]
    fn a_memory_share_resolves_against_the_machine_at_launch() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let spec = parse_spec(SCALED_SPEC).unwrap();
        let resources = spec.permissions.resources();
        let on = |physical: u64| {
            let limits =
                ResolvedResourceLimits::from_policy_on(resources, || Ok(physical)).unwrap();
            assert_eq!(
                (
                    limits.pids_max,
                    limits.cpu_quota_usec,
                    limits.cpu_period_usec
                ),
                (1024, 400_000, 100_000)
            );
            (limits.memory_high_bytes, limits.memory_max_bytes)
        };
        assert_eq!(on(2 * GIB), (GIB, 1_879_048_192));
        assert_eq!(on(32 * GIB), (8 * GIB, 12_025_905_152));
        assert_eq!(on(128 * GIB), (32 * GIB, 48_103_632_896));
        // Host mode reads no machine state: whatever the host, the floors.
        let host = ResolvedResourceLimits::for_launch(resources, true).unwrap();
        assert_eq!(
            (host.memory_high_bytes, host.memory_max_bytes),
            (GIB, 1_879_048_192)
        );
        // An unreadable machine size refuses the launch; it is not guessed.
        let refused = ResolvedResourceLimits::from_policy_on(resources, || {
            Err(invalid("/proc/meminfo has no MemTotal"))
        })
        .unwrap_err();
        assert!(refused.to_string().contains("no MemTotal"), "{refused}");
        // Rounding that closes the gap refuses too.
        let close = SCALED_SPEC
            .replace("1073741824 25%", "4096 10%")
            .replace("1879048192 35%", "8192 11%");
        let close = parse_spec(&close).unwrap().permissions.resources();
        assert!(ResolvedResourceLimits::from_policy_on(close, || Ok(81_920))
            .unwrap_err()
            .to_string()
            .contains("no less than memory-max"));
        // A literal policy reads nothing.
        let literal = parse_spec(&SCALED_SPEC.replace(" 25%", "").replace(" 35%", "")).unwrap();
        let limits =
            ResolvedResourceLimits::from_policy_on(literal.permissions.resources(), || {
                Err(invalid("read"))
            })
            .unwrap();
        assert_eq!(
            (limits.memory_high_bytes, limits.memory_max_bytes),
            (GIB, 1_879_048_192)
        );
        // Stage 2 receives resolved bytes and never resolves again.
        assert_eq!(
            ResolvedResourceLimits::from_stage2(8 * GIB, 12_025_905_152, 1024, 400_000, 100_000)
                .unwrap()
                .memory_max_bytes,
            12_025_905_152
        );
        // The spec grammar refuses a share outside format 3's rules.
        for (from, to) in [
            ("1879048192 35%", "1879048192"),
            ("cpu-max=400000 100000\n", ""),
            ("1073741824 25%", "1073741824 0%"),
        ] {
            assert!(
                parse_spec(&SCALED_SPEC.replace(from, to)).is_err(),
                "{to:?}"
            );
        }
    }

    #[test]
    fn mem_total_is_one_strict_kb_line() {
        const LINUX: &[u8] = b"MemTotal:       32537624 kB\nMemFree:         1046520 kB\nMemAvailable:   20000000 kB\nHugePages_Total:       0\n";
        assert_eq!(mem_total_bytes(LINUX).unwrap(), 32_537_624 * 1024);
        assert_eq!(
            mem_total_bytes(b"MemFree: 1 kB\nMemTotal: 2097152 kB").unwrap(),
            2 * 1024 * 1024 * 1024
        );
        for (text, reason) in [
            (&b""[..], "no MemTotal"),
            (b"MemFree: 1 kB\n", "no MemTotal"),
            (b" MemTotal: 1 kB\n", "no MemTotal"),
            (b"MemTotal: 1 kB\nMemTotal: 1 kB\n", "repeats MemTotal"),
            (b"MemTotal: 1024\n", "not in kB"),
            (b"MemTotal: 1024 KB\n", "not in kB"),
            (b"MemTotal: 1024 kB \n", "not in kB"),
            (b"MemTotal: 1024 MB\n", "not in kB"),
            (b"MemTotal:  kB\n", "not in kB"),
            (b"MemTotal: kB\n", "not in kB"),
            (b"MemTotal: 0 kB\n", "out of range"),
            (b"MemTotal: 01024 kB\n", "not a decimal count"),
            (b"MemTotal: +1024 kB\n", "not a decimal count"),
            (b"MemTotal: -1024 kB\n", "not a decimal count"),
            (b"MemTotal: 10 24 kB\n", "not a decimal count"),
            (b"MemTotal: 1.5 kB\n", "not a decimal count"),
            (b"MemTotal: 0x400 kB\n", "not a decimal count"),
            (b"MemTotal: 18014398509481984 kB\n", "out of range"),
            (b"MemTotal: 99999999999999999999999 kB\n", "out of range"),
            (b"MemTotal: \xff kB\n", "not a decimal count"),
        ] {
            let error = mem_total_bytes(text).unwrap_err().to_string();
            assert!(error.contains(reason), "{text:?}: {error}");
        }
        // The largest count whose bytes fit.
        assert_eq!(
            mem_total_bytes(b"MemTotal: 18014398509481983 kB\n").unwrap(),
            18_014_398_509_481_983 * 1024
        );
        // This host's own file parses.
        assert!(physical_memory_bytes().unwrap() > 0);
    }
}
