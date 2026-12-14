#[path = "../../../td-firstboot/src/ssh_policy.rs"]
#[allow(
    dead_code,
    reason = "the image names the policy's paths; td-firstboot renders it, for these tests too"
)]
mod ssh_policy;
use ssh_policy::{SSHD_HOST_KEY, SSHD_SELFTEST_AUTHORIZED_KEYS};

#[cfg(test)]
use ssh_policy::SSHD_AUTHORIZED_KEYS;

use crate::shared::{
    entry_program, post_rust_inputs, post_rust_tool_farm, AUTOTEST_CMDLINE_TOKEN,
    BOOT_FAIL_TARGET_CMDLINE_TOKEN, BOOT_SUCCESS_WAIT_CMDLINE_PREFIX, DEPLOY_INSTALL_CMDLINE_TOKEN,
    DMABUF_PROBE_PATH, FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN, FIREFOX_AUDIT_CMDLINE_TOKEN,
    FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN, FIREFOX_INPUT_CMDLINE_TOKEN,
    FIREFOX_NETWORK_RUNTIME_MARKER, GIT_HTTPS_RUNTIME_MARKER, GIT_HTTPS_TEST_URL,
    GIT_RUNTIME_MARKER, GREETER_MARKER, KERNEL_AUDIT_CMDLINE_TOKEN, NETTEST_CMDLINE_TOKEN,
    NETTEST_DEFAULT_HOST, NETTEST_DEFAULT_PORT, PDF_OPEN_CMDLINE_TOKEN, PERSIST_READ_CMDLINE_TOKEN,
    PERSIST_WRITE_CMDLINE_TOKEN, POST_RUST_SH, RIPGREP_FD_RUNTIME_MARKER,
    ROOT_SSH_REFUSAL_KEY_FINGERPRINT, ROOT_SSH_REFUSED_MARKER, SERVER_HEALTH_REBOOT_MARKER,
    SERVER_HEALTH_STEADY_MARKER, SETUP_INPUT_CMDLINE_TOKEN, SSHD_JAIL_MARKER, SSHD_MARKER,
    SU_ABSENT_MARKER, SYSTEM_BOOT_SUCCESS_MARKER, SYSTEM_DEPLOY_INSTALL_MARKER,
    SYSTEM_DEPLOY_ROLLBACK_MARKER, SYSTEM_ETC_MUTABLE_MARKER, SYSTEM_ETC_RO_MARKER,
    SYSTEM_LOGIN_DIRECTORY_MARKER, SYSTEM_NET_REACH_MARKER, SYSTEM_NET_RESOLVE_MARKER,
    SYSTEM_NET_UP_MARKER, SYSTEM_PERSIST_READ_MARKER, SYSTEM_PERSIST_WRITE_MARKER,
    SYSTEM_ROOT_RO_MARKER, SYSTEM_SHUTDOWN_MARKER, SYSTEM_STATE_OWNER_MARKER,
    SYSTEM_STATE_WRITABLE_MARKER, TD_APPLICATIONS_PLACED_MARKER, TD_BUSD_RUNTIME_MARKER,
    TD_FETCH_BOOT_MARKER, TD_FIREFOX_BOOT_MARKER, TD_FIREFOX_CONTENT_MARKER,
    TD_FIREFOX_INPUT_FAILED_MARKER, TD_FIREFOX_SECCOMP_AUDIT_MARKER, TD_FIREFOX_SOAK_MARKER,
    TD_FIREFOX_SUPPORT_MARKER, TD_GRANT_REQUEST_MARKER, TD_INIT_RUNTIME_MARKER,
    TD_JAIL_APPLICATION_FILTER_PROBE_MARKER, TD_JAIL_KILL_REAPS_MARKER,
    TD_JAIL_SECCOMP_PROBE_MARKER, TD_JAIL_TRANSITION_MARKER, TD_LOGIN_RUNTIME_MARKER,
    TD_MAIL_BOOT_MARKER, TD_MAIL_ENTRY, TD_MAIL_NAME, TD_NEWS_BOOT_MARKER, TD_NEWS_ENTRY,
    TD_NEWS_NAME, TD_PDF_BOOT_MARKER, TD_PDF_CARD_READY_MARKER, TD_PDF_ENTRY, TD_PDF_NAME,
    TD_PDF_OPENED_MARKER, TD_PORTAL_REQUEST_RUNTIME_MARKER, TD_PORTAL_RUNTIME_MARKER,
    TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER, TD_SANDBOX_ACCOUNT_MARKER, TD_SANDBOX_KERNEL_MARKER,
    TD_SETUP_LIVE_MARKER, TD_SOFTWARE_INSTALL_MARKER, TD_TXT_RUNTIME_MARKER,
    TD_UTIL_RUNTIME_MARKER, TD_WEB_BOOT_MARKER, TD_WEB_ENTRY, TD_WEB_LINK_MARKER,
    TD_WEB_LINK_TARGET, TD_WEB_NAME, UUTILS_RUNTIME_MARKER, VGEM_DMABUF_CMDLINE_TOKEN,
};
use crate::types::{Recipe, Step};
use td_engine::allocation;
#[cfg(test)]
static TEST_ALLOC: allocation::Alloc = allocation::Alloc::UNLIMITED;

use crate::td_boot_protocol;

#[path = "../../../td-busd/src/app_policy.rs"]
#[allow(dead_code)]
mod bus_application_policy;
const BUS_APPLICATION_POLICY: &str = bus_application_policy::PATH;
use bus_application_policy::Class;

const BOOT_SUCCESS_RETRY_SECS: u8 = 3;
/// How many /etc/bootsuccess sweeps the bus marker may be missing for before
/// the script stops waiting for it.
///
/// The bus leg does not set `healthy=0` — see applications/bus.md on why an
/// application must not be able to reach the rollback decision — and that
/// removed something nobody was thinking about: `healthy=0` was also what kept
/// the loop ITERATING. Every other leg still votes, so a sweep in which only
/// the bus failed now runs straight to `td-boot success` and `exit 0`, the
/// marker never prints, and the image oracle reds on a transient — a broker
/// that `restart=always` happened to be restarting during the first sweep.
///
/// So the marker gets a bounded grace of its own, on the SUCCESS gate rather
/// than on `healthy`: while the bus leg has failed fewer than this many times
/// the script keeps sweeping, and after that it proceeds regardless. It is a
/// retry, not a veto — the distinction is the whole point, and it is why the
/// counter can only delay `td-boot success` by a fixed number of seconds
/// instead of withholding it.
const BUS_MARKER_GRACE_SWEEPS: u8 = 2;
const BOOT_SUCCESS_RETRY_MAX_SECS: u8 = 10;
/// What ONE iteration of the boot-success loop may cost on a slow TCG guest: nine
/// `exec-primary` probe blocks, three `td-boot update` passes and a `rollback`. Exactly ONE of
/// those copies an image; what the rest add is deployment-sized READS, and the
/// distinction is worth the words because the QEMU volume budget turns on it
/// — see BOOTSUCCESS below. Named rather than spelled twice because the td-svc
/// backstop and the host's own ceiling are both derived from it, and a figure that
/// drifted between them would leave one of the two killing a healthy boot.
///
/// The eighth block is the session-bus probe, and it costs BOTH: the `td-login`, `sh`
/// and `td-busd` it forks like every other block, and a bounded wait none of the others
/// have. `td-busd probe` allows five seconds over the connect and the answer
/// together — one deadline, not one each, which is why five and not ten — and a
/// broker that is wedged rather than absent spends all five, where an absent one
/// costs nothing because `connect` is refused at once. So this is +7 and not +5: two
/// for an eighth block's spawn, which is the per-block share the old 45 implied, and
/// five for a wait the old figure had no equivalent of. The ninth block is Git's
/// local init/clone/commit/push/reclone/fsck and shell-porcelain workflow. Its local
/// transport forks both service programs and performs pack/object work, so reserve
/// 18 seconds on TCG rather than only the two-second spawn share. A budget that
/// covered only the healthy path would not be a backstop.
#[cfg(test)]
const BOOT_SUCCESS_ITERATION_BUDGET_SECS: u32 = 70;
const BOOT_FAIL_PARK_WAIT_SECS: u8 = 30;
const BOOT_FAIL_PARKED: &str = "td-boot-parked-v1";

// system-x86-64 (re #541, #550): a MINIMAL, TAILORABLE Rust-first Linux
// deployment, selected from persistent Btrfs and entered through kexec onto a
// disk-backed READ-ONLY EROFS root.
//
// This is the "system definition" recipe. It composes artifacts td already builds —
// the `linux-x86-64` kernel (source-built in the Debian build root) and td's own static Rust
// userland — into a first-class deployment bundle:
//
//   boot/{selector-initramfs.cpio,manifest}
//   deployment/{bzImage,initramfs.cpio,root.erofs,debug-size,manifest}
//
// The direct-boot selector initramfs carries td-sh (the shell), td-init (for
// the mount pair), td-boot, td-util and td-kexec; it has no branch that can
// enter a deployment directly, because it links no `/bin/switch_root`. It verifies
// current/previous from the Btrfs volume and kexecs the selected deployment.
// That deployment's distinct initramfs requires the td.deployment handoff,
// re-verifies root.erofs, binds it to a read-only loop device, mounts @var from
// Btrfs, publishes any saved-name account projection and an assembled build's
// os-release read-only, and switch_roots.
// `/etc` keeps its deployment-owned directory and reviewed read-only mounts, with ONE
// reviewed symlink per mutable file out to writable state (the `MUTABLE_ETC` table
// below) rather than an overlay — so the read-only-`/etc` assertion survives while
// per-machine identity still persists; `/home` and `/root` are root-image symlinks
// into `/var`. The real root is store-native: uutils, ripgrep, fd and Git at
// their /td/store paths, a /bin symlink farm, and generated /etc. The
// typed PackErofs step invokes
// the dependency-free control-plane image writer directly; no recipe process can
// execute td-builder through PATH or argv. Strict manifests separately hash the
// selector and the three deployment payloads.
//
// The greeter auto-logs-in a test user to a shell with a welcome banner. EDIT the
// `SYSTEM` const below to tailor the distro (hostname, users, the auto-login user, the
// login shell, the applet set). A producer-rung shape check on the deployment
// bundle and its scratch root tree is the automated build guard; the interactive
// `td-recipe-eval run` boots the selector, kexecs the verified deployment under
// host qemu, and gives you a shell. The headless `td-recipe-eval
// qemu-boot-system` asserts the deployment state machine across repeated boots.
//
// Userland strategy (v0): the static Rust td-init multicall provides the boot
// glue — PID 1, the pivot, and every mount/umount on the machine — the static
// Rust td-login serves the credential switch (/bin/{login,td-login}), td-util the
// diagnostics, td-sh the shell (/bin/{sh,ash,bash}), td-txt the text tools uutils
// lacks, and — since the getty applet landed — the tty setup that was busybox's
// last job here; source-built Rust uutils provides the interactive core
// file/text userland with its declared glibc runtime closure. NO third-party
// multicall is packed at all: every /bin entry resolves into a td-built binary
// or uutils.

//
// Layout: the image is STORE-NATIVE. Every packed binary sits at its
// content-addressed /td/store/<hash>-<name>/bin path, and /bin is a PURE symlink
// farm whose every entry (and /init) points straight into one. There is no
// /usr and no /sbin. Generated system config lives under immutable /etc; the other
// non-store root entries are mountpoints plus /home and /root links into /var.

/// One account materialised into `/etc/passwd`, `/etc/group`, and a home
/// directory. `passwordless` writes an EMPTY password field — convenient for
/// a throwaway VM (the auto-login path bypasses auth anyway). With both account
/// class flags false the password is ordinarily locked; `service_only` selects
/// td-login's distinct non-human service marker instead.
struct User {
    name: &'static str,
    uid: u32,
    gid: u32,
    gecos: &'static str,
    home: &'static str,
    shell: &'static str,
    /// Supplementary groups; the primary group is `name`. NOTE: `build_group` only
    /// materialises `"wheel"` (gid 10) today; declaring any other supplementary group
    /// would be silently dropped from `/etc/group`, so `system_def_is_self_consistent`
    /// rejects it at `cargo test`. To support a new group, give it a gid in
    /// `build_group` first, then it may be named here.
    groups: &'static [&'static str],
    passwordless: bool,
    /// Mark this account with td-login's exact service-only class.
    /// Such an account is refused by login, login -f and ordinary exec-as;
    /// only exec-service-as may enter it.
    service_only: bool,
}

/// Lines as shell words, each in double quotes followed by a space, for a
/// unit to print one per line inside its `sh -c '...'`; every line is the
/// image's own text, with no `"`, `\`, `$`, backquote or `'` in it.
struct QuotedLines(&'static [&'static str]);

impl std::fmt::Display for QuotedLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for line in self.0 {
            write!(f, "\"{line}\" ")?;
        }
        Ok(())
    }
}

/// One application selected into this immutable deployment. The package is a
/// data input: image composition may copy and read its authenticated export,
/// but no recipe command receives its path.
struct ShippedApplication {
    /// Builder-authenticated recipe identity and `/bin` launcher key. This is
    /// distinct from `package`, which is a catalog dependency key.
    name: &'static str,
    package: &'static str,
    package_recipe: fn() -> Recipe,
    /// Whether it runs as the session's human or as its own account, the
    /// workload account ledger's row of its name (td-authd/DESIGN.md,
    /// "Workload account ledger"). No uid: the ledger holds it.
    class: Class,
    /// The runtime key the declaration names.
    runtime: &'static str,
    /// The recipe that builds that runtime as a payload input, or `None` when
    /// it is the declaration's Flathub runtime ref, which td-app fetches into
    /// the account's cache and no recipe builds (applications/updates.md#flathub-applications).
    runtime_recipe: Option<fn() -> Recipe>,
}

/// Which system a definition builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    /// The graphical single-user system: seat, compositor, terminal, session
    /// bus, portal, the shipped applications and the serial-console greeter.
    Desktop,
    /// The headless system (td-svc/DESIGN.md §10, "Profiles"): td-svc runs the
    /// boot-glue units and td-sshd, and nothing graphical is packed. No console
    /// logs anyone in, and no elevation operation is granted.
    Server,
}

/// The distro definition. EDIT THIS to tailor the system, then rebuild and
/// `td-recipe-eval run`.
struct SystemDef {
    /// The recipe stem, and the name of its output.
    stem: &'static str,
    profile: Profile,
    hostname: &'static str,
    os_name: &'static str,
    /// Welcome banner printed by the login shell (via `/etc/profile`).
    motd: &'static str,
    /// The user getty auto-logs-in on ttyS0, through `/etc/autologin` running
    /// the primary selector; it must be the primary account, or the build
    /// refuses (`build_autologin`). td-login refuses forced login for a LOCKED
    /// account, so this user must be `passwordless` —
    /// `system_def_is_self_consistent` holds that.
    autologin: &'static str,
    users: &'static [User],
    applications: &'static [ShippedApplication],
}

const APPLICATION_REGISTRY: &str = crate::shared::TD_APPLICATION_REGISTRY;
const APPLICATION_LAUNCHER_TABLE: &str = crate::shared::TD_APPLICATION_LAUNCHER_TABLE;
const APPLICATION_CONFIG: &str = crate::shared::TD_APPLICATION_CONFIG_PATH;
const PROFILER_OBJECT_INDEX: &str = "/etc/td-profiler-objects.tsv";
const PROFILER_APPLICATION_ROOTS: &str = "/etc/td-profiler-application-roots.tsv";
const PROFILER_CAPTURE_ROOT: &str = "/var/lib/td-profiler/captures";
const PRINCIPALS_PATH: &str = "/etc/td-principals.tsv";
/// td-authd's elevation principal table (applications/privilege-separation.md#elevation, "Principal
/// table"), root's and mode 0444 like the principal registry.
const ELEVATION_TABLE: &str = "/etc/td-elevation.tsv";
const COMPOSITOR_RESERVED_UID: u32 = td_engine::permissions::TD_COMPOSITOR_UID;
const COMPOSITOR_USER: &str = "tdc1000";
const COMPOSITOR_RUNTIME: &str = td_engine::permissions::TD_COMPOSITOR_RUNTIME_PATH;
const WAYLAND_SOCKET: &str = td_engine::permissions::TD_WAYLAND_SOCKET_PATH;
const BROKER_RESERVED_UID: u32 = td_engine::permissions::TD_BROKER_UID;
const BROKER_USER: &str = "tdb1000";
const BROKER_RUNTIME: &str = td_engine::permissions::TD_BUS_RUNTIME_PATH;
const PORTAL_RESERVED_UID: u32 = 991;
const NOTEBOOK_RESERVED_UID: u32 = 989;
const NOTEBOOK_USER: &str = "tdv1000";
const NOTEBOOK_HOME: &str = "/var/lib/td/notebooks/1000";
const PORTAL_USER: &str = "tdp1000";
const PORTAL_RUNTIME: &str = "/run/td-portal/1000";
/// The live installer wizard's identity: only it reaches td-authd's setup
/// intake. No home is created for it, and the wizard runs without `HOME`.
const INSTALLER_UID: u32 = td_engine::permissions::TD_INSTALLER_UID;
const INSTALLER_USER: &str = "tdi1000";
const INSTALLER_HOME: &str = "/run/td-setup";
const PROFILER_USER: &str = "profiler";
const PROFILER_UID: u32 = 997;
const PROFILER_GID: u32 = 997;
const PROFILER_READ_GID: u32 = 996;
const SSHD_PRIVSEP_USER: &str = "sshd";
const SSHD_PRIVSEP_UID: u32 = 995;
const SSHD_PRIVSEP_GID: u32 = 995;
const SSHD_PRIVSEP_PATH: &str = "/run/sshd-empty";
/// The /bin names of td-ssh's binaries, the root tree's check spelling them too.
const SSH_BIN_LINKS: &[(&str, &str)] = &[
    ("ssh", "td-ssh"),
    ("ssh-keygen", "td-ssh-keygen"),
    ("td-ssh", "td-ssh"),
    ("td-ssh-keygen", "td-ssh-keygen"),
    ("td-sshd", "td-sshd"),
];
/// The observer group: its members read td-svc's status socket and
/// `/var/log/svc` (td-svc/DESIGN.md §8, "Observation"). Only the primary
/// account is one, on every image. Reserved: no principal may take 988 as its id.
const SVC_LOG_GROUP: &str = "svc-log";
const SVC_LOG_GID: u32 = 988;
const AUDIO_USER: &str = "audio";
const AUDIO_UID: u32 = td_engine::permissions::TD_AUDIO_UID;
const AUDIO_GID: u32 = td_engine::permissions::TD_AUDIO_GID;
pub(super) const AUDIO_RUNTIME: &str = td_engine::permissions::TD_AUDIO_RUNTIME_PATH;
const PROFILER_CAPTURE_SECS: u16 = 60;
// A failed profiler must not hold an ordinary boot's greeter for 15 minutes.
// Only the exact attribution token selects the longer TCG report allowance.
const PROFILER_EVIDENCE_TIMEOUT_SECS: u16 = 300;
const PROFILER_ATTRIBUTION_EVIDENCE_TIMEOUT_SECS: u16 =
    crate::td_profiler_contract::MAX_EVIDENCE_WAIT_SECS;
const PROFILER_EVIDENCE_SERVICE_TIMEOUT_SECS: u16 = 915;
const FIREFOX_NAME: &str = "firefox";
const FIREFOX_APP_ID: &str = "org.mozilla.firefox";
const SESSION_BUS_SOCKET: &str = td_engine::permissions::TD_BUS_SOCKET_PATH;
const FIREFOX_CONTENT_RGB_A: &str = "ff00ff";
const FIREFOX_CONTENT_RGB_B: &str = "00ff00";
const FIREFOX_HTTPS_DOCUMENT: &str = concat!(
    "<!doctype html><title>TD-FIREFOX-HTTPS-CONTENT-V1</title>",
    "<style>html,body{width:100%;min-height:300vh;margin:0}",
    "body{display:grid;grid-template-columns:1fr 1fr;cursor:crosshair}",
    ".a,.b{height:300vh}.a{background:#ff00ff}.b{background:#00ff00}",
    "#td-input{position:fixed;left:58%;top:0;width:28%;height:100vh;",
    "box-sizing:border-box;border:0;outline:0;opacity:0;z-index:1}",
    "#td-download{position:fixed;left:58%;top:64px;z-index:1}",
    "#td-upload{position:fixed;left:58%;top:104px;z-index:1}",
    "#td-upload::file-selector-button{width:100%;height:100%}",
    "</style><div class=a></div><div class=b></div>",
    "<input id=td-input aria-label=td-input>",
    "<a id=td-download href=download.txt ",
    "download=td-firefox-download.txt>Download</a>",
    "<input id=td-upload type=file aria-label=td-upload>",
    "<span id=td-soak hidden>TD-FIREFOX-SOAK-CONTENT-A-V1</span>",
);
const FIREFOX_HTTPS_SOAK_DOCUMENT: &str = concat!(
    "<!doctype html><title>TD-FIREFOX-HTTPS-SOAK-ALT-V1</title>",
    "<main>alternate Firefox navigation fixture</main>",
    "<span id=td-soak hidden>TD-FIREFOX-SOAK-CONTENT-B-V1</span>",
);
const FIREFOX_DOWNLOAD_FIXTURE: &str = "TD-FIREFOX-DOWNLOAD-V1";
const FIREFOX_AUTOTEST_HOST_ROOT: &str = "/run/user/65536/td-app/firefox";
const FIREFOX_AUTOTEST_PROFILE: &str = "/run/user/1000/td-app/profile";
const FIREFOX_TLS_ROOT: &str = "/run/td-firefox-autotest";
const FIREFOX_TLS_ORIGIN: &str = "/run/td-firefox-autotest/origin";
const FIREFOX_TLS_URL: &str = "https://localhost:8443/content.html";
const FIREFOX_TLS_POLICY: &str = concat!(
    "{\"policies\":{\"Certificates\":{\"Install\":[",
    "\"/etc/firefox/policies/td-firefox-autotest-ca.pem\"",
    "]}}}\n",
);
const FIREFOX_WINDOW_READY_SOCKET: &str = "/run/td-compositor/1000/td-firefox-window-ready";
const PORTAL_WAYLAND_SOCKET: &str = "/run/td-compositor/1000/td-portal-wayland-0";
/// Where the compositor answers `td-ctl`. One constant for the flag the
/// compositor binds and the variable its children inherit, so a session
/// cannot advertise a socket it did not bind.
const CONTROL_SOCKET: &str = "/run/td-compositor/1000/td-control";
const PORTAL_SERVICE_LOG: &str = "/run/td-portal.log";
const PORTAL_FILE_CHOOSER_COMPLETED: &str = "TD-PORTAL-FILE-CHOOSER-COMPLETED";
const FIREFOX_DOWNLOAD_NAME: &str = "td-firefox-download.txt";
const FIREFOX_EVIDENCE_PATH: &str = "/run/td-firefox-evidence-ok";
const FIREFOX_EVIDENCE_TMP_PATH: &str = "/run/.td-firefox-evidence.tmp";
const FIREFOX_EVIDENCE: &str = "td-firefox-evidence-v1";
const SANDBOX_COMPLETION_PATH: &str = "/run/td-sandbox-evidence-complete";
const FIREFOX_COMPLETION_PATH: &str = "/run/td-firefox-evidence-complete";
const FIREFOX_COMPLETION_TMP_PATH: &str = "/run/.td-firefox-evidence-complete.tmp";
const FIREFOX_COMPLETION: &str = "td-firefox-evidence-complete-v1";
const FIREFOX_INPUT_COMPLETION_PATH: &str = "/run/td-firefox-input-complete";
const FIREFOX_INPUT_COMPLETION_TMP_PATH: &str = "/run/.td-firefox-input-complete.tmp";
const FIREFOX_INPUT_COMPLETION: &str = "td-firefox-input-complete-v1";
const FIREFOX_INPUT_STAGES_COMPLETION: &str = "td-firefox-input-stages-complete-v1";
const FIREFOX_SECCOMP_PROBE_PATH: &str = "/var/lib/td-test/td-jail-seccomp-probe";
const FIREFOX_SECCOMP_AUDIT_ERROR_PATH: &str = "/run/td-firefox-seccomp-audit.err";
// kauditd stores notice-level records in the kernel ring even when this
// console threshold keeps them off the emulated serial device. Warnings and
// more severe diagnostics remain visible.
const FIREFOX_AUDIT_CONSOLE_LOGLEVEL: u8 = 5;
const FIREFOX_SECCOMP_AUDIT_WAIT_ITERATIONS: u16 = 30;
// Each td-jail connection has this independent wall-clock deadline. Three
// attempts cover the intentional host/guest hand-off race without multiplying
// a stalled Marionette endpoint into an hour-long service.
const FIREFOX_INPUT_TIMEOUT_SECS: u16 = 60;
const FIREFOX_FOCUS_TIMEOUT_SECS: u16 = 20;
const FIREFOX_INPUT_ATTEMPTS: u16 = 3;
// Five stages the unit retries, and clipboard, which retries its location-bar
// focus inside one td-jail session (two minutes at most) within the same
// allowance.
const FIREFOX_RETRIED_INPUT_STAGES: u16 = 6;
const FIREFOX_DOWNLOAD_TIMEOUT_SECS: u16 = 40;
const FIREFOX_FILE_CHOOSER_TIMEOUT_SECS: u16 = 60;
const FIREFOX_FILE_CHOOSER_STAGES: u16 = 4;
const FIREFOX_DOWNLOAD_OBSERVE_ATTEMPTS: u16 = 20;
const FIREFOX_INPUT_POLL_SLEEP_SECS: u16 = FIREFOX_RETRIED_INPUT_STAGES
    * FIREFOX_INPUT_ATTEMPTS.saturating_sub(1)
    + FIREFOX_DOWNLOAD_OBSERVE_ATTEMPTS;
const FIREFOX_READY_TIMEOUT_SECS: u16 = 180;
const FIREFOX_READY_ATTEMPTS: u16 = 2;
const FIREFOX_RETRY_MARGIN_SECS: u16 = 60;
const FIREFOX_SUPPORT_TIMEOUT_SECS: u16 = 60;
const FIREFOX_SUPPORT_ATTEMPTS: u16 = 3;
const FIREFOX_NETWORK_TIMEOUT_SECS: u16 = 60;
const FIREFOX_SOAK_TIMEOUT_SECS: u16 = 360;
// Two five-second bus-identity probes and two five-second compositor probes
// bracket the soak. Ten more seconds cover the two local procfs probes and
// process-launch scheduling without borrowing the greeter's diagnostic margin.
const FIREFOX_SOAK_BRACKET_MARGIN_SECS: u16 = 30;
// The evidence unit polls itself so its deadline is not widened by td-svc's
// exponential restart backoff. Autotest allows two cold starts plus margin.
const FIREFOX_EVIDENCE_WAIT_ITERATIONS: u16 =
    FIREFOX_READY_TIMEOUT_SECS * FIREFOX_READY_ATTEMPTS + FIREFOX_RETRY_MARGIN_SECS;
/// The wizard's window maps while a first boot's probes still run under
/// TCG; Firefox, a far larger client, is given 180 seconds.
const SETUP_READY_TIMEOUT_SECS: u16 = 120;
// `after=` releases this daemon when firefox-evidence starts, not when its
// atomic completion appears. Cover the evidence poll loop plus every support
// session that can legally extend one of those iterations.
const FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS: u16 = FIREFOX_EVIDENCE_WAIT_ITERATIONS
    + FIREFOX_SUPPORT_TIMEOUT_SECS * FIREFOX_SUPPORT_ATTEMPTS
    + FIREFOX_NETWORK_TIMEOUT_SECS;
// An oracle's Firefox starts once its install from the host's feed and
// td-software's request-path evidence have finished (applications/updates.md#flathub-applications),
// bounded by those two units' timeouts.
const FIREFOX_FETCH_WAIT_SECS: u16 = (svc_timeouts::APPLICATION_FETCH
    + svc_timeouts::SOFTWARE_EVIDENCE
    + svc_timeouts::GRANT_REQUEST) as u16;
/// grant-request asks for its grant at most this many times, a second
/// apart, each answer bounded at 5 seconds, inside its unit's bound.
const GRANT_REQUEST_ATTEMPTS: u32 = 8;
/// How often web-link-evidence asks, a second apart: td-open, while td-web
/// takes its bus name on a thread of its own after its window; then the
/// layout, while td-web paints the link's page, and the portal's log.
const WEB_LINK_OPEN_ATTEMPTS: u32 = 5;
const WEB_LINK_ATTEMPTS: u32 = 10;
/// How often pdf-open-evidence reads the layout, a second apart: for the
/// card to be up and settled, then for td-pdf-view to show the document;
/// and the portal log, as web-link-evidence reads it.
const PDF_CARD_ATTEMPTS: u32 = 30;
const PDF_OPEN_ATTEMPTS: u32 = 30;
/// The one-page PDF pdf-open-evidence asks the portal to open, line by line
/// with its exact cross-reference offsets: a blue square on a 200-point
/// page, which td-pdf-view opens and titles by its name.
const PDF_OPEN_DOCUMENT: &[&str] = &[
    "%PDF-1.7",
    "1 0 obj",
    "<< /Type /Catalog /Pages 2 0 R >>",
    "endobj",
    "2 0 obj",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "endobj",
    "3 0 obj",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>",
    "endobj",
    "4 0 obj",
    "<< /Length 27 >>",
    "stream",
    "0 0 1 rg 20 20 160 160 re f",
    "endstream",
    "endobj",
    "xref",
    "0 5",
    "0000000000 65535 f ",
    "0000000009 00000 n ",
    "0000000058 00000 n ",
    "0000000115 00000 n ",
    "0000000202 00000 n ",
    "trailer",
    "<< /Size 5 /Root 1 0 R >>",
    "startxref",
    "279",
    "%%EOF",
];
/// Where pdf-open-evidence writes it: its name is what the portal captures
/// and td-pdf-view's title shows.
const PDF_OPEN_FILE: &str = "/run/td-pdf-open-evidence.pdf";
/// The directory of the human's grant-request grants Firefox, read-only,
/// and grant-evidence revokes.
const GRANT_EVIDENCE_DIRECTORY: &str = "Pictures";
/// Firefox's account's published grant views and their manifest.
const FIREFOX_GRANT_VIEWS: &str = "/var/lib/td/grant-views/65536";
/// software-evidence polls until this many seconds of uptime have passed,
/// leaving the last poll (a control-socket answer is bounded at 5 seconds)
/// and its report inside the unit's bound.
const SOFTWARE_EVIDENCE_WAIT_SECS: u32 = svc_timeouts::SOFTWARE_EVIDENCE - 30;
/// Firefox's declared runtime, whose store software-evidence reads through
/// root's `runtime-cache` (WORKLOADS.md, "Runtimes").
const FIREFOX_RUNTIME: &str = "freedesktop-platform-25-08";
/// Firefox's account's deploys, which software-evidence requires to hold
/// its application's commit alone: the runtime's tree is the store's.
const FIREFOX_DEPLOYS: &str = "/var/lib/td/applications/65536/.td/flathub/deploy";
// The greeter may observe deployment health before Firefox's fetch and
// first ready timeout start the evidence unit. Its allowance includes that
// offset and each separately bounded Firefox support and staged-input
// attempt.
const FIREFOX_INPUT_PRE_SOAK_WAIT_ITERATIONS: u16 = FIREFOX_FETCH_WAIT_SECS
    + FIREFOX_READY_TIMEOUT_SECS
    + FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS
    + FIREFOX_INPUT_TIMEOUT_SECS * FIREFOX_INPUT_ATTEMPTS * FIREFOX_RETRIED_INPUT_STAGES
    + FIREFOX_FOCUS_TIMEOUT_SECS
    + FIREFOX_DOWNLOAD_TIMEOUT_SECS
    + FIREFOX_FILE_CHOOSER_TIMEOUT_SECS * FIREFOX_FILE_CHOOSER_STAGES
    + FIREFOX_INPUT_POLL_SLEEP_SECS;
// By this many iterations every Firefox oracle has published or failed,
// whichever variant the boot runs.
const FIREFOX_ORACLES_WAIT_ITERATIONS: u16 = FIREFOX_INPUT_PRE_SOAK_WAIT_ITERATIONS
    + FIREFOX_SOAK_TIMEOUT_SECS
    + FIREFOX_SOAK_BRACKET_MARGIN_SECS
    + FIREFOX_SECCOMP_AUDIT_WAIT_ITERATIONS;
// The greeter's allowance: every application oracle is Firefox's.
const APPLICATION_GREETER_WAIT_ITERATIONS: u16 = FIREFOX_ORACLES_WAIT_ITERATIONS;

/// Seconds a terminal application's window must stay up after td-term
/// reported it ready before the evidence unit reads its jail instance: long
/// enough for a program that exits on its configuration to have done so.
const APPLICATION_SETTLE_SECS: u32 = 5;

/// The workspace the applications' windows map on: the control
/// channel makes it active before they start. Not the first: that one is the
/// shell's and Firefox's, whose tiles the physical-input oracle binds at
/// fixed coordinates.
const TERMINAL_APPLICATION_WORKSPACE: u8 = 2;

/// td-web's service account (td-web/DESIGN.md §3), which its fetch
/// service's unit names as well as its registry row.
const WEB_UID: u32 = 65540;
/// td-pdf-view's service account (td-pdf/DESIGN.md §8.5), which its
/// evidence unit asks td-jail as.
const PDF_UID: u32 = 65541;
const MAIL_UID: u32 = 65537;
const NEWS_UID: u32 = 65538;

const SHIPPED_APPLICATIONS: &[ShippedApplication] = &[
    ShippedApplication {
        name: FIREFOX_NAME,
        package: FIREFOX_NAME,
        package_recipe: super::firefox::recipe,
        class: Class::Service,
        runtime: "freedesktop-platform-25-08",
        runtime_recipe: None,
    },
    // The source-built applications: td-owned static programs on the
    // data-only runtime, each a td-ui window of its own. None holds a bus
    // name; the tripwire below counts the applications that do. Each runs
    // under its own ledger account with a private fetch service.
    ShippedApplication {
        name: TD_MAIL_NAME,
        package: TD_MAIL_NAME,
        package_recipe: super::mail::recipe,
        class: Class::Service,
        runtime: "static-runtime",
        runtime_recipe: Some(super::static_runtime::recipe),
    },
    ShippedApplication {
        name: TD_NEWS_NAME,
        package: TD_NEWS_NAME,
        package_recipe: super::news::recipe,
        class: Class::Service,
        runtime: "static-runtime",
        runtime_recipe: Some(super::static_runtime::recipe),
    },
    // 65539 stays reserved: an install enrolled while Claude Code shipped
    // there keeps it in its ledger.
    ShippedApplication {
        name: TD_WEB_NAME,
        package: TD_WEB_NAME,
        package_recipe: super::web::recipe,
        class: Class::Service,
        runtime: "static-runtime",
        runtime_recipe: Some(super::static_runtime::recipe),
    },
    // td-pdf-view, td's PDF viewer, under its own service account as web
    // is: the portal hands it the documents the person gives it on the
    // open-with card (td-pdf/DESIGN.md §8.5).
    ShippedApplication {
        name: TD_PDF_NAME,
        package: TD_PDF_NAME,
        package_recipe: super::pdf::recipe,
        class: Class::Service,
        runtime: "static-runtime",
        runtime_recipe: Some(super::static_runtime::recipe),
    },
];

/// Account names are written into the colon-separated /etc/{passwd,group}
/// this recipe generates, where one carrying `:` would silently restructure the
/// account database. Generated root shell reaches the human account through
/// `exec-primary` and the quoted `$health_user` it reports, never by a name
/// spliced into the script, and the plain-name rule would keep one safe there.
/// This is the hazard `valid_home` below guards, applied to the other account
/// string.
///
/// The grammar is td-login's own `plausible_name`, so a name this accepts is one the
/// image's `login` will look up (`the_account_grammar_matches_the_one_td_login_uses`
/// pins the two together).
#[cfg(test)]
fn valid_account_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
fn valid_home(uid: u32, home: &str) -> bool {
    // Home strings are embedded unquoted in generated PID-1 shell.
    if uid == 0 {
        return home == "/root";
    }
    if uid == 986 {
        return home == "/var/lib/td-admin";
    }
    if uid == 985 {
        return home == "/var/lib/td-admin-build";
    }
    if uid == NETD_UID {
        return home == NETD_RUNTIME;
    }
    if uid == td_engine::flathub_app::RUNTIME_UID {
        return home == td_engine::flathub_app::RUNTIME_STORE;
    }
    if uid == AUDIO_UID {
        return home == AUDIO_RUNTIME;
    }
    if uid == NOTEBOOK_RESERVED_UID {
        return home == NOTEBOOK_HOME;
    }
    if uid == PORTAL_RESERVED_UID {
        return home == PORTAL_RUNTIME;
    }
    if uid == BROKER_RESERVED_UID {
        return home == BROKER_RUNTIME;
    }
    if uid == COMPOSITOR_RESERVED_UID {
        return home == COMPOSITOR_RUNTIME;
    }
    if uid == INSTALLER_UID {
        return home == INSTALLER_HOME;
    }
    home.strip_prefix("/home/").is_some_and(|name| {
        name != "."
            && name != ".."
            && !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

// Locked (`!`): no td-login path or sshd admits root
// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch).
const ROOT_ACCOUNT: User = User {
    name: "root",
    uid: 0,
    gid: 0,
    gecos: "root",
    home: "/root",
    shell: "/bin/sh",
    groups: &[],
    passwordless: false,
    service_only: false,
};

const PROFILER_ACCOUNT: User = User {
    name: PROFILER_USER,
    uid: PROFILER_UID,
    gid: PROFILER_GID,
    gecos: "System Profiler",
    home: "/home/profiler",
    shell: "/bin/sh",
    groups: &[],
    passwordless: false,
    service_only: false,
};

/// td-netd's own, which it drops to after preparing what only root can
/// (td-netd/src/privilege.rs). Named by value there and in td-install, and
/// `netd_account_is_the_one_its_crates_name` holds them together.
const NETD_UID: u32 = 984;
const NETD_RUNTIME: &str = "/run/td-netd";
const NETD_ACCOUNT: User = User {
    name: "td-netd",
    uid: NETD_UID,
    gid: NETD_UID,
    gecos: "Network Service",
    home: NETD_RUNTIME,
    shell: "/bin/false",
    groups: &[],
    passwordless: false,
    service_only: true,
};

/// The Flathub runtime account (WORKLOADS.md, "Runtimes"): td-app's runtime
/// verbs run as it, through root's `runtime-cache` and `application-cache`
/// operations alone, and its home is the runtime store td-firstboot makes.
/// The desktop's alone, since only it declares Flathub applications.
/// `runtime_account_is_the_one_its_crates_name` holds td-login's and
/// td-firstboot's copies to the engine's.
const RUNTIME_ACCOUNT: User = User {
    name: td_engine::flathub_app::RUNTIME_ACCOUNT,
    uid: td_engine::flathub_app::RUNTIME_UID,
    gid: td_engine::flathub_app::RUNTIME_UID,
    gecos: "Flathub Runtimes",
    home: td_engine::flathub_app::RUNTIME_STORE,
    shell: "/bin/false",
    groups: &[],
    passwordless: false,
    service_only: true,
};

const ADMIN_ACCOUNT: User = User {
    name: "td-admin",
    uid: 986,
    gid: 986,
    gecos: "Remote Administration",
    home: "/var/lib/td-admin",
    shell: "/bin/td-admin",
    groups: &[],
    passwordless: false,
    service_only: false,
};
const ADMIN_BUILD_ACCOUNT: User = User {
    name: "td-admin-build",
    uid: 985,
    gid: 985,
    gecos: "System Update Builder",
    home: "/var/lib/td-admin-build",
    shell: "/bin/false",
    groups: &[],
    passwordless: false,
    service_only: true,
};

const INSTALLER_ACCOUNT: User = User {
    name: INSTALLER_USER,
    uid: INSTALLER_UID,
    gid: INSTALLER_UID,
    gecos: "Live Installer",
    home: INSTALLER_HOME,
    shell: "/bin/false",
    groups: &[],
    passwordless: false,
    service_only: true,
};

const PRIMARY_ACCOUNT: User = User {
    name: "tester",
    uid: 1000,
    gid: 1000,
    gecos: "Test User",
    home: "/home/tester",
    shell: "/bin/sh",
    groups: &["wheel"],
    passwordless: true,
    service_only: false,
};

// ── EDIT THIS to tailor the distro ─────────────────────────────────────────────
const SYSTEM: SystemDef = SystemDef {
    stem: "system-x86-64",
    profile: Profile::Desktop,
    hostname: "td",
    os_name: "td",
    // NOTE: td-builder's config reader now decodes JSON as UTF-8 (the shared
    // engine/src/json.rs, same codec td-recipe-eval emits with), so a multi-byte
    // char here round-trips intact. Keeping /etc strings ASCII is still the safe
    // default for the minimal boot console — use '-' rather than an em-dash unless
    // you've confirmed the console renders the glyph.
    motd: "\n  Welcome to td - a source-built, Rust-first Linux.\n  \
           Selected from persistent Btrfs onto a read-only erofs root.\n  \
           Edit recipes/src/recipes/system-x86-64.rs (the SYSTEM const) to tailor it.\n  \
           Type 'exit' (or Ctrl-D) to power off the VM; Ctrl-A X quits qemu.\n\n",
    autologin: "tester",
    users: &[
        ROOT_ACCOUNT,
        PROFILER_ACCOUNT,
        ADMIN_ACCOUNT,
        ADMIN_BUILD_ACCOUNT,
        NETD_ACCOUNT,
        RUNTIME_ACCOUNT,
        User {
            name: NOTEBOOK_USER,
            uid: NOTEBOOK_RESERVED_UID,
            gid: NOTEBOOK_RESERVED_UID,
            gecos: "Personal Vault",
            home: NOTEBOOK_HOME,
            shell: "/bin/false",
            groups: &[],
            passwordless: false,
            service_only: true,
        },
        User {
            name: PORTAL_USER,
            uid: PORTAL_RESERVED_UID,
            gid: PORTAL_RESERVED_UID,
            gecos: "Session Portal",
            home: PORTAL_RUNTIME,
            shell: "/bin/false",
            groups: &[],
            passwordless: false,
            service_only: true,
        },
        User {
            name: BROKER_USER,
            uid: BROKER_RESERVED_UID,
            gid: BROKER_RESERVED_UID,
            gecos: "Session Bus Broker",
            home: BROKER_RUNTIME,
            shell: "/bin/false",
            groups: &[],
            passwordless: false,
            service_only: true,
        },
        User {
            name: COMPOSITOR_USER,
            uid: COMPOSITOR_RESERVED_UID,
            gid: COMPOSITOR_RESERVED_UID,
            gecos: "System Compositor",
            home: COMPOSITOR_RUNTIME,
            shell: "/bin/false",
            groups: &[],
            passwordless: false,
            service_only: true,
        },
        User {
            name: AUDIO_USER,
            uid: AUDIO_UID,
            gid: AUDIO_GID,
            gecos: "System Audio",
            home: AUDIO_RUNTIME,
            shell: "/bin/false",
            groups: &[],
            passwordless: false,
            service_only: true,
        },
        INSTALLER_ACCOUNT,
        PRIMARY_ACCOUNT,
    ],
    applications: SHIPPED_APPLICATIONS,
};

/// The server variant: the same boot path and primary account, no session
/// service accounts, no graphical stack and no shipped applications
/// (td-svc/DESIGN.md §10, "Profiles"). `autologin` names the primary account the
/// health probes run as; no console logs it in.
const SERVER: SystemDef = SystemDef {
    stem: "server-x86-64",
    profile: Profile::Server,
    hostname: "td-server",
    motd: "\n  td server - a source-built, Rust-first Linux.\n  \
           td-svc supervises the system units and td-sshd; nothing graphical runs.\n  \
           A provisioned td-admin SSH key can update the installed deployment.\n\n",
    users: &[
        ROOT_ACCOUNT,
        ADMIN_ACCOUNT,
        ADMIN_BUILD_ACCOUNT,
        PROFILER_ACCOUNT,
        NETD_ACCOUNT,
        INSTALLER_ACCOUNT,
        PRIMARY_ACCOUNT,
    ],
    applications: &[],
    ..SYSTEM
};

impl SystemDef {
    fn desktop(&self) -> bool {
        self.profile == Profile::Desktop
    }
}

const UI_USER: &str = "tester";
const UI_UID: u32 = td_engine::application_spec::APPLICATION_UID;
const UI_GID: u32 = 1000;
/// The stock autologin home as named by the image's users table.
/// Firstboot resolves the live primary account before preparing application state.
#[cfg(test)]
const UI_HOME: &str = "/home/tester";
const TD_PORTAL_SETTINGS_PATH: &str = "/etc/td-portal-settings";
const TD_PORTAL_SETTINGS: &str = include_str!("../../../td-portal/default-settings.conf");
// ────────────────────────────────────────────────────────────────────────────────

/// The real-root `/bin` is split across six closed applet farms plus the
/// open-ended application farm. The closed farms dispatch
/// on argv[0]'s basename except td-sh, which answers to both its names with one
/// program: the static Rust **td-sh** (the shell — see `TD_SH_APPLETS`), the static
/// Rust **td-init** (the boot glue and the tty setup — see `TD_INIT_FARM`), the static
/// Rust **td-login** (the credential switch — see `TD_LOGIN_APPLETS`), the static Rust
/// **td-txt** (grep/sed — see `TD_TXT_APPLETS`), the static Rust **td-util**
/// (diagnostics), and the dynamically-linked Rust **uutils** `coreutils` (the core
/// file/text userland — #547's cutover). A name goes in exactly one list;
/// `shape_check` asserts the owning binary actually provides it.
///
/// The application farm is empty until the jail exists. BusyBox is gone: `getty` was
/// the last name it held,
/// and it moved to td-init with the `TCGETS`/`TCSETS` amendment that lets the multicall
/// set a line's speed and put it back in canonical mode. The binary went with the name:
/// nothing packs it, `/bin/busybox` is not a symlink any more, and
/// `nothing_on_the_image_is_busybox` is what keeps it that way. Every /bin entry now
/// resolves into a binary td built from source — the four static multicalls, uutils,
/// ripgrep, fd and the SSH daemon.
/// td-util also serves find and xargs. Only find gets a public link.

/// All shell names run td-sh. `ash` preserves the busybox spelling and
/// `bash` supports installer scripts that use td-sh's extended conditionals
/// and indexed arrays. The name does not promise full Bash compatibility.
///
/// `sh` was the last THIRD-PARTY program either initramfs ran, so nothing in either
/// archive is a program td did not build. That used to be a claim about the ARCHIVES
/// alone, because the real root still served `getty` from the multicall; with getty on
/// td-init it holds for the whole image.
const TD_SH_APPLETS: &[&str] = &["sh", "ash", "bash"];

/// The text userland, served by the static td-txt multicall — the `grep` and `sed` busybox
/// used to own, because uutils ships neither. Like every other farm here it dispatches on
/// argv[0]'s basename, so a `/bin/<applet>` -> td-txt symlink runs that applet; like td-util
/// and td-init (and unlike uutils) it is an ET_EXEC with an EMPTY runtime closure.
///
/// These names are LOAD-BEARING, which is what separates this farm from td-util's: the real
/// root's `/etc/rootcheck` decides whether the boot is healthy with eight `grep -Eq` runs over
/// `/proc/mounts` and `/etc/machine-id`, and `/etc/profile`, `/etc/netup`, `/etc/bootsuccess`
/// and `/etc/bootfail` each read `/proc/cmdline` with one. So every boot runs this binary
/// before it can report success, and a grep that answered wrongly would not fail loudly — it
/// would quietly mark a broken root healthy. That is why the corpus (td-txt/spec) had to
/// cover those exact invocation shapes before this list existed.
///
/// The fifth was busybox's last text call on the image — an `awk` field test over
/// `/proc/mounts`. It decided boot health from a farm the conformance corpus does not
/// cover, so moving it here put every text predicate in that decision under the corpus.
///
/// `/proc` files stat as zero-length, so the applets must read them as streams rather than
/// sizing a buffer from `st_size`; td-txt reads whole inputs by `read_to_end`, and the
/// greeter probe below re-proves it on the booted image against the real `/proc/mounts`.
const TD_TXT_APPLETS: &[&str] = &["grep", "sed"];

/// Names the busybox retirement DROPS rather than reimplementing as a td app: nothing on
/// the image calls any of them. Listed rather than merely absent so the drop is checkable —
/// `shape_check` asserts the staged root packs no such `/bin` entry, and
/// `dropped_applets_stay_dropped` makes putting one back a deliberate deletion here.
///
/// td-util serves less as the pager.
/// The check for xargs stays in Rust because the recipe command guard
/// rejects findutils names in build scripts.
const DROPPED_APPLETS: &[&str] = &["vi", "more"];
/// The credential switch, served by the static td-login multicall — the busybox applet
/// that changes WHO A PROCESS IS. It is its own binary, with its own entry in UNSAFE.md,
/// because a credential-ordering bug in it is privilege escalation rather than a
/// malfunction: `setuid(2)` before `setgroups(2)` drops the uid and silently keeps the
/// previous holder's supplementary groups. td-login/THREAT-MODEL.md is the specification.
///
/// The stock console enters login's forced-session path through login-primary;
/// health probes use `PRIMARY_PROBE_LAUNCHER`. There is no `su`
/// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch),
/// and the shape check refuses a `/bin/su`. The boot exercises the
/// session and credential behavior, while login's basename dispatch is covered by
/// unit tests and the image shape check pins its symlink. TD_LOGIN_RUNTIME_MARKER
/// also verifies that a working session retained no unexpected credentials.
///
/// td-login is an ET_EXEC with an EMPTY runtime closure: a `login` that dies with the
/// dynamic closure locks an operator out of the console exactly when the closure is what
/// broke.
const TD_LOGIN_APPLETS: &[&str] = &["login"];

/// The boot glue, served by the static td-init multicall — the busybox applets that need a
/// RAW SYSCALL, which is why they are a separate binary from td-util's
/// `#![forbid(unsafe_code)]` farm. Unlike every other farm here these names are LOAD-BEARING:
/// `/init` is PID 1, `switch_root` is the stage-1 pivot, `mount`/`umount` bring up and
/// release every filesystem the machine has (both `/init` scripts, sysinit, td-boot and
/// `/etc/shutdown`), `hostname` runs through td-firstboot at sysinit (uutils
/// ships no `hostname` at all), and `reboot` is how a boot ends. So this farm is not merely
/// symlinked and probed; the image's actual boot path runs it, and `shape_check` additionally
/// dry-runs the shipped `/etc/inittab` through the packed binary so a table PID 1 would
/// reject reds the BUILD rather than the boot.
///
/// td-init is an ET_EXEC with an EMPTY runtime closure, which is what lets the same binary
/// serve the pre-pivot initramfs (where no loader exists) and the real root's `/bin`.
///
/// ONE table, name paired with the way the greeter proves that name on the booted image, so
/// a farm entry cannot exist without a probe or a probe without a farm entry — the shape the
/// td-util cutover had to add a separate test to get.
const TD_INIT_FARM: &[(&str, Probe)] = &[
    // Probed by REFUSAL even though it is reversible, because the success path is not free:
    // cttyhack's whole job is `setsid(2)` + `TIOCSCTTY`, and the health target inherits
    // init's /dev/console on stdin, so a run-it probe claims the LIVE console once per boot.
    // That normally EPERMs (getty holds ttyS0 by then), but `::once:` jobs start before the
    // respawned tty session, so there is a window where the claim succeeds and the probe —
    // exiting immediately as a session leader — vhangups it. That cost stands whatever
    // else uses the applet. The usage refusal still pins the packed name and its
    // dispatch.
    ("cttyhack", Probe::Refuses("", "usage: cttyhack")),
    // Probed by REFUSAL for `mount`'s reason, which is its own: with no arguments this
    // MOUNTS, and the greeter is unprivileged so a real run would EPERM anyway. The
    // refusal proves the packed name and that arguments are read before /dev is touched.
    // Its boot use is the sysinit line below, which is where the real exercise happens.
    (
        "devpts",
        Probe::Refuses("--not-an-option", "takes no arguments"),
    ),
    // Probed by REFUSAL, and this one could not be anything else: a getty that RAN
    // would claim a terminal, put a session on it and exec the login program — on the
    // greeter's own console, mid-boot. The refusal still proves the packed name, the
    // argv[0] dispatch, and the property the shipped `/etc/tty-session` line depends
    // on: the command line is parsed before any terminal is opened or any session
    // made. Its success path is proven by the boot itself, since this applet is how
    // the machine reaches a login prompt at all.
    ("getty", Probe::Refuses("", "usage: getty")),
    (
        "halt",
        Probe::Refuses("--not-an-option", "unrecognised argument"),
    ),
    ("hostname", Probe::ReadsBackHostname),
    // The shipped table, parsed by the binary that will be PID 1 next boot.
    ("init", Probe::Runs("--dry-run -f /etc/inittab")),
    // Probed by REFUSAL for the same reason `mount` is: attaching a loop device SUCCEEDS
    // destructively, and the greeter is unprivileged so a real attach would EPERM anyway.
    // The refusal proves the packed name and the argv[0] dispatch, and that arguments are
    // parsed before any ioctl — which is what stops a mistyped device from being bound.
    // The BOOT use is initramfs-only (the deployment phase binds the root loop), so this
    // probe on the real root is the only automated exercise the applet's dispatch gets:
    // the ioctl itself needs privilege no test here has.
    (
        "losetup",
        Probe::Refuses("--not-an-option", "usage: losetup"),
    ),
    // Probed by REFUSAL, though for the opposite reason to the three below: mount SUCCEEDS
    // destructively. A probe that mounted something would change the running system's mount
    // table to prove a symlink, and the greeter is unprivileged so the interesting paths
    // would EPERM anyway. The refusal proves the packed name, the argv[0] dispatch, and the
    // property every fixed mount line on this image rests on — arguments are parsed before
    // any syscall, so a typo cannot mount over a directory the boot needs.
    (
        "mount",
        Probe::Refuses("--not-an-option", "unrecognised argument"),
    ),
    (
        "poweroff",
        Probe::Refuses("--not-an-option", "unrecognised argument"),
    ),
    (
        "reboot",
        Probe::Refuses("--not-an-option", "unrecognised argument"),
    ),
    // /etc holds no init, so this is refused by the INIT-RESOLUTION check — the first of
    // the two fail-early guards, and the only one a read-only root can drive without
    // building a candidate NEWROOT. The mount-point guard behind it is exercised at build
    // time, where shape_check can construct a directory holding a real init. Nothing is
    // moved either way, and the greeter is unprivileged, so mount(2)/chroot(2) would EPERM
    // even if both regressed — which is why this matches the DIAGNOSTIC, not a bare
    // non-zero exit that an EPERM would also produce.
    (
        "switch_root",
        Probe::Refuses("/etc /init", "refusing to switch"),
    ),
    // The one applet on this image whose SUCCESS path can end the boot as thoroughly as
    // `reboot`: `umount -a` releases the root. So it is proven by its refusal too — and the
    // bad option is the sharpest case, since a parser that fell through to `-a` would take
    // the greeter's own filesystems away.
    (
        "umount",
        Probe::Refuses("--not-an-option", "unrecognised argument"),
    ),
    // Probed by REFUSAL: its success path turns swap on, which the desktop's
    // `zram` unit already did at boot, and the greeter is unprivileged. The
    // refusal proves the packed name and that arguments are read before any
    // device is touched.
    (
        "zram-swap",
        Probe::Refuses("--not-an-option", "usage: zram-swap"),
    ),
];

/// The desktop's swap, as `/proc/swaps` lists it once zram-swap ran: the device, a
/// partition, and priority 100 last on its line. Pasted into the health target's
/// single-quoted `sh -c`, so it holds no `'`.
const ZRAM_SWAP_PROBE: &str = "/bin/rg -q \"^/dev/zram0\\s+partition\\s.*\\s100$\" /proc/swaps || \
     { echo \"td-init: /proc/swaps lists no /dev/zram0 at priority 100\"; i=0; }; ";

/// How the greeter proves one td-init farm name on the booted image. Three of these applets
/// are IRREVERSIBLE — running them successfully ENDS the boot — so they are proven by their
/// REFUSAL instead. That is not a weaker proof of the shipped symlink and argv[0] dispatch
/// (the binary still had to run in order to refuse), and it is a sharper proof of the
/// contract that matters most for a name a typo can fire: options are parsed before anything
/// irreversible happens. Their SUCCESS path is proven by the boot itself — `reboot` is how
/// the oracle's VM powers off.
enum Probe {
    /// Must exit 0 with these arguments.
    Runs(&'static str),
    /// Must exit NON-ZERO with these arguments AND say so with this diagnostic. The
    /// diagnostic is half the assertion: an unprivileged EPERM from the syscall would also
    /// exit non-zero, and that would prove the applet TRIED — the opposite of the contract.
    Refuses(&'static str, &'static str),
    /// Must print the hostname `sysinit` set from /etc/hostname — the only way to see that
    /// hostname provisioning actually took, since it runs long before the greeter exists.
    ReadsBackHostname,
}

/// Whether the text a token follows leaves it in shell COMMAND position.
///
/// A heuristic, and stated as one: deciding this exactly needs a shell grammar.
/// It errs toward CALLING it a command (an unrecognised introducer is treated as
/// one only when the token starts a word after nothing else), so the guard that
/// uses it fails closed. Enough for generated scripts, whose shapes this file
/// writes itself.
#[cfg(test)]
fn in_command_position(before: &str) -> bool {
    let head = before.trim_end_matches([' ', '\t']);
    // A trailing backslash is a shell line-continuation, so what decides position
    // is whatever precedes IT. Stripped before the separator test but never
    // together with the newline: doing both at once removes the very `\n` that
    // says "start of line", which is the commonest command position there is.
    let head = if head.ends_with('\\') {
        head.trim_end_matches('\\').trim_end_matches([' ', '\t'])
    } else {
        head
    };
    if head.is_empty() {
        return true;
    }
    // `)` closes a `case` pattern, and this file writes that shape.
    for sep in [
        "\n", "\r", ";", "&", "|", "(", ")", "`", "{", "&&", "||", "!",
    ] {
        if head.ends_with(sep) {
            return true;
        }
    }
    // An opening quote is command position ONLY as the body of `-c`. Treating every
    // quote that way would flag `echo "td-util: ..."`, which is prose, not a call —
    // and a guard that cries wolf on its own diagnostics gets deleted.
    if let Some(rest) = head.strip_suffix(['\'', '"']) {
        if rest.trim_end_matches([' ', '\t']).ends_with("-c") {
            return true;
        }
    }
    // An assignment prefix (`VAR=value cmd`) also leaves a command next.
    if head.rsplit([' ', '\t', '\n']).next().is_some_and(|w| {
        let mut parts = w.splitn(2, '=');
        parts
            .next()
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || c == '_'))
            && parts.next().is_some()
    }) {
        return true;
    }
    // Keywords that introduce a command WITHOUT being punctuation. Matched on a
    // word boundary, so a mention ending in one (`motif`, `ado`) is not read as
    // an introducer — the punctuation above cannot collide that way, these can.
    for word in [
        "if", "elif", "then", "else", "while", "until", "do", "done", "exec", "command", "env",
    ] {
        if let Some(rest) = head.strip_suffix(word) {
            if rest.is_empty() || !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                return true;
            }
        }
    }
    false
}

/// The applet names a multicall's own `APPLETS` table lists, read from its source.
///
/// The shipped roster is that table; restating it here would be a second list to drift.
#[cfg(test)]
fn applet_table(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let Some(start) = source.match_indices("const APPLETS").next().map(|(i, _)| i) else {
        return names;
    };
    let body = source.get(start..).unwrap_or("");
    let end = body
        .match_indices("];")
        .next()
        .map(|(i, _)| i)
        .unwrap_or(body.len());
    for (idx, _) in body.get(..end).unwrap_or("").match_indices("(\"") {
        let rest = body.get(idx.saturating_add(2)..).unwrap_or("");
        let name: String = rest.chars().take_while(|c| *c != '"').collect();
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

fn td_init_applets() -> Vec<&'static str> {
    TD_INIT_FARM.iter().map(|(name, _)| *name).collect()
}

/// The greeter's proof for one farm name, generated from the table so the probe and the
/// shipped symlink can never cover different sets. Each segment clears the marker gate
/// (`i=0`) on failure and names the applet, so the oracle's console tail says WHICH one
/// broke instead of only that the marker was absent.
/// Double quotes only, never single: these segments are pasted inside the health target's
/// single-quoted `exec-primary -- /bin/sh -c '…'` argument, where one `'` would end it and
/// hand the rest to the wrong shell.
fn td_init_probe(applet: &str, probe: &Probe) -> String {
    match probe {
        // Captured, not discarded: the one Runs probe is `init --dry-run` over the shipped
        // table, and its per-line parse diagnostics ARE the answer to why it refused.
        // shape_check prints them at build time; a boot-time rejection deserves the same.
        Probe::Runs(args) => format!(
            "if e=$(/bin/{applet} {args} 2>&1); then :; \
             else echo \"td-init: /bin/{applet} failed: $e\"; i=0; fi; "
        ),
        // if/else, not `&&` then an unconditional `case`: the two failures are mutually
        // exclusive, and running both would report an applet that RAN a bogus argument as
        // also having refused it wrongly. The wrong-diagnostic arm echoes what it actually
        // got, since that arm fires precisely when the expected text is not what to look for.
        Probe::Refuses(args, says) => format!(
            "if e=$(/bin/{applet} {args} 2>&1); then \
             echo \"td-init: /bin/{applet} ran a bogus argument instead of refusing it\"; i=0; \
             else case \"$e\" in *\"{says}\"*) ;; \
             *) echo \"td-init: /bin/{applet} refused without saying {says}: $e\"; i=0 ;; esac; fi; "
        ),
        Probe::ReadsBackHostname => format!(
            "n=$(/bin/cat /etc/hostname) && [ -n \"$n\" ] && \
             [ \"$(/bin/{applet})\" = \"$n\" ] || \
             {{ echo \"td-init: /bin/{applet} did not read back the configured name\"; i=0; }}; "
        ),
    }
}

/// The diagnostics userland, served by the static td-util multicall — the busybox names
/// uutils does not provide, and both SHA-2 applets, which the uutils build leaves out.
/// Like busybox and uutils it dispatches on argv[0]'s basename, so
/// a `/bin/<applet>` -> td-util symlink runs that applet. Unlike uutils it is an ET_EXEC
/// with an EMPTY runtime closure, so these entries keep working when no dynamic loader
/// would: a diagnostics tool that dies with the closure is useless exactly when it is
/// needed. `shape_check` probes each name against the packed binary's own `--list`, so an
/// entry td-util does not serve reds the build rather than shipping a `/bin` name that
/// dispatches to nothing.
const TD_UTIL_APPLETS: &[&str] = &[
    "clear",
    "diff",
    "flock",
    "which",
    "free",
    "ps",
    "dmesg",
    "hwcheck",
    "less",
    "tar",
    "sha256sum",
    "sha512sum",
];

/// The core file/text userland, served by the uutils `coreutils` multicall (#547). Every
/// name must be a coreutils utility the built binary implements. Unlike td-util's, the
/// names are not probed against `coreutils --list` at build time, though the recipe's
/// tool farm runs this binary in the sandbox. A missing applet surfaces on the boot
/// oracle; the engine-native runtime closure step proves every referenced store item is
/// declared and stages it at its canonical path. uutils is dynamically linked, so — unlike static busybox — it pulls its
/// reachable runtime store closure onto the erofs root.
const UUTILS_APPLETS: &[&str] = &[
    "uname", "ls", "cat", "echo", "printf", "pwd", "cp", "mv", "rm", "mkdir", "rmdir", "ln", "id",
    "env", "df", "du", "chmod", "chown", "sleep", "sync", "wc", "head", "tail", "sort", "date",
    "whoami", "tty", "dd", "mktemp", "seq", "touch", "mknod", "kill", "readlink", "basename",
    "dirname", "true", "false", "printenv", "link", "unlink", "cut", "tr", "expr", "tee", "uniq",
    "install", "mkfifo", "timeout", "yes", "fold", "stat",
];

enum UutilsProbe {
    Output {
        applet: &'static str,
        args: &'static str,
        expected: &'static str,
    },
    Succeeds(&'static str),
    Fails(&'static str),
    Cut,
    Tr,
    Expr,
    Printenv,
    Link,
    Unlink,
    Tee,
    Uniq,
    Install,
    Mkfifo,
}

const UUTILS_BEHAVIOR_PROBES: &[UutilsProbe] = &[
    UutilsProbe::Output {
        applet: "basename",
        args: "/tmp/td-uutils-probe/source",
        expected: "source",
    },
    UutilsProbe::Output {
        applet: "dirname",
        args: "/tmp/td-uutils-probe/source",
        expected: "/tmp/td-uutils-probe",
    },
    UutilsProbe::Succeeds("true"),
    UutilsProbe::Fails("false"),
    UutilsProbe::Cut,
    UutilsProbe::Tr,
    UutilsProbe::Expr,
    UutilsProbe::Printenv,
    UutilsProbe::Link,
    UutilsProbe::Unlink,
    UutilsProbe::Tee,
    UutilsProbe::Uniq,
    UutilsProbe::Install,
    UutilsProbe::Mkfifo,
];

impl UutilsProbe {
    fn applet(&self) -> &'static str {
        match self {
            Self::Output { applet, .. } | Self::Succeeds(applet) | Self::Fails(applet) => applet,
            Self::Cut => "cut",
            Self::Tr => "tr",
            Self::Expr => "expr",
            Self::Printenv => "printenv",
            Self::Link => "link",
            Self::Unlink => "unlink",
            Self::Tee => "tee",
            Self::Uniq => "uniq",
            Self::Install => "install",
            Self::Mkfifo => "mkfifo",
        }
    }
}

/// Render one unprivileged `/bin` behavior check. The result is embedded in a
/// single-quoted `/bin/sh -c` script, so it must contain no single quotes.
fn uutils_behavior_probe(probe: &UutilsProbe) -> String {
    let applet = probe.applet();
    match probe {
        UutilsProbe::Output { args, expected, .. } => format!(
            "if o=$(/bin/{applet} {args} 2>&1); then \
             [ \"$o\" = \"{expected}\" ] || \
             {{ echo \"uutils: /bin/{applet} returned unexpected output: $o\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed: $o\"; u=0; fi; "
        ),
        UutilsProbe::Succeeds(_) => format!(
            "/bin/{applet} || \
             {{ echo \"uutils: /bin/{applet} did not exit zero\"; u=0; }}; "
        ),
        UutilsProbe::Fails(_) => format!(
            "o=$(/bin/{applet} 2>&1); s=$?; \
             if [ \"$s\" != 1 ] || [ -n \"$o\" ]; then \
             echo \"uutils: /bin/{applet} exited $s: $o\"; u=0; fi; "
        ),
        UutilsProbe::Cut => format!(
            "if o=$(/bin/printf \"%s\\n\" left:right | /bin/{applet} -d: -f2 2>&1); then \
             [ \"$o\" = right ] || \
             {{ echo \"uutils: /bin/{applet} returned unexpected output: $o\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed: $o\"; u=0; fi; "
        ),
        UutilsProbe::Tr => format!(
            "if o=$(/bin/printf \"%s\\n\" TD | /bin/{applet} A-Z a-z 2>&1); then \
             [ \"$o\" = td ] || \
             {{ echo \"uutils: /bin/{applet} returned unexpected output: $o\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed: $o\"; u=0; fi; "
        ),
        UutilsProbe::Expr => format!(
            "if o=$(/bin/{applet} abc : \"a.*\" 2>&1); then \
             [ \"$o\" = 3 ] || \
             {{ echo \"uutils: /bin/{applet} returned unexpected output: $o\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed: $o\"; u=0; fi; "
        ),
        UutilsProbe::Printenv => format!(
            "TD_UUTILS_PROBE=td-uutils-v1; export TD_UUTILS_PROBE; \
             if o=$(/bin/{applet} TD_UUTILS_PROBE 2>&1); then \
             [ \"$o\" = td-uutils-v1 ] || \
             {{ echo \"uutils: /bin/{applet} returned unexpected output: $o\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed: $o\"; u=0; fi; "
        ),
        UutilsProbe::Link => format!(
            "if /bin/printf \"%s\\n\" td-uutils-before > /tmp/td-uutils-probe/source; then \
             if /bin/{applet} /tmp/td-uutils-probe/source /tmp/td-uutils-probe/hard; then \
             if [ -h /tmp/td-uutils-probe/hard ]; then \
             echo \"uutils: /bin/{applet} created a symbolic link\"; u=0; \
             elif /bin/printf \"%s\\n\" td-uutils-after > /tmp/td-uutils-probe/source; then \
             if o=$(/bin/cat /tmp/td-uutils-probe/hard 2>&1); then \
             if [ \"$o\" = td-uutils-after ]; then h=1; \
             else echo \"uutils: /bin/{applet} hard-link contents mismatch: $o\"; u=0; fi; \
             else echo \"uutils: /bin/cat could not read hard link: $o\"; u=0; fi; \
             else echo \"uutils: /bin/printf could not rewrite hard-link source\"; u=0; fi; \
             else echo \"uutils: /bin/{applet} failed\"; u=0; fi; \
             else echo \"uutils: /bin/printf could not seed hard-link source\"; u=0; fi; "
        ),
        UutilsProbe::Unlink => format!(
            "if [ \"$h\" = 1 ]; then \
             if /bin/{applet} /tmp/td-uutils-probe/hard; then \
             if [ -e /tmp/td-uutils-probe/hard ] || \
             [ -h /tmp/td-uutils-probe/hard ]; then \
             echo \"uutils: /bin/{applet} left the directory entry present\"; u=0; fi; \
             if o=$(/bin/cat /tmp/td-uutils-probe/source 2>&1); then \
             [ \"$o\" = td-uutils-after ] || \
             {{ echo \"uutils: /bin/{applet} source contents mismatch: $o\"; u=0; }}; \
             else echo \"uutils: /bin/cat could not read source after unlink: $o\"; u=0; fi; \
             else echo \"uutils: /bin/{applet} failed\"; u=0; fi; fi; "
        ),
        UutilsProbe::Tee => format!(
            "if /bin/printf \"%s\\n\" td | /bin/{applet} /tmp/td-uutils-probe/tee > /dev/null && \
             /bin/printf \"%s\\n\" more | /bin/{applet} -a /tmp/td-uutils-probe/tee > /dev/null; then \
             if o=$(/bin/tr -d \"\\n\" < /tmp/td-uutils-probe/tee 2>&1); then \
             [ \"$o\" = tdmore ] || \
             {{ echo \"uutils: /bin/{applet} wrote unexpected contents: $o\"; u=0; }}; \
             else echo \"uutils: /bin/tr could not read the tee output: $o\"; u=0; fi; \
             else echo \"uutils: /bin/{applet} failed\"; u=0; fi; "
        ),
        UutilsProbe::Uniq => format!(
            "if o=$(/bin/printf \"%s\\n\" a a b | /bin/{applet} | /bin/tr -d \"\\n\" 2>&1); then \
             [ \"$o\" = ab ] || \
             {{ echo \"uutils: /bin/{applet} returned unexpected output: $o\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed: $o\"; u=0; fi; "
        ),
        UutilsProbe::Install => format!(
            "if /bin/printf \"%s\\n\" td-install > /tmp/td-uutils-probe/install-src && \
             /bin/{applet} -m 640 /tmp/td-uutils-probe/install-src /tmp/td-uutils-probe/install-dst; then \
             o=$(/bin/cat /tmp/td-uutils-probe/install-dst 2>&1); \
             [ \"$o\" = td-install ] || \
             {{ echo \"uutils: /bin/{applet} installed unexpected contents: $o\"; u=0; }}; \
             m=$(/bin/ls -l /tmp/td-uutils-probe/install-dst | /bin/cut -c1-10); \
             [ \"$m\" = -rw-r----- ] || \
             {{ echo \"uutils: /bin/{applet} -m 640 left mode $m\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed\"; u=0; fi; "
        ),
        UutilsProbe::Mkfifo => format!(
            "if /bin/{applet} -m 600 /tmp/td-uutils-probe/fifo; then \
             [ -p /tmp/td-uutils-probe/fifo ] || \
             {{ echo \"uutils: /bin/{applet} did not make a fifo\"; u=0; }}; \
             m=$(/bin/ls -l /tmp/td-uutils-probe/fifo | /bin/cut -c1-10); \
             [ \"$m\" = prw------- ] || \
             {{ echo \"uutils: /bin/{applet} -m 600 left mode $m\"; u=0; }}; \
             else echo \"uutils: /bin/{applet} failed\"; u=0; fi; "
        ),
    }
}

fn build_passwd(sys: &SystemDef) -> String {
    let mut s = String::new();
    for u in sys.users {
        s.push_str(&format!(
            "{}:{}:{}:{}:{}:{}:{}\n",
            u.name,
            password_field(u),
            u.uid,
            u.gid,
            u.gecos,
            u.home,
            u.shell
        ));
    }
    // An application's account is the workload account ledger's row
    // (td-authd/DESIGN.md, "Workload account ledger"); td-login resolves it
    // from there and refuses a passwd entry that speaks for it.
    s.push_str(&format!(
        "{SSHD_PRIVSEP_USER}:!:{SSHD_PRIVSEP_UID}:{SSHD_PRIVSEP_GID}:td-sshd privilege separation:{SSHD_PRIVSEP_PATH}:/bin/false\n"
    ));
    s
}

fn build_group(sys: &SystemDef) -> String {
    let mut s = String::new();
    // Primary group per user (group name == user name).
    for u in sys.users {
        s.push_str(&format!("{}:x:{}:\n", u.name, u.gid));
    }
    s.push_str(&format!("{SSHD_PRIVSEP_USER}:x:{SSHD_PRIVSEP_GID}:\n"));
    // A `wheel` group (gid 10) whose members are the users that declare it.
    let wheel: Vec<&str> = sys
        .users
        .iter()
        .filter(|u| u.groups.contains(&"wheel"))
        .map(|u| u.name)
        .collect();
    s.push_str(&format!("wheel:x:10:{}\n", wheel.join(",")));
    // Capture files use this members-capable group. No interactive account is
    // enrolled by default; an analysis identity must be granted it explicitly.
    s.push_str(&format!("profiler-read:x:{PROFILER_READ_GID}:\n"));
    s.push_str("tty:x:5:\n");
    // The primary account observes its services, on a desktop as on a
    // server: it is the machine's one administrator, and with no root
    // login their logs are where a failure root saw is told.
    let primary: Vec<&str> = sys
        .users
        .iter()
        .filter(|u| u.uid == UI_UID)
        .map(|u| u.name)
        .collect();
    s.push_str(&format!(
        "{SVC_LOG_GROUP}:x:{SVC_LOG_GID}:{}\n",
        primary.join(",")
    ));
    s
}

fn gets_generic_persistent_home_setup(user: &User) -> bool {
    // Root is handled explicitly; supervised service homes are volatile.
    user.uid != 0 && user.uid != ADMIN_ACCOUNT.uid && !user.service_only
}

/// Root's generated record, which the autotest health leg requires whole.
const ROOT_PASSWD_LINE: &str = "root:!:0:0:root:/root:/bin/sh";

/// td-svc's `SENTINEL_UID`, which the autotest health leg reads back off the
/// process the kernel's `cad_pid` names (td-svc/DESIGN.md §9).
const CAD_SENTINEL_UID: u32 = 65533;

/// How long the autotest health leg gives `td-netd watch` to be running and
/// past its credential change. The two legs of boot are not ordered: `network`
/// and `bootsuccess` both only follow `netup`.
const NETD_CREDENTIAL_WAIT_SECS: u32 = 30;

/// `/proc/PID/status` for a watcher that holds only the two capabilities,
/// in the order the health leg's reader meets the rows.
fn netd_credentials() -> String {
    let (id, kept, none) = (NETD_UID, "0000000000001400", "0000000000000000");
    format!(
        " uid={id},{id},{id},{id} gid={id},{id},{id},{id} groups= \
         inh={none} prm={kept} eff={kept} amb={none}"
    )
}

/// What td-login classifies, and all td keeps for an account: no account has a
/// secret to protect, so there is no `/etc/shadow`. Empty means no password. `!`
/// is an ordinary lock, while the exact td marker is denied by every human path
/// and admitted only by exec-service-as.
fn password_field(u: &User) -> &'static str {
    if u.uid == ADMIN_ACCOUNT.uid {
        "td-admin-key-only"
    } else if u.service_only {
        "!td-service"
    } else if u.passwordless {
        ""
    } else {
        "!"
    }
}

fn build_inittab(sys: &SystemDef) -> String {
    // td-init: `<id>::<action>:<process>`. `id` names the tty init opens for the
    // process; empty id => the system console. This inittab runs on the REAL root AFTER
    // stage-1 `switch_root`ed into it.
    //
    // PID 1 owns the pseudo-filesystem mounts and the desktop KVM permission
    // assignment before respawning td-svc. Service ordering and restart policy live in
    // /etc/td-svc.conf — see build_td_svc_conf for why, and td-svc/DESIGN.md §1 for the
    // three things a signal-free PID 1 cannot express.
    //
    // The mounts stay HERE, not in the table, because td-svc needs them. It reads /proc:
    // its own process group and session come from /proc/self/stat, and every containment
    // query and liveness check is a /proc read. A td-svc started before /proc exists comes
    // up degraded and cannot signal a group at all (it fails closed). /proc itself is
    // already here, carried across by switch_root, which needs it to free the initramfs.
    // sysinit jobs run to completion before any respawn line starts.
    // Mounting over a read-only dir is a VFS overlay, no write to the erofs. It does NOT
    // mount /var, /tmp, or /run: stage-1 already mounted persistent @var and the
    // volatile tmpfs filesystems, and switch_root preserves the mounts.
    //
    // td-svc is a `respawn` job: if the supervisor dies, PID 1 brings it back. That is
    // the whole reason PID 1 keeps reaping — td-svc's children reparent onto PID 1 when
    // it dies, and only wait4(-1) can collect them.
    //
    // There is still no `ctrlaltdel` or `shutdown` line: td-init supervises with NO
    // signals (a blocking wait4 IS its event loop), so both actions are signal contracts
    // it cannot honour. Ctrl-Alt-Del is td-svc's to own precisely because PID 1 cannot.
    // What a press does is the profile's (td-svc/DESIGN.md §9): the desktop's paired
    // compositor reads the chord and opens secure attention, so td-svc ignores it there
    // while that unit runs and reboots in order otherwise; the headless server always
    // reboots in order.
    let kvm = format_args!("::sysinit:/bin/td-seatd assign-kvm {UI_GID}\n");
    format!(
        "::sysinit:/bin/mount -t devtmpfs devtmpfs /dev\n\
         ::sysinit:/bin/mount -t sysfs sysfs /sys\n\
         ::sysinit:/bin/mount -t cgroup2 -o nosuid,nodev,noexec cgroup2 /sys/fs/cgroup\n\
         ::sysinit:/bin/devpts\n\
         {kvm}\
         ::respawn:/bin/td-svc run -f {TD_SVC_CONF}{press}\n",
        kvm = if sys.desktop() { kvm } else { format_args!("") },
        press = ctrl_alt_del_option(sys)
    )
}

/// `td-svc run`'s Ctrl-Alt-Del option for the profile: empty, the reboot, unless the
/// paired compositor owns the console. The desktop's names `wayland`, the unit running
/// that compositor, which a test holds.
fn ctrl_alt_del_option(sys: &SystemDef) -> &'static str {
    match sys.profile {
        Profile::Desktop => " --ctrl-alt-del attention=wayland",
        Profile::Server => "",
    }
}

/// Where the unit table lives. ONE const, and every consumer derives from it: the
/// inittab's `-f`, the `etc_files` entry that generates it, and the shape check that
/// runs `td-svc check` against it. They cannot disagree, which matters because a
/// disagreement is silent and boot-fatal — td-svc given a path that does not exist
/// prints one line and then idles forever with zero units (it has no exit path, so PID
/// 1 never respawns it either), which is a machine with no console, no sshd and no
/// network. The recipe would still generate a perfectly good table at the old path and
/// the shape check would still validate it, both exiting 0.
const TD_SVC_CONF: &str = "/etc/td-svc.conf";

/// A window record of the compositor's layout report up to its app id,
/// as a basic regular expression: every field before the title is one
/// word, since the report replaces whitespace in an app id and a handle
/// never has any, so a match pins the app id to its own field and a
/// title, which keeps its spaces and equals signs, cannot forge one.
const WINDOW_RECORD: &str = "^window id=[^ ]* object=[^ ]* workspace=[^ ]* x=[^ ]* y=[^ ]* \
                             width=[^ ]* height=[^ ]* visible=[^ ]* focused=[^ ]* \
                             fullscreen=[^ ]* floating=[^ ]* parent=[^ ]* app_id=";

/// As `WINDOW_RECORD`, for the one window that is visible and holds the
/// keyboard.
const FOCUSED_WINDOW_RECORD: &str =
    "^window id=[^ ]* object=[^ ]* workspace=[^ ]* x=[^ ]* y=[^ ]* \
                                     width=[^ ]* height=[^ ]* visible=true focused=true \
                                     fullscreen=[^ ]* floating=[^ ]* parent=[^ ]* app_id=";

/// The app id td-setup's window sets (td-setup/src/window.rs).
const SETUP_APP_ID: &str = "td-setup";

/// td-authd's setup intake on a live boot (td-authd/src/disk_install.rs).
const SETUP_INTAKE_SOCKET: &str = "/run/td-authd/1000/setup";

/// Where a live boot's initramfs moves the install medium (td-install/MEDIA.md
/// "Live boot"). It exists on a live boot alone, so the stock session's
/// windows and their evidence name it in `unless-exists=`: a live session
/// opens the wizard and nothing else.
const LIVE_MEDIUM: &str = "/run/td-media";
/// Present on every boot whose Flathub applications start only when asked
/// (applications/updates.md#flathub-applications): the deployment init creates it unless the line
/// carries the autotest token, and on every live boot. The terminal,
/// applications and oracles' first fetches name it in `unless-exists=`, so
/// an ordinary boot opens no windows and downloads nothing. An automated
/// non-live boot retains the terminal and application readiness evidence.
const APPLICATIONS_ON_DEMAND: &str = "/run/td-applications-on-demand";
/// Where td-app finds a feed the kernel command line named
/// (applications/updates.md#flathub-applications): td-net reads it, root-owned,
/// when no VM bridge gave one.
const BOOT_FEED: &str = td_engine::flathub_app::BOOT_FEED;
/// td-setup's smallest supported page (td-setup/src/lib.rs).
const SETUP_MIN_WIDTH: u16 = 752;
const SETUP_MIN_HEIGHT: u16 = 480;

/// The td-term terminfo entry as the image stages it: the one store file
/// td-jail admits at a fixed mode, `0444`, which the staging copy loses and
/// the mode-fixing step restores; the root-tree check reads it back.
const TERMINFO_ENTRY: &str = "{root}/real-root{in:td-term-terminfo}/share/terminfo/t/td-term";

pub(super) const ROOTCHECK_ETC_NAME: &str = "rootcheck";

/// `TD_SVC_CONF` as `etc_files` names it: relative to /etc, since that is the directory
/// it writes into. Derived rather than repeated — see TD_SVC_CONF for what a divergence
/// costs. `the_unit_table_path_has_exactly_one_source_of_truth` pins the relationship.
fn td_svc_conf_etc_name() -> &'static str {
    match TD_SVC_CONF.strip_prefix("/etc/") {
        Some(name) => name,
        // Unreachable while TD_SVC_CONF is under /etc; the test above reds if it moves,
        // rather than this silently generating a file the inittab does not name.
        None => TD_SVC_CONF,
    }
}

fn td_portal_settings_etc_name() -> &'static str {
    match TD_PORTAL_SETTINGS_PATH.strip_prefix("/etc/") {
        Some(name) => name,
        None => TD_PORTAL_SETTINGS_PATH,
    }
}

/// Every unit `/etc/td-svc.conf` must resolve into a start order.
///
/// The shape check greps `td-svc check`'s printed plan for each. `check` already reds
/// on a table it cannot parse, but a unit SILENTLY dropped from the plan — skipped for
/// an unsatisfiable dependency — is a clean exit with a shorter list, and that is the
/// regression this catches: the boot comes up missing a service and says nothing.
const TD_SVC_UNITS: &[&str] = &[
    "hostname",
    "zram",
    "td-firstboot",
    "time",
    "oom-watch",
    "volumes",
    "media",
    "sandbox-default",
    "workspace-intake",
    "sandbox-evidence",
    "agent-workspace-evidence",
    "release-source",
    "rootcheck",
    "profiler",
    "profiler-evidence",
    "seat",
    "seat-watch",
    "vm-power",
    "vm-guest",
    "audio",
    "netup",
    "network",
    "busd",
    "fetchd",
    "egressd",
    "mail-fetch",
    "news-fetch",
    "web-fetch",
    "fetch-evidence",
    "portal-files",
    "firefox-handoff",
    "portal",
    "portal-evidence",
    "wayland",
    "seat-access-evidence",
    "terminal",
    "media-watch",
    "applications-workspace",
    "mail",
    "mail-evidence",
    "news",
    "news-evidence",
    "web",
    "web-evidence",
    "web-link-evidence",
    "pdf",
    "pdf-evidence",
    "pdf-open-evidence",
    "shell-workspace",
    "placement-evidence",
    "dmabuf-evidence",
    "setup",
    "setup-evidence",
    "firefox-tls-setup",
    "firefox-tls-origin",
    "firefox-autotest",
    "firefox",
    "firefox-fetch",
    "software-evidence",
    "grant-request",
    "grant-evidence",
    "firefox-evidence",
    "terminal-authority-evidence",
    "firefox-input",
    "firefox-soak",
    "bootsuccess",
    "bootfail",
    "td-admin",
    "sshd",
    "greeter",
];

/// The server's `TD_SVC_UNITS`: every unit `build_server_td_svc_conf` declares.
const SERVER_TD_SVC_UNITS: &[&str] = &[
    "server-setup",
    "metadata",
    "hostname",
    "td-firstboot",
    "rootcheck",
    "profiler",
    "profiler-evidence",
    "netup",
    "network",
    "cloud-metadata",
    "bootsuccess",
    "healthwatch",
    "td-admin",
    "sshd",
];

fn td_svc_units(sys: &SystemDef) -> &'static [&'static str] {
    match sys.profile {
        Profile::Desktop => TD_SVC_UNITS,
        Profile::Server => SERVER_TD_SVC_UNITS,
    }
}

/// Each generated oneshot's `timeout=`.
///
/// td-svc defaults one when a table omits it — a oneshot that hangs never settles, and
/// everything ordered after it waits forever — but that default is sized for a small
/// job and these are not. So each is explicit, and each is a BACKSTOP against a hang,
/// not a service-level objective: the values sit far above what the job can actually
/// take. Under the old inittab these jobs had no bound at all, and one that hung
/// wedged the boot with no console and no sshd, so a finite bound is strictly better —
/// a oneshot that times out is marked failed, and since `after=` is ordering, every
/// dependent still runs.
mod svc_timeouts {
    /// Validate or durably initialize the saved name, set it and read it back.
    pub const HOSTNAME: u32 = 30;
    /// A scan of the block devices, one read-only seed mount, two reads of
    /// at most 64 KiB and two small synced writes.
    pub const METADATA: u32 = 60;
    /// One 150-second deadline over every request to a link-local
    /// service, and on Azure at least 60 more for the ready report, then
    /// two small synced writes.
    pub const CLOUD_METADATA: u32 = 300;
    /// Mints the per-machine identity: ed25519 keygen, writes to /var, then sync.
    pub const FIRSTBOOT: u32 = 300;
    /// Dozens of greps over /proc/mounts, two `exec-primary` runs, and write probes.
    pub const ROOTCHECK: u32 = 120;
    /// Validates and assigns the display card and framebuffer plus the
    /// built-in evdev nodes.
    pub const SEAT: u32 = 30;
    /// `td-netd up` is DHCP with bounded retries. Under the nettest token it also
    /// resolves and reaches the upstream, then each of Git's two requests has its
    /// helper's 30-second resolve and 60-second connect bounds plus the explicit
    /// 10-second low-speed bound, on its response head and again on its body, then
    /// td-curl's 60-second download. Keep the service above twice that reviewed
    /// 306-second worst case. A server keeping above the limit is not bounded here.
    pub const NETUP: u32 = 700;
    /// Brings up loopback and mints one P-256 test authority and server
    /// identity in the slow VM; ECDSA keys take milliseconds, the rest is
    /// headroom.
    pub const FIREFOX_TLS_SETUP: u32 = 120;
    /// One bounded sleep, then one cgroup read through td-jail's probe.
    pub const APPLICATION_EVIDENCE: u32 = 60;
    /// One control-channel request: a line in, and a line or a short report out.
    pub const APPLICATION_PLACE: u32 = 30;
    /// web-link-evidence's bounded attempts: td-open's, each within its own
    /// 30-second deadline and a second apart, then the layout's and the
    /// portal log's, a second apart (pinned beside the unit's test).
    pub const WEB_LINK_EVIDENCE: u32 = 240;
    /// pdf-open-evidence's bounded reads, a second apart: the card's, the
    /// window's and the portal log's, with td-open answered between
    /// (pinned beside the unit's test).
    pub const PDF_OPEN_EVIDENCE: u32 = 200;
    /// dmabuf-evidence: td-dmabuf-probe's steps, each bounded by the probe
    /// at ten seconds or less, the longest the three fence expiries of
    /// about 3 seconds each and the three 1-second copy bounds, with
    /// headroom for a slow guest.
    pub const DMABUF_EVIDENCE: u32 = 240;
    /// td-software's install of an installed Firefox, through the control
    /// socket and root: a check against the host's feed that finds all three
    /// refs where they are, polled a second at a time.
    pub const SOFTWARE_EVIDENCE: u32 = 120;
    /// A directory made as the human, then grant-request's bounded
    /// attempts at its grant through the control socket and root's
    /// writer, and one listing.
    pub const GRANT_REQUEST: u32 = 60;
    /// Two reads, a revoke through the control socket and a listing.
    pub const GRANT_EVIDENCE: u32 = 30;
    /// td-sandbox's `init-default`: its bounded wait for root's workspace
    /// intake; the import of old profiles, on the first boot after
    /// sandbox accounts, each a status read, an allocation (30 seconds) and
    /// grants (3 seconds each), which a run cut short by this bound
    /// completes on the next boot; then the default sandbox's creation,
    /// which reads its state and allocates through `allocate-workload`
    /// (30 seconds), and one grant (3 seconds).
    pub const SANDBOX_DEFAULT: u32 = 120;
    /// sandbox-evidence: a delete, a create, three grant-table changes,
    /// four runs, a refused create, an adoption and a final delete through
    /// root's intake. Each delete clears the name's rows through root's
    /// writer and prepares and empties the account; the create allocates.
    /// Each account preparation and allocation is bounded at 30 seconds,
    /// each grant-table change at 3; each run starts a jail and a command.
    pub const SANDBOX_EVIDENCE: u32 = 480;
    /// An oracle's first fetch of an application or runtime from the host's
    /// feed: about a gigabyte over QEMU's user network, materialized and
    /// validated in the VM.
    pub const APPLICATION_FETCH: u32 = 900;
    /// The script's own retry loop is clamped to BOOT_SUCCESS_RETRY_MAX_SECS iterations,
    /// but each runs a large probe farm (nine `exec-primary` blocks) and can run three
    /// transactional `td-boot update` passes plus a `rollback`, so an iteration is worth
    /// seconds on a slow disk, not one. The idle tick is cheap by construction: it finds
    /// no candidate and stops.
    ///
    /// Exactly ONE copies an image, and that is the first install. The REINSTALL the
    /// rollback pass restores with copies nothing: the deployment is already published,
    /// so `publish_bundle` finds the destination and takes its existing-bundle path. An
    /// earlier version of this comment said two copies, which is wrong in a direction
    /// that matters — `create_persistent_volume_layout` sizes the fixture for exactly
    /// three deployment-sized copies, so a reader who believed it would conclude the
    /// volume is a whole deployment short and go and "fix" a budget that is correct.
    /// What the rollback and the reinstall really add is deployment-sized READS: the
    /// candidate hashed again to verify it, the published copy hashed to confirm it is
    /// the same bytes, and the FALLBACK's payload digests verified by `verify_slot` —
    /// the fallback being the deployment that is running, since this fixture has two
    /// deployments and not three.
    ///
    /// Raised again for the ninth, Git-heavy probe block, and by the rule rather than
    /// by a measurement: this backstop must clear
    /// the guest loop's own worst case TWICE. What the number bounds is a HANG — the
    /// loop exits as soon as it is healthy — so the cost of the increase is only how
    /// long a wedged health target takes to be called one.
    ///
    /// This is independent of the host oracle's derived deadline: the oracle is not
    /// the only thing that boots this image, and on real hardware there is no host to
    /// give up first.
    pub const BOOTSUCCESS: u32 = 1600;
    /// The park handshake: a grep and a 1s sleep, clamped to BOOT_FAIL_PARK_WAIT_SECS.
    pub const BOOTFAIL: u32 = 300;
    /// One record read, then the reboot request, as bootfail's ends.
    pub const HEALTHWATCH: u32 = 300;
}

/// What the firefox-input unit runs when a stage gives up: a marker the host
/// fails the boot on at once, then the unit's failure.
fn firefox_input_give_up() -> String {
    format!("{{ /bin/td-util printf \"%s\\n\" {TD_FIREFOX_INPUT_FAILED_MARKER}; exit 1; }}")
}

/// `/etc/td-svc.conf` — the boot's ordering contract, as a graph rather than as line
/// order in the inittab.
///
/// This is the cutover's substance. The same jobs run in the same order for the same
/// reasons; what changes is that the reasons are now DECLARED and machine-checkable.
/// `td-svc check` runs over this table at image-build time (see shape_check), so an
/// ordering regression reds the build instead of the boot — which the inittab could
/// never do, because "sysinit runs in table order" makes every line's position
/// load-bearing and nothing can tell a deliberate order from an accidental one.
///
/// Ordering, and why each edge exists:
///   hostname precedes td-firstboot to keep the sysinit chain SERIAL. Both
///     provisioners create and sync /var/lib/td; the ordering prevents concurrent
///     initialization of their shared state directory.
///   td-firstboot mints the per-machine identity, so it precedes everything that reads
///     or checks it — rootcheck (asserts it is READABLE through the MUTABLE_ETC
///     symlinks on a still-read-only /etc), and td-sshd (whose generated config
///     names those mutable paths). It also provisions the applications'
///     first configuration into the login user's home, which stage-1 init created
///     and handed to that user before sysinit began.
///   rootcheck precedes netup: the read-only-root self-check before networking.
///   netup brings the link up — loopback 127.0.0.1/8, so sshd's own loopback bind and
///     the boot self-test route work, plus any NIC.
///
/// Everything that was `::once:` or `::respawn:` names the WHOLE sysinit set, because
/// that is exactly what init gave it: those jobs started only once every sysinit job
/// had run to completion. Naming the set rather than just its last member keeps that
/// true if the chain is ever reordered.
///
/// Existing boot jobs keep their ordering-only `after=` edges. The graphical daemon
/// additionally requires the seat assignment: starting an unprivileged compositor
/// without its device capability can only crash-loop. Deployment success strictly
/// requires graphical readiness and hostname activation, so either failure
/// prevents an update from being marked healthy. The
/// serial console has no such dependency and remains available when graphics fail.
fn build_td_svc_conf(sys: &SystemDef) -> String {
    match sys.profile {
        Profile::Desktop => build_desktop_td_svc_conf(),
        Profile::Server => build_server_td_svc_conf(),
    }
}

/// The server's table: the desktop's boot-glue, profiler, network and td-sshd
/// units, stanza for stanza (`server_units_are_the_desktops_stanzas` holds
/// that), and a health target that requires what a server is for.
///
/// Left out, and why:
///   every graphical, bus, portal, fetch and application unit, with their
///     evidence units: nothing that serves them is packed;
///   release-source and vm-guest/vm-power: in-guest self-update and the
///     development VM bridge; remote server updates use td-admin;
///   greeter: no console logs anyone in on a server, so ttyS0 carries boot
///     output, with local console input only for live server setup;
///   bootfail: it parks a failed candidate through the greeter's handshake.
///     healthwatch takes its place: it reboots a boot whose health did not
///     record success, and that reboot moves a candidate to its next attempt.
///
/// td-firstboot provisions the identity only: there is no application home
/// to seed and no session principal to enroll.
///
/// bootsuccess requires sshd's readiness (its loopback bind) and the
/// hostname, so a candidate whose only way in does not listen is not marked
/// healthy.
fn build_server_td_svc_conf() -> String {
    let sysinit = "hostname,td-firstboot,rootcheck,netup";
    format!(
        "# Generated by the server-x86-64 recipe. Edit build_server_td_svc_conf, not this file.\n\
         #\n\
         # PID 1 (/etc/inittab) mounts /dev, /proc and /sys, then respawns td-svc with\n\
         # this table. Ordering lives here as a graph; `td-svc check` validates it at\n\
         # image-build time.\n\
         \n\
         [server-setup]\n\
         type=daemon\n\
         exec=/bin/td-authd server-setup\n\
         requires=rootcheck\n\
         after=rootcheck\n\
         restart=never\n\
         \n\
         [metadata]\n\
         type=oneshot\n\
         exec=/bin/td-firstboot metadata\n\
         timeout={metadata}\n\
         \n\
         [hostname]\n\
         type=oneshot\n\
         exec=/bin/td-firstboot hostname\n\
         after=metadata\n\
         timeout={hostname}\n\
         \n\
         [td-firstboot]\n\
         type=oneshot\n\
         exec=/bin/td-firstboot provision\n\
         after=hostname\n\
         timeout={firstboot}\n\
         \n\
         [rootcheck]\n\
         type=oneshot\n\
         exec=/etc/rootcheck\n\
         after=td-firstboot\n\
         timeout={rootcheck}\n\
         \n\
         [profiler]\n\
         type=daemon\n\
         exec=/bin/td-profiler collect --uid {profiler_uid} --gid {profiler_read_gid} --duration-secs {profiler_capture_secs} --deployment {{out}} --profiler-build {{in:td-profiler}}\n\
         after=rootcheck\n\
         requires=rootcheck\n\
         restart=on-failure\n\
         log=/var/log/svc/td-profiler.log\n\
         console=yes\n\
         \n\
         [profiler-evidence]\n\
         type=oneshot\n\
         exec=/bin/td-profiler evidence {profiler_capture_root} --timeout-secs {profiler_evidence_timeout_secs} --attribution-timeout-secs {profiler_attribution_evidence_timeout_secs} --uid {profiler_uid} --gid {profiler_read_gid} --attribution-cmdline-token {profiler_attribution_cmdline_token}\n\
         after=profiler\n\
         requires=profiler\n\
         timeout={profiler_evidence_service_timeout_secs}\n\
         log=/var/log/svc/td-profiler-evidence.log\n\
         console=yes\n\
         \n\
         [netup]\n\
         type=oneshot\n\
         exec=/etc/netup\n\
         after=rootcheck\n\
         timeout={netup}\n\
         \n\
         [network]\n\
         type=daemon\n\
         exec=/bin/td-netd watch --wifi-owner {ui_uid}\n\
         after=netup\n\
         restart=always\n\
         log=/var/log/svc/network.log\n\
         console=yes\n\
         \n\
         # Before bootsuccess, whose hostname check it may change.\n\
         [cloud-metadata]\n\
         type=oneshot\n\
         exec=/bin/td-firstboot cloud-metadata\n\
         after=netup\n\
         timeout={cloud_metadata}\n\
         \n\
         [bootsuccess]\n\
         type=oneshot\n\
         exec=/etc/bootsuccess\n\
         after={sysinit},profiler-evidence,sshd,cloud-metadata\n\
         requires=sshd,hostname\n\
         timeout={bootsuccess}\n\
         \n\
         # Ordering, not a strict edge: bootsuccess failing, timing out or\n\
         # being skipped over an unmet requirement is a decision too, and\n\
         # each one ends in a reboot that spends the candidate's attempt.\n\
         [healthwatch]\n\
         type=oneshot\n\
         exec=/etc/{HEALTHWATCH_ETC_NAME}\n\
         after=bootsuccess\n\
         timeout={healthwatch}\n\
         \n\
         [td-admin]\n\
         type=daemon\n\
         exec=/bin/td-admin serve\n\
         after={sysinit}\n\
         restart=always\n\
         stop=leaf\n\
         log=/var/log/svc/td-admin.log\n\
         \n\
         [sshd]\n\
         type=daemon\n\
         exec=/bin/td-sshd -f {SSHD_CONFIG}\n\
         after={sysinit}\n\
         ready=/bin/td-netd reach 127.0.0.1 22\n\
         restart=always\n\
         log=/var/log/svc/sshd.log\n\
         console=yes\n\
         stop=leaf\n",
        metadata = svc_timeouts::METADATA,
        hostname = svc_timeouts::HOSTNAME,
        firstboot = svc_timeouts::FIRSTBOOT,
        rootcheck = svc_timeouts::ROOTCHECK,
        netup = svc_timeouts::NETUP,
        cloud_metadata = svc_timeouts::CLOUD_METADATA,
        bootsuccess = svc_timeouts::BOOTSUCCESS,
        healthwatch = svc_timeouts::HEALTHWATCH,
        profiler_uid = PROFILER_UID,
        profiler_read_gid = PROFILER_READ_GID,
        profiler_capture_secs = PROFILER_CAPTURE_SECS,
        profiler_capture_root = PROFILER_CAPTURE_ROOT,
        profiler_evidence_timeout_secs = PROFILER_EVIDENCE_TIMEOUT_SECS,
        profiler_attribution_evidence_timeout_secs = PROFILER_ATTRIBUTION_EVIDENCE_TIMEOUT_SECS,
        profiler_evidence_service_timeout_secs = PROFILER_EVIDENCE_SERVICE_TIMEOUT_SECS,
        profiler_attribution_cmdline_token = AUTOTEST_CMDLINE_TOKEN,
        ui_uid = UI_UID,
    )
}

fn build_desktop_td_svc_conf() -> String {
    // The sysinit set, in one place: every post-sysinit unit names all of it.
    let sysinit = "hostname,td-firstboot,rootcheck,netup";
    format!(
        "# Generated by the system-x86-64 recipe. Edit build_td_svc_conf, not this file.\n\
         #\n\
         # PID 1 (/etc/inittab) mounts /dev, /proc and /sys, then respawns td-svc with\n\
         # this table. Ordering lives here as a graph; `td-svc check` validates it at\n\
         # image-build time.\n\
         \n\
         [hostname]\n\
         type=oneshot\n\
         exec=/bin/td-firstboot hostname\n\
         timeout={hostname}\n\
         \n\
         # Compressed swap in RAM (/bin/zram-swap): half of memory, zstd,\n\
         # priority 100, no writeback device, so td-secret's memory rule admits\n\
         # it beside a process holding a key. bootsuccess waits for and\n\
         # requires it: a desktop without its swap is not acknowledged.\n\
         [zram]\n\
         type=oneshot\n\
         exec=/bin/zram-swap\n\
         timeout=30\n\
         \n\
         # Mints the per-machine identity everything below reads or checks.\n\
         # after=hostname serializes both provisioners' initialization of\n\
         # their shared /var/lib/td directory.\n\
         # The primary selector adds a first configuration for mail and news\n\
         # under the human's state, and prepares each service-account\n\
         # application's private home and runtime directory (web's among them):\n\
         # created once, owned by its UID, never rewritten after provisioning.\n\
         [td-firstboot]\n\
         type=oneshot\n\
         exec=/bin/td-firstboot provision --application-primary --enroll-principals\n\
         after=hostname\n\
         timeout={firstboot}\n\
         \n\
         [time]\n\
         type=daemon\n\
         exec=/bin/td-time serve\n\
         after=td-firstboot\n\
         requires=td-firstboot\n\
         restart=on-failure\n\
         log=/var/log/svc/time.log\n\
         \n\
         # The early OOM killer (td-svc/DESIGN.md, \"Early OOM\"): kills the\n\
         # largest workload when memory pressure lasts while memory is scarce,\n\
         # or memory and swap run out. It never scans /system or the root.\n\
         [oom-watch]\n\
         type=daemon\n\
         exec=/bin/td-svc oom-watch\n\
         after=td-firstboot\n\
         restart=always\n\
         log=/var/log/svc/oom-watch.log\n\
         console=yes\n\
         \n\
         # Extra volumes (td-disks/DESIGN.md): never waits for a disk, and\n\
         # nothing requires it, so an absent volume costs the boot nothing.\n\
         [volumes]\n\
         type=oneshot\n\
         exec=/bin/td-disks mount-all\n\
         after=td-firstboot\n\
         timeout=120\n\
         log=/var/log/svc/volumes.log\n\
         \n\
         # Removable media (td-disks/DESIGN.md): root owns every mount and\n\
         # answers only the owner's socket; media-watch below decides when.\n\
         [media]\n\
         type=daemon\n\
         unless-exists={live_medium}\n\
         exec=/bin/td-disks media-serve {ui_uid}\n\
         after=td-firstboot\n\
         requires=td-firstboot\n\
         restart=on-failure\n\
         log=/var/log/svc/media.log\n\
         \n\
         # The default sandbox, created through root's workspace intake\n\
         # (td-sandbox/DESIGN.md, \"Image default profile\"): the human's\n\
         # td-sandbox asks it to allocate the account and grant ~/sandbox, so\n\
         # it runs once the intake is up; its own connect waits a bounded\n\
         # while for the socket. An allocation and a grant through root's\n\
         # bounded children fit its bound.\n\
         [sandbox-default]\n\
         type=oneshot\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-sandbox init-default\n\
         after=td-firstboot,workspace-intake\n\
         requires=td-firstboot\n\
         timeout={sandbox_default}\n\
         log=/var/log/svc/sandbox-default.log\n\
         console=yes\n\
         \n\
         # Root's workspace launch intake (td-authd/DESIGN.md, \"Workspace\n\
         # launch intake\"): the primary human's programs ask it for a\n\
         # sandbox's shell, which it runs as the sandbox's ledger account.\n\
         # Its leader stays in its leaf while each launch's td-login moves\n\
         # into the account's delegation, so it declares no limits.\n\
         [workspace-intake]\n\
         type=daemon\n\
         exec=/bin/td-authd workspace-serve\n\
         after=td-firstboot\n\
         requires=td-firstboot\n\
         restart=on-failure\n\
         log=/var/log/svc/workspace-intake.log\n\
         \n\
         # The sandbox account oracle (td-sandbox/DESIGN.md; td-authd/DESIGN.md,\n\
         # \"Workspace launch intake\"), on an oracle's boot only: as the\n\
         # human, td-sandbox creates the sandbox `oracle` through root's\n\
         # intake, grants it a private directory of the home writable and\n\
         # its network off, and runs a command in it, which proves its uid\n\
         # is a sandbox account's, writes and runs a script in the granted\n\
         # directory, lists the human's home (0700, so only the jail's\n\
         # view of it can be listed) as the grant alone, cannot read a\n\
         # world-readable ungranted file of it, sees no interface but lo\n\
         # and fills its own home, a directory of it mode 000. Root finds\n\
         # the script the human's on\n\
         # disk through the idmapped view. With the record lost, a create\n\
         # over the held sandbox is refused, its home kept, and adopt\n\
         # records it; with network host a run sees an interface beyond lo,\n\
         # and the grant table holds both rows. After the delete no row of\n\
         # it remains, the ledger keeps its account and its home holds only\n\
         # root's mark; then the seeded default writes and runs in\n\
         # ~/sandbox. A pty session is not driven: no tool in /bin opens\n\
         # one. A run the intake refused after its answer is in\n\
         # /var/log/svc/workspace-intake.log.\n\
         [sandbox-evidence]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; home=$(/bin/td-login exec-primary -- /bin/printenv HOME) || exit 1; old=$(/bin/td-login exec-primary -- /bin/td-sandbox delete oracle 2>&1); /bin/td-login exec-primary -- /bin/mkdir -p -m 0700 \"$home/sandbox-oracle\" || exit 1; /bin/td-login exec-primary -- /bin/touch \"$home/sandbox-oracle-public\" || exit 1; /bin/td-login exec-primary -- /bin/chmod 0644 \"$home/sandbox-oracle-public\" || exit 1; real=$(/bin/td-login exec-primary -- /bin/readlink -f \"$home/sandbox-oracle\") || exit 1; public=$(/bin/td-login exec-primary -- /bin/readlink -f \"$home/sandbox-oracle-public\") || exit 1; canon=$(/bin/td-login exec-primary -- /bin/readlink -f \"$home\") || exit 1; seeded=$(/bin/td-login exec-primary -- /bin/readlink -f \"$home/sandbox\") || exit 1; /bin/td-login exec-primary -- /bin/rm -f \"$real/probe\" \"$seeded/sandbox-oracle-probe\" || exit 1; said=$(/bin/td-login exec-primary -- /bin/td-sandbox create oracle 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the create failed: %s\\n\" \"$said\"; exit 1; }}; said=$(/bin/td-login exec-primary -- /bin/td-sandbox share oracle \"$real\" --write 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the share failed: %s\\n\" \"$said\"; exit 1; }}; said=$(/bin/td-login exec-primary -- /bin/td-sandbox network oracle off 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the network off failed: %s\\n\" \"$said\"; exit 1; }}; ran=$(/bin/td-login exec-primary -- /bin/td-sandbox run oracle -- /bin/sh -c \"u=; while read -r k a b; do case \\\"\\$k\\\" in Uid:) u=\\$a;; esac; done </proc/self/status; [ \\\"\\$u\\\" -ge 98304 ] && [ \\\"\\$u\\\" -le 131071 ] || {{ echo \\\"the run is no sandbox account: uid \\$u\\\"; exit 1; }}; /bin/td-util printf \\\"#!/bin/sh\\\\necho sandbox-ran\\\\n\\\" > \\\"$real/probe\\\" && /bin/chmod 0755 \\\"$real/probe\\\" && r=\\$(\\\"$real/probe\\\") && [ \\\"\\$r\\\" = sandbox-ran ] || {{ echo \\\"the granted directory is not writable and executable\\\"; exit 1; }}; if /bin/cat \\\"$public\\\"; then echo \\\"the run read a world-readable file of the home it was not granted\\\"; exit 1; fi; l=\\$(/bin/ls -A \\\"$canon\\\") && [ \\\"\\$l\\\" = sandbox-oracle ] || {{ echo \\\"the home lists more than the grant, or nothing: \\$l\\\"; exit 1; }}; [ -x \\\"\\$HOME/sandbox-oracle/probe\\\" ] || exit 1; [ \\\"\\$TMPDIR\\\" = /tmp ] && /bin/td-util printf first > /tmp/td-scratch-probe && /bin/td-util printf second > /var/tmp/td-scratch-probe || exit 1; /bin/td-agent workspace-probe offline-network || exit 1; /bin/mkdir -p \\\"\\$HOME/a/b\\\" && /bin/td-util printf x > \\\"\\$HOME/a/b/f\\\" && /bin/chmod 000 \\\"\\$HOME/a\\\" || {{ echo \\\"the run cannot fill its own home\\\"; exit 1; }}; echo sandbox-inside-ok\" 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the run failed: %s\\n\" \"$ran\"; exit 1; }}; case \"$ran\" in *sandbox-inside-ok*) :;; *) {{ /bin/td-util printf \"sandbox-evidence: the run proved nothing: %s\\n\" \"$ran\"; exit 1; }};; esac; owner=$(/bin/ls -ln \"$real/probe\" 2>&1); case \"$owner\" in *\" 1000 1000 \"*) :;; *) {{ /bin/td-util printf \"sandbox-evidence: the probe the sandbox wrote is not owned by the human on disk: %s\\n\" \"$owner\"; exit 1; }};; esac; uid=$(/bin/rg -o -r \"\\$1\" \"^sandbox\\toracle\\t([0-9]+)$\" /var/lib/td/accounts.tsv) || {{ /bin/td-util printf \"sandbox-evidence: %s\\n\" \"the ledger holds no row of the oracle\"; exit 1; }}; /bin/td-login exec-primary -- /bin/rm -rf \"$home/.local/share/td-sandbox/.profiles/oracle\" || exit 1; if said=$(/bin/td-login exec-primary -- /bin/td-sandbox create oracle 2>&1); then {{ /bin/td-util printf \"sandbox-evidence: a create went over the held sandbox: %s\\n\" \"$said\"; exit 1; }}; fi; case \"$said\" in *\"td-sandbox adopt oracle\"*) :;; *) {{ /bin/td-util printf \"sandbox-evidence: the create over the held sandbox said: %s\\n\" \"$said\"; exit 1; }};; esac; [ -e \"/var/lib/td/workloads/$uid/a\" ] || {{ /bin/td-util printf \"sandbox-evidence: the refused create lost the home: %s\\n\" \"$uid\"; exit 1; }}; said=$(/bin/td-login exec-primary -- /bin/td-sandbox adopt oracle 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the adopt failed: %s\\n\" \"$said\"; exit 1; }}; said=$(/bin/td-login exec-primary -- /bin/td-sandbox network oracle host 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the network host failed: %s\\n\" \"$said\"; exit 1; }}; /bin/td-login exec-primary -- /bin/td-sandbox share oracle \"$real\" --write --at /work/td || exit 1; /bin/td-login exec-primary -- /bin/td-sandbox home oracle \"$canon\" || exit 1; \
         ran=$(/bin/td-login exec-primary -- /bin/td-sandbox run oracle -- /bin/sh -c \"[ \\\"\\$HOME\\\" = \\\"$canon\\\" ] && [ \\\"\\$(pwd)\\\" = \\\"\\$HOME\\\" ] && /bin/rg -Fxq \\\"td:x:$uid:$uid:td:\\$HOME:/bin/sh\\\" /etc/passwd && [ -d \\\"\\$HOME/a\\\" ] && [ ! -e \\\"\\$HOME/sandbox-oracle-public\\\" ] && [ ! -e \\\"\\$HOME/sandbox-oracle/probe\\\" ] && [ \\\"\\$(/work/td/probe)\\\" = sandbox-ran ] && /bin/td-util printf private > \\\"\\$HOME/.td-sandbox-oracle-private\\\" || {{ echo \\\"sandbox home or grant verification failed\\\"; exit 1; }}; \
         [ \\\"\\$(/bin/cat /tmp/td-scratch-probe)\\\" = first ] && [ \\\"\\$(/bin/cat /var/tmp/td-scratch-probe)\\\" = second ] || exit 1; /bin/td-agent workspace-probe host-network || exit 1; echo sandbox-host-ok\" 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the host run failed: %s\\n\" \"$ran\"; exit 1; }}; case \"$ran\" in *sandbox-host-ok*) :;; *) {{ /bin/td-util printf \"sandbox-evidence: the host run proved nothing: %s\\n\" \"$ran\"; exit 1; }};; esac; [ ! -e \"$canon/.td-sandbox-oracle-private\" ] && /bin/td-login exec-primary -- /bin/td-sandbox home oracle private || exit 1; kept=$(/bin/td-login exec-primary -- /bin/td-sandbox run oracle -- /bin/cat \"/var/lib/td/workloads/$uid/.td-sandbox-oracle-private\") && [ \"$kept\" = private ] || {{ echo \"private home contents did not persist\"; exit 1; }}; \
         /bin/rg -q \"^sandbox\\toracle\\tdirectory\\trw\\tsandbox-oracle$\" /var/lib/td/grants.tsv && /bin/rg -q \"^sandbox\\toracle\\tnetwork\\thost$\" /var/lib/td/grants.tsv || {{ /bin/td-util printf \"sandbox-evidence: the grant table lacks the rows of the oracle: %s\\n\" \"$(/bin/rg \"^sandbox\\toracle\\t\" /var/lib/td/grants.tsv 2>&1)\"; exit 1; }}; said=$(/bin/td-login exec-primary -- /bin/td-sandbox delete oracle 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the delete failed: %s\\n\" \"$said\"; exit 1; }}; /bin/rg -q \"^td-grants-v1$\" /var/lib/td/grants.tsv || {{ /bin/td-util printf \"sandbox-evidence: %s\\n\" \"the grant table is unreadable\"; exit 1; }}; if left=$(/bin/rg \"^sandbox\\toracle\\t\" /var/lib/td/grants.tsv 2>&1); then {{ /bin/td-util printf \"sandbox-evidence: rows remain after the delete: %s\\n\" \"$left\"; exit 1; }}; fi; /bin/rg -q \"^sandbox\\toracle\\t$uid$\" /var/lib/td/accounts.tsv || {{ /bin/td-util printf \"sandbox-evidence: %s\\n\" \"the ledger lost the row of the oracle\"; exit 1; }}; left=$(/bin/ls -A \"/var/lib/td/workloads/$uid\" 2>&1); [ \"$left\" = .td-deleted ] || {{ /bin/td-util printf \"sandbox-evidence: the deleted home holds more than the deletion mark: %s\\n\" \"$left\"; exit 1; }}; ran=$(/bin/td-login exec-primary -- /bin/td-sandbox run default -- /bin/sh -c \"/bin/td-util printf \\\"#!/bin/sh\\\\necho default-ran\\\\n\\\" > \\\"$seeded/sandbox-oracle-probe\\\" && /bin/chmod 0755 \\\"$seeded/sandbox-oracle-probe\\\" && r=\\$(\\\"$seeded/sandbox-oracle-probe\\\") && [ \\\"\\$r\\\" = default-ran ] || {{ echo \\\"the default sandbox cannot write and run in ~/sandbox\\\"; exit 1; }}; echo sandbox-default-ok\" 2>&1) || {{ /bin/td-util printf \"sandbox-evidence: the default run failed: %s\\n\" \"$ran\"; exit 1; }}; case \"$ran\" in *sandbox-default-ok*) :;; *) {{ /bin/td-util printf \"sandbox-evidence: the default run proved nothing: %s\\n\" \"$ran\"; exit 1; }};; esac; /bin/td-login exec-primary -- /bin/rm -f \"$seeded/sandbox-oracle-probe\" || exit 1; /bin/echo {sandbox_marker} && /bin/touch {SANDBOX_COMPLETION_PATH}'\n\
         after=agent-workspace-evidence\n\
         timeout={sandbox_evidence}\n\
         \n\
         # Workspace slot allocation and deletion use the same principal lock\n\
         # as default sandbox setup and Firefox grant changes.\n\
         [agent-workspace-evidence]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-login exec-primary -- /bin/td-agent workspace-oracle\n\
         cgroup=session\n\
         after=sandbox-default,grant-evidence\n\
         timeout=600\n\
         \n\
         [release-source]\n\
         type=oneshot\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-update init\n\
         after=td-firstboot\n\
         requires=td-firstboot\n\
         timeout=180\n\
         log=/var/log/svc/release-source.log\n\
         console=yes\n\
         \n\
         # Asserts the identity is readable through the MUTABLE_ETC symlinks.\n\
         [rootcheck]\n\
         type=oneshot\n\
         exec=/etc/rootcheck\n\
         after=td-firstboot\n\
         timeout={rootcheck}\n\
         \n\
         # Root opens the system-wide perf descriptors, then td-profiler drops all\n\
         # credentials to the dedicated writer identity before collecting. Reports\n\
         # remain local, bounded, and group-readable for an explicitly enrolled agent.\n\
         [profiler]\n\
         type=daemon\n\
         exec=/bin/td-profiler collect --uid {profiler_uid} --gid {profiler_read_gid} --duration-secs {profiler_capture_secs} --deployment {{out}} --profiler-build {{in:td-profiler}}\n\
         after=rootcheck\n\
         requires=rootcheck\n\
         restart=on-failure\n\
         log=/var/log/svc/td-profiler.log\n\
         console=yes\n\
         \n\
         # A trusted one-shot prints the shared boot marker only after one current-boot\n\
         # capture has nonzero samples, complete reports, and no loss/corruption. On\n\
         # the exact QEMU autotest token it also selects the longer attribution wait,\n\
         # supplies a deterministic CPU workload and requires the persisted line report\n\
         # to attribute that named function. Ordinary boots retain the 300-second wait.\n\
         [profiler-evidence]\n\
         type=oneshot\n\
         exec=/bin/td-profiler evidence {profiler_capture_root} --timeout-secs {profiler_evidence_timeout_secs} --attribution-timeout-secs {profiler_attribution_evidence_timeout_secs} --uid {profiler_uid} --gid {profiler_read_gid} --attribution-cmdline-token {profiler_attribution_cmdline_token}\n\
         after=profiler\n\
         requires=profiler\n\
         timeout={profiler_evidence_service_timeout_secs}\n\
         log=/var/log/svc/td-profiler-evidence.log\n\
         console=yes\n\
         \n\
         # The compositor owns display/input; the human and audio retain separate runtimes.\n\
         [seat]\n\
         type=oneshot\n\
         exec=/bin/td-seatd assign --uid {ui_uid} --gid {ui_gid} --compositor-uid {compositor_uid} --audio-uid {audio_uid} --audio-gid {audio_gid}\n\
         after=rootcheck\n\
         timeout={seat}\n\
         \n\
         # Each evdev node, and each playback node for audio, that appears\n\
         # later gets the same assignment (td-compositor/DESIGN.md, \"Input\n\
         # hotplug\" and \"Playback nodes\").\n\
         [seat-watch]\n\
         type=daemon\n\
         exec=/bin/td-seatd watch --uid {ui_uid} --gid {ui_gid} --compositor-uid {compositor_uid} --audio-uid {audio_uid} --audio-gid {audio_gid}\n\
         after=seat\n\
         requires=seat\n\
         restart=always\n\
         log=/var/log/svc/td-seat-watch.log\n\
         \n\
         [vm-power]\n\
         type=daemon\n\
         exec=/bin/td-vm-guest power-serve\n\
         after=seat\n\
         requires=seat\n\
         restart=always\n\
         log=/var/log/svc/td-vm-power.log\n\
         \n\
         # Guest Git keys belong to the human; no private key crosses the bridge.\n\
         [vm-guest]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-vm-guest serve\n\
         after=seat,netup\n\
         requires=seat,td-firstboot\n\
         restart=always\n\
         log=/var/log/svc/td-vm-guest.log\n\
         \n\
         # The service-only audio identity owns the playback PCMs and daemon\n\
         # socket. A live connect is required before applications may launch.\n\
         [audio]\n\
         type=daemon\n\
         exec=/bin/td-seatd exec-audio --uid {ui_uid} --gid {ui_gid} --compositor-uid {compositor_uid} --audio-uid {audio_uid} --audio-gid {audio_gid} -- /bin/td-login exec-service-as {audio_user} -- /bin/td-audio serve --socket {audio_socket} --output-uid {compositor_uid}\n\
         after=seat\n\
         requires=seat\n\
         ready=/bin/td-login exec-service-as {audio_user} -- /bin/td-audio probe --socket {audio_socket}\n\
         ready-timeout=30\n\
         restart=always\n\
         log=/var/log/svc/td-audio.log\n\
         console=yes\n\
         \n\
         # Networking after the read-only-root self-check.\n\
         [netup]\n\
         type=oneshot\n\
         exec=/etc/netup\n\
         after=rootcheck\n\
         timeout={netup}\n\
         \n\
         [network]\n\
         type=daemon\n\
         exec=/bin/td-netd watch --wifi-owner {ui_uid}\n\
         after=netup\n\
         restart=always\n\
         log=/var/log/svc/network.log\n\
         console=yes\n\
\n\
         # Firstboot reserves the broker identity and prepares its protected\n\
         # runtime. Human clients cannot replace this service's socket.\n\
         [busd]\n\
         type=daemon\n\
         cgroup=service\n\
         exec=/bin/td-login exec-service-as {broker_user} -- /bin/td-busd run-session\n\
         after=seat\n\
         requires=seat,td-firstboot\n\
         ready=/bin/td-login exec-primary -- /bin/td-busd probe {bus_socket}\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         # The fetch service (applications/updates.md#td-mail-and-td-news): td-fetchd's socket in a\n\
         # directory of its own under the UI user's runtime directory, which\n\
         # td-jail binds read-only, as a directory, into a jail that carries\n\
         # sockets=fetch. After netup as well as seat: it is the one\n\
         # network client the applications have. A jail proves the socket\n\
         # accepting before it launches, so mail and news require this unit.\n\
         # The socket is authenticated by its mode alone (0600 under the 0700\n\
         # runtime directory), which is why it runs as the account itself.\n\
         [fetchd]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-fetchd run --socket /run/user/{ui_uid}/td-fetch/socket\n\
         after=seat,netup\n\
         requires=seat\n\
         ready=/bin/td-login exec-primary -- /bin/td-fetchd probe /run/user/{ui_uid}/td-fetch/socket\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         # The egress relay (td-agent/DESIGN.md §10): td-egressd's socket in a\n\
         # directory of its own under the UI user's runtime directory, where\n\
         # td-agent looks for it; a workspace's commands reach the network\n\
         # through it, per connection, as its policy and the person allow.\n\
         # Authenticated by its mode alone, as the fetch service's is.\n\
         [egressd]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-egressd run --socket /run/user/{ui_uid}/td-egress/socket\n\
         after=seat,netup\n\
         requires=seat\n\
         ready=/bin/td-login exec-primary -- /bin/td-egressd probe /run/user/{ui_uid}/td-egress/socket\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         # td-web's own fetch service (td-web/DESIGN.md §3): a service-account\n\
         # jail takes sockets=fetch only from its own runtime directory, which\n\
         # td-firstboot prepares as the account's, so the browser's service\n\
         # runs as that account and shares nothing with the human's fetchd.\n\
         # Every boot, not on demand: the launcher's start of [web] requires\n\
         # it running, and a skipped unit would satisfy that with no socket.\n\
         [mail-fetch]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-service-as tda{mail_uid} -- /bin/td-fetchd run --socket /run/user/{mail_uid}/td-fetch/socket\n\
         after=td-firstboot,netup\n\
         requires=td-firstboot\n\
         ready=/bin/td-login exec-service-as tda{mail_uid} -- /bin/td-fetchd probe /run/user/{mail_uid}/td-fetch/socket\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         [news-fetch]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-service-as tda{news_uid} -- /bin/td-fetchd run --socket /run/user/{news_uid}/td-fetch/socket\n\
         after=td-firstboot,netup\n\
         requires=td-firstboot\n\
         ready=/bin/td-login exec-service-as tda{news_uid} -- /bin/td-fetchd probe /run/user/{news_uid}/td-fetch/socket\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         [web-fetch]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-service-as tda{web_uid} -- /bin/td-fetchd run --socket /run/user/{web_uid}/td-fetch/socket --workers 12\n\
         after=td-firstboot,netup\n\
         requires=td-firstboot\n\
         ready=/bin/td-login exec-service-as tda{web_uid} -- /bin/td-fetchd probe /run/user/{web_uid}/td-fetch/socket\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         # Boot evidence under the autotest token only: the probe, as the UI\n\
         # user, asks the service for a loopback URL and gets the policy's exact\n\
         # refusal, which proves the socket, the framing and the policy without\n\
         # depending on a route out. The in-jail half is the mail and news markers:\n\
         # their jails carry the grant and stage 2 refuses to launch without\n\
         # the socket bound. The marker waits for TLS setup like the other\n\
         # exact lines; the shell leader stays, so the unit keeps its leaf.\n\
         [fetch-evidence]\n\
         type=oneshot\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; /bin/td-login exec-primary -- /bin/td-fetchd probe /run/user/{ui_uid}/td-fetch/socket && /bin/echo {fetch_marker}'\n\
         after=fetchd,firefox-tls-setup\n\
         requires=fetchd\n\
         timeout={application_evidence}\n\
         \n\
         # Root prepares one read-only mapped Downloads view for the portal while\n\
         # Firefox's account holds the grant of it; each Firefox launch repeats it.\n\
         [portal-files]\n\
         type=oneshot\n\
         exec=/bin/td-authd prepare-portal-files\n\
         after=td-firstboot\n\
         requires=td-firstboot\n\
         timeout=30\n\
         \n\
         # Root maps each file handler's private handoff directory, Firefox's\n\
         # and, once the image declares it, the PDF viewer's, writable for the\n\
         # portal, which copies OpenURI.OpenFile's files there for the handler\n\
         # to read through its read-only ~/Opened grant.\n\
         [firefox-handoff]\n\
         type=oneshot\n\
         exec=/bin/td-authd prepare-portal-handoff\n\
         after=td-firstboot\n\
         requires=td-firstboot\n\
         timeout=30\n\
         \n\
         # Root supervises the dedicated service child and retains activation.\n\
         [portal]\n\
         type=daemon\n\
         exec=/bin/td-portal supervise --bus {bus_socket} --settings {portal_settings}\n\
         after=busd,portal-files,firefox-handoff\n\
         requires=busd\n\
         ready=/bin/td-login exec-primary -- /bin/td-portal probe --bus {bus_socket} --settings {portal_settings}\n\
         ready-timeout=30\n\
         restart=always\n\
         log={portal_service_log}\n\
         console=yes\n\
         \n\
         # Readiness output is discarded by td-svc. This separate client repeats\n\
         # the exact live Settings, Request and unsupported-portal exchanges\n\
         # with console output, making routing, reply, directed-signal and\n\
         # refusal QEMU evidence rather than a startup assertion.\n\
         # Wait for TLS setup: on its failure path it writes to the console\n\
         # unframed (set -eu's shell diagnostics, td-netd or td-test-https\n\
         # errors), so once it has settled td-svc's one-write service prefix\n\
         # is an attributable exact line, as for every exact-line evidence\n\
         # unit. The edges stay until QEMU evidence shows they can go. This is\n\
         # ordering only: TLS setup is not required by portal evidence.\n\
         # td-recipe-eval requires exact {portal_runtime_marker},\n\
         # {portal_request_runtime_marker}, and\n\
         # {portal_unavailable_runtime_marker} lines.\n\
         [portal-evidence]\n\
         type=oneshot\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-portal probe --bus {bus_socket} --settings {portal_settings}\n\
         after=portal,firefox-tls-setup\n\
         requires=portal\n\
         timeout=30\n\
         log=/var/log/svc/td-portal-evidence.log\n\
         console=yes\n\
         \n\
         # The private pair admits the enrolled compositor before display access.\n\
         # It drives the card; the framebuffer only on a machine without one.\n\
         # Both halves' output is kept, td-authd's account of the helpers it\n\
         # starts included, and copied to the console behind the unit's name.\n\
         [wayland]\n\
         type=daemon\n\
         cgroup=service\n\
         exec=/bin/td-authd terminal-serve --primary --peer-uid {compositor_uid}\n\
         pair-exec=/bin/td-login exec-service-as {compositor_user} -- /bin/td-compositor run --card /run/td-seat-card --framebuffer /dev/fb0 --input /dev/input --socket {wayland_socket} --portal-socket {portal_wayland_socket} --control-socket {control_socket} --terminal-authority stdin --application-ready-socket {firefox_window_ready_socket} --application-app-id {firefox_app_id} --application-content-rgb-a {firefox_content_rgb_a} --application-content-rgb-b {firefox_content_rgb_b}\n\
         after=seat,sandbox-default\n\
         requires=seat\n\
         ready=/bin/td-login exec-primary -- /bin/td-compositor probe {wayland_socket}\n\
         ready-timeout=30\n\
         restart=always\n\
         log=/var/log/svc/wayland.log\n\
         console=yes\n\
         \n\
         [seat-access-evidence]\n\
         type=oneshot\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-seatd probe-access --uid {ui_uid} --gid {ui_gid} --compositor-uid {compositor_uid} --audio-uid {audio_uid} --audio-gid {audio_gid}\n\
         after=wayland,firefox-tls-setup\n\
         requires=wayland\n\
         timeout=30\n\
         \n\
         # Only an automated boot starts a terminal. Ordinary sessions open one\n\
         # from the launcher; live sessions start only the installer. Skipping\n\
         # settles the unit ready without spawning or probing it, so boot health\n\
         # still runs after the compositor and seat-access checks. The oracle's\n\
         # terminal proves a presented frame, matching PTY grid and started child.\n\
         [terminal]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-login exec-primary -- /bin/env TD_CONTROL_SOCKET={control_socket} /bin/td-term run --socket {wayland_socket} --ready-socket /run/user/{ui_uid}/td-term-ready\n\
         after=wayland\n\
         requires=wayland\n\
         ready=/bin/td-login exec-primary -- /bin/td-term probe /run/user/{ui_uid}/td-term-ready\n\
         ready-timeout=30\n\
         restart=always\n\
         \n\
         # Mounts removable media that arrive while the compositor says the\n\
         # session is unlocked; one that arrives behind the lock waits for a\n\
         # replug or `td-disks media mount`.\n\
         [media-watch]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={live_medium}\n\
         exec=/bin/td-login exec-primary -- /bin/td-disks media-watch {control_socket}\n\
         after=wayland,media\n\
         requires=wayland,media\n\
         restart=always\n\
         log=/var/log/svc/media-watch.log\n\
         \n\
         # The source-built applications, a td-ui window each, launched\n\
         # direct as Firefox is with no terminal: the program runs in its own\n\
         # jail, and the unit is ready once the compositor's layout report\n\
         # names its toplevel by the app id the client sets, anchored at the\n\
         # record's every field so a title cannot forge one; a client that\n\
         # could not open its window is a unit that never becomes ready. Mail\n\
         # opens its window before the account connects, so the minutes\n\
         # discovery can take do not count against the wait. Like Firefox they\n\
         # start at boot only where the oracles ask ({applications_on_demand}\n\
         # is absent): an ordinary session runs `mail` or `news` from the\n\
         # terminal, where td-jail admits the session's own uid and its\n\
         # diagnostics reach the shell (applications/updates.md#relaunching-a-shipped-application), and `web`\n\
         # from its launcher card, since it runs as its own service account\n\
         # (td-web/DESIGN.md §3). restart=never:\n\
         # a client that exits is not restarted by a loop that would hide a\n\
         # broken configuration behind a flickering window. The compositor\n\
         # tiles a new window into the active workspace, so on an oracle's\n\
         # boot the control channel makes workspace {application_workspace}\n\
         # active before any starts and returns to the first once all are\n\
         # decided: the first stays the shell's and Firefox's, whose tiles the\n\
         # physical-input oracle binds, and Firefox maps only after the return.\n\
         # The switch is an ordering, not a requirement: a channel that failed\n\
         # loses the placement, not the applications, and the placement\n\
         # evidence below says so.\n\
         [applications-workspace]\n\
         type=oneshot\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} workspace {application_workspace}\n\
         after=terminal\n\
         requires=wayland\n\
         timeout={application_place}\n\
         \n\
         # Mail causes the portal credential receipt. Wait for TLS setup\n\
         # so its failure-path console text cannot split that marker.\n\
         [mail]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-authd application-start {ui_uid} {mail_name} direct --\n\
         after=busd,portal,mail-fetch,applications-workspace,firefox-tls-setup\n\
         requires=wayland,busd,mail-fetch,td-firstboot\n\
         ready=/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{mail_program} title=\"'\n\
         ready-timeout=30\n\
         restart=never\n\
         \n\
         # Boot evidence under the autotest token only: the client itself, by\n\
         # the program its entry runs as, is still in the jail instance\n\
         # {application_settle} seconds after the window reported ready, so it started on\n\
         # the configuration td-firstboot provisioned and did not exit on it.\n\
         # requires= keeps a window whose readiness failed from being probed\n\
         # at all. The marker is one exact console line, so the probe waits for\n\
         # TLS setup as the portal evidence does, so that one-shot's\n\
         # failure-path console text cannot prefix it. Mutable user state\n\
         # cannot block bootsuccess.\n\
         [mail-evidence]\n\
         type=oneshot\n\
         unless-exists={live_medium}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; /bin/td-util sleep {application_settle}; /bin/td-login exec-service-as tda{mail_uid} -- /bin/td-jail --probe-process-token {mail_name} {mail_program} && /bin/td-login exec-service-as tda{mail_uid} -- /bin/td-jail --probe-application-filter {mail_name} {mail_name} && /bin/echo {mail_marker}'\n\
         after=mail,firefox-tls-setup\n\
         requires=mail\n\
         timeout={application_evidence}\n\
         \n\
         # The news reader: a td-ui window of its own, launched direct as\n\
         # Firefox is, with no terminal. Ready once the compositor's report\n\
         # shows its toplevel, which the client names by app id; a client\n\
         # that could not open its window is a unit that never becomes\n\
         # ready, as one that could not open its pty was.\n\
         [news]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-authd application-start {ui_uid} {news_name} direct --\n\
         after=busd,news-fetch,applications-workspace\n\
         requires=wayland,busd,news-fetch,td-firstboot\n\
         ready=/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{news_program} title=\"'\n\
         ready-timeout=30\n\
         restart=never\n\
         \n\
         # As mail-evidence, for news.\n\
         [news-evidence]\n\
         type=oneshot\n\
         unless-exists={live_medium}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; /bin/td-util sleep {application_settle}; /bin/td-login exec-service-as tda{news_uid} -- /bin/td-jail --probe-process-token {news_name} {news_program} && /bin/td-login exec-service-as tda{news_uid} -- /bin/td-jail --probe-application-filter {news_name} {news_name} && /bin/echo {news_marker}'\n\
         after=news,firefox-tls-setup\n\
         requires=news\n\
         timeout={application_evidence}\n\
         \n\
         # td-web, td's own browser (td-web/DESIGN.md §3): a td-ui window as\n\
         # news's is, ready the same way, but under its own service account\n\
         # with its own fetch service, so no terminal starts it: on an\n\
         # ordinary boot its launcher card does, through td-svc, and only an\n\
         # oracle's boot starts it here, on the applications' workspace.\n\
         [web]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-authd application-start {ui_uid} {web_name} direct --\n\
         after=busd,web-fetch,applications-workspace\n\
         requires=wayland,busd,web-fetch,td-firstboot\n\
         ready=/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{web_program} title=\"'\n\
         ready-timeout=30\n\
         restart=never\n\
         \n\
         # As news-evidence, for web, but asked as td-web's own account: its\n\
         # jail is in that account's delegated cgroup, which td-jail reads\n\
         # only as its owner, as Firefox's evidence asks as its account. So\n\
         # a launch the workload ledger, the jail or the account's fetch\n\
         # directory broke prints no marker.\n\
         [web-evidence]\n\
         type=oneshot\n\
         unless-exists={live_medium}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; /bin/td-util sleep {application_settle}; /bin/td-login exec-service-as tda{web_uid} -- /bin/td-jail --probe-process-token {web_name} {web_program} && /bin/td-login exec-service-as tda{web_uid} -- /bin/td-jail --probe-application-filter {web_name} {web_name} && /bin/echo {web_marker}'\n\
         after=web,firefox-tls-setup\n\
         requires=web\n\
         timeout={application_evidence}\n\
         \n\
         # A link the human's own process asks the portal to give td-web:\n\
         # news's td-open with `--with web` sets `td.handler=web`, and the\n\
         # portal finds td-web's `org.td.web.*` name beside Firefox's, has the\n\
         # broker place its owner in the web application, and calls its\n\
         # OpenURL, which td-web takes from the portal alone. td-fetchd refuses\n\
         # the loopback link at once, so the window shows its error page,\n\
         # titled by the link. Each step is asked again a second apart, a\n\
         # bounded number of times, while td-web takes its name and paints;\n\
         # the portal's log must record the link opened for td-web. The caller\n\
         # is unconfined (`app=-`): no application opens a link unasked.\n\
         [web-link-evidence]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; package=$(/bin/rg -o -r \"\\$1\" \"^{news_name}\\t(.+)$\" /etc/td-applications.tsv) || {{ /bin/td-util printf \"web-link-evidence: no {news_name} package\\n\"; exit 1; }}; n=0; while :; do if said=$(/bin/td-login exec-primary -- /bin/env DBUS_SESSION_BUS_ADDRESS=unix:path={bus_socket} \"$package/files/bin/td-open\" --with web {web_link} 2>&1); then break; fi; n=$((n+1)); [ \"$n\" -lt {web_link_open_attempts} ] || {{ /bin/td-util printf \"web-link-evidence: the portal did not hand td-web the link: %s\\n\" \"$said\"; exit 1; }}; /bin/td-util sleep 1; done; n=0; while :; do layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout 2>&1) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{web_program} title={web_link} - td-web\" && break; n=$((n+1)); [ \"$n\" -lt {web_link_attempts} ] || {{ /bin/td-util printf \"web-link-evidence: td-web did not show the link: %s\\n\" \"$layout\"; exit 1; }}; /bin/td-util sleep 1; done; n=0; while :; do /bin/rg -qF \"TD-PORTAL-OPEN-URI app=- scheme=https handler=web response=0 outcome=opened\" {portal_service_log} && break; n=$((n+1)); [ \"$n\" -lt {web_link_attempts} ] || {{ /bin/td-util printf \"web-link-evidence: the portal did not record the opening\\n\"; exit 1; }}; /bin/td-util sleep 1; done; /bin/echo {web_link_marker}'\n\
         after=web-evidence,portal,firefox-tls-setup\n\
         requires=web,portal\n\
         timeout={web_link_evidence}\n\
         \n\
         # td-pdf-view, td's PDF viewer (td-pdf/DESIGN.md §8.5): a td-ui\n\
         # window under its own service account, as web's is, started empty:\n\
         # the portal hands it the documents the person gives it on the\n\
         # open-with card, copied into the ~/Opened firefox-handoff prepares\n\
         # for it. On an ordinary boot its launcher card or that card starts\n\
         # it; only an oracle's boot starts it here, on the applications'\n\
         # workspace.\n\
         [pdf]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-authd application-start {ui_uid} {pdf_name} direct --\n\
         after=busd,firefox-handoff,applications-workspace\n\
         requires=wayland,busd,td-firstboot\n\
         ready=/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{pdf_program} title=\"'\n\
         ready-timeout=30\n\
         restart=never\n\
         \n\
         # As web-evidence, for pdf, asked as td-pdf-view's own account; its\n\
         # stage 2 holds the standard program, since no allowlist has been\n\
         # derived from its binary yet.\n\
         [pdf-evidence]\n\
         type=oneshot\n\
         unless-exists={live_medium}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; /bin/td-util sleep {application_settle}; /bin/td-login exec-service-as tda{pdf_uid} -- /bin/td-jail --probe-process-token {pdf_name} {pdf_program} && /bin/td-login exec-service-as tda{pdf_uid} -- /bin/td-jail --probe-application-filter {pdf_name} standard && /bin/echo {pdf_marker}'\n\
         after=pdf,firefox-tls-setup\n\
         requires=pdf\n\
         timeout={application_evidence}\n\
         \n\
         # A PDF the human's own process asks the portal to open, on a boot\n\
         # whose host presses the open-with card's key (td-pdf/DESIGN.md\n\
         # §8.5): news's td-open hands the portal the file by descriptor, the\n\
         # portal raises the compositor's card offering td-pdf-view first,\n\
         # and once the compositor's own report says the card is up and would\n\
         # take a key, the card-ready line asks the host for `1`. td-pdf-view\n\
         # runs already, so the pick starts nothing new: the portal copies the\n\
         # file into its handoff view and calls its intake, its window shows\n\
         # the document by name, td-open is answered 0, and the portal's log\n\
         # records it opened for pdf. Each read repeats a second apart, a\n\
         # bounded number of times.\n\
         [pdf-open-evidence]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'line=\" $(/bin/cat /proc/cmdline) \"; case \"$line\" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; case \"$line\" in *\" {pdf_open_token} \"*) :;; *) exit 0;; esac; package=$(/bin/rg -o -r \"\\$1\" \"^{news_name}\\t(.+)$\" /etc/td-applications.tsv) || {{ /bin/td-util printf \"pdf-open-evidence: no {news_name} package\\n\"; exit 1; }}; /bin/td-util printf \"%s\\n\" {pdf_open_document}> {pdf_open_file} || exit 1; /bin/td-util chmod 0644 {pdf_open_file} || exit 1; /bin/td-login exec-primary -- /bin/env DBUS_SESSION_BUS_ADDRESS=unix:path={bus_socket} \"$package/files/bin/td-open\" {pdf_open_file} > /run/td-pdf-open-evidence.log 2>&1 & opener=$!; n=0; while :; do layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout 2>&1) && /bin/echo \"$layout\" | /bin/grep -qx \"open-with shown=yes rows=pdf[a-z,]* settled=yes\" && break; n=$((n+1)); [ \"$n\" -lt {pdf_card_attempts} ] || {{ /bin/td-util printf \"pdf-open-evidence: no settled card offered td-pdf-view first: %s; td-open said: %s\\n\" \"$layout\" \"$(/bin/cat /run/td-pdf-open-evidence.log)\"; exit 1; }}; /bin/td-util sleep 1; done; /bin/echo {pdf_card_marker}; n=0; while :; do layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout 2>&1) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{pdf_program} title=td-pdf-open-evidence.pdf \" && break; n=$((n+1)); [ \"$n\" -lt {pdf_open_attempts} ] || {{ /bin/td-util printf \"pdf-open-evidence: td-pdf-view did not show the document: %s; td-open said: %s\\n\" \"$layout\" \"$(/bin/cat /run/td-pdf-open-evidence.log)\"; exit 1; }}; /bin/td-util sleep 1; done; wait \"$opener\" || {{ /bin/td-util printf \"pdf-open-evidence: td-open was not answered 0: %s\\n\" \"$(/bin/cat /run/td-pdf-open-evidence.log)\"; exit 1; }}; n=0; while :; do /bin/rg -qF \"TD-PORTAL-OPEN-URI app=- scheme=file handler=pdf response=0 outcome=opened\" {portal_service_log} && break; n=$((n+1)); [ \"$n\" -lt {pdf_open_attempts} ] || {{ /bin/td-util printf \"pdf-open-evidence: the portal did not record the opening\\n\"; exit 1; }}; /bin/td-util sleep 1; done; /bin/echo {pdf_opened_marker}'\n\
         after=pdf-evidence,portal,firefox-tls-setup\n\
         requires=pdf,portal\n\
         timeout={pdf_open_evidence}\n\
         \n\
         # The view returns to the first workspace once the applications are\n\
         # decided, ready or not, so Firefox maps beside the shell.\n\
         [shell-workspace]\n\
         type=oneshot\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} workspace 1\n\
         after=mail,news,web,pdf\n\
         requires=wayland\n\
         timeout={application_place}\n\
         \n\
         # Boot evidence under the autotest token only: the compositor's own\n\
         # report shows the first workspace active, the first and the\n\
         # applications' occupied and no other, and one window on the first,\n\
         # the shell's, where the physical-input oracle expects it alone; every\n\
         # other window is then on the applications' workspace. Firefox waits\n\
         # for this, so the count is taken before its window maps, and the\n\
         # marker waits for TLS setup like the other exact lines.\n\
         [placement-evidence]\n\
         type=oneshot\n\
         unless-exists={live_medium}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) || exit 1; /bin/echo \"$layout\" | /bin/grep -qxF \"workspace active=1 occupied=1,{application_workspace}\" && /bin/td-util test \"$(/bin/echo \"$layout\" | /bin/grep -c \"^window id=[^ ]* object=[^ ]* workspace=1 \")\" -eq 1 && /bin/echo {placed_marker}'\n\
         after=shell-workspace,firefox-tls-setup\n\
         requires=shell-workspace\n\
         timeout={application_place}\n\
         \n\
         # Boot evidence under the autotest token and the dmabuf token only\n\
         # (applications/hardware-rendering.md, \"Testing\"): td-dmabuf-probe,\n\
         # which only the disposable test volume carries, runs as root, opens\n\
         # vgem's card node, drops to the human's identity before it speaks\n\
         # Wayland, and prints a TD-DMABUF- line for each proof: the import,\n\
         # fences, CPU composition, release and each hostile client. Without\n\
         # both tokens it exits 0 at once; with them and no probe it fails.\n\
         [dmabuf-evidence]\n\
         type=oneshot\n\
         exec=/bin/sh -c 'line=\" $(/bin/cat /proc/cmdline) \"; case \"$line\" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; case \"$line\" in *\" {vgem_dmabuf_token} \"*) :;; *) exit 0;; esac; exec {dmabuf_probe} {ui_uid} {ui_gid} {wayland_socket} {control_socket}'\n\
         after=wayland\n\
         requires=wayland\n\
         timeout={dmabuf_evidence}\n\
         \n\
         # The installer wizard, on a live boot only (td-install/INSTALLER.md):\n\
         # the session's one window, on the first workspace, whole-output and\n\
         # holding the keyboard. The compositor's session is prepared, and with\n\
         # it the setup intake bound, before its display listener exists. Its\n\
         # evidence lines are exact console lines, so it waits for TLS setup\n\
         # as the other evidence does, so that one-shot's failure-path\n\
         # console text cannot split them. It\n\
         # runs as its own service identity, unjailed and without disk\n\
         # authority, and reaches root's installation service only through\n\
         # td-authd's setup intake, which admits that identity alone. An\n\
         # installed boot's exec exits 0 at once and its probe passes.\n\
         # restart=never: a wizard that exits is not relaunched behind the\n\
         # person mid-installation.\n\
         [setup]\n\
         type=daemon\n\
         cgroup=service\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {live_cmdline_token} \"*) exec /bin/td-login exec-service-as {installer_user} -- /bin/env -u HOME WAYLAND_DISPLAY={wayland_socket} /bin/td-setup;; *) exit 0;; esac'\n\
         after=wayland,firefox-tls-setup\n\
         requires=wayland\n\
         ready=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {live_cmdline_token} \"*) :;; *) exit 0;; esac; layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{window_record}{setup_app_id} title=\"'\n\
         ready-timeout={setup_ready_timeout}\n\
         restart=never\n\
         \n\
         # Boot evidence on a live boot under the autotest token only: the\n\
         # wizard's is the session's one window, on the first workspace and\n\
         # the only one occupied, visible and focused, its tile holds\n\
         # td-setup's smallest page, and td-authd's live setup intake is\n\
         # bound for it. The record's sizes precede its title.\n\
         [setup-evidence]\n\
         type=oneshot\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; case \" $(/bin/cat /proc/cmdline) \" in *\" {live_cmdline_token} \"*) :;; *) exit 0;; esac; layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} layout) || exit 1; /bin/echo \"$layout\" | /bin/grep -qxF \"workspace active=1 occupied=1\" || exit 1; /bin/td-util test \"$(/bin/echo \"$layout\" | /bin/grep -c \"^window \")\" -eq 1 || exit 1; /bin/td-util test \"$(/bin/echo \"$layout\" | /bin/grep -c \"{window_record}{setup_app_id} title=\")\" -eq 1 || exit 1; window=$(/bin/echo \"$layout\" | /bin/grep \"{focused_record}{setup_app_id} title=\") || exit 1; width=${{window#* width=}}; width=${{width%% *}}; height=${{window#* height=}}; height=${{height%% *}}; /bin/td-util test \"$width\" -ge {setup_min_width} && /bin/td-util test \"$height\" -ge {setup_min_height} && /bin/td-util test -e {setup_intake} && /bin/echo {setup_marker}'\n\
         after=setup,firefox-tls-setup\n\
         requires=setup\n\
         timeout={application_place}\n\
         \n\
         # The HTTPS origin is td-net's rustls applet, td-test-https. Setup mints\n\
         # an ephemeral CA plus localhost identity under /run; the root-owned CA\n\
         # and exact policy are the only two extra files td-jail will admit into\n\
         # Firefox's synthetic /etc. Ordinary boots create neither file.\n\
         [firefox-tls-setup]\n\
         type=oneshot\n\
         exec=/etc/firefox-tls-setup\n\
         after=seat\n\
         requires=seat\n\
         timeout={firefox_tls_setup_timeout}\n\
         \n\
         [firefox-tls-origin]\n\
         type=daemon\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /etc/firefox-tls-origin\n\
         after=firefox-tls-setup\n\
         requires=firefox-tls-setup\n\
         ready=/etc/firefox-tls-ready\n\
         ready-timeout=30\n\
         restart=on-failure\n\
         \n\
         # The QEMU-only profile is volatile test state, not consent recorded for\n\
         # the installed browser. Mozilla's own automation preferences suppress\n\
         # first-run pre-onboarding only when td.autotest=1 is on the kernel\n\
         # command line. Trust comes from the exact root-owned policy above.\n\
         [firefox-autotest]\n\
         type=oneshot\n\
         cgroup=session\n\
         exec=/bin/td-login exec-service-as tda65536 -- /bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) root={firefox_autotest_host_root}; /bin/mkdir -p \"$root/profile\" && /bin/td-util chmod 0700 \"$root\" \"$root/profile\" && /bin/rm -f \"$root/.user.js.tmp\" && /bin/td-util printf \"%s\\n\" \"user_pref(\\\"browser.preonboarding.enabled\\\", false);\" \"user_pref(\\\"termsofuse.bypassNotification\\\", true);\" \"user_pref(\\\"browser.download.useDownloadDir\\\", true);\" \"user_pref(\\\"browser.download.folderList\\\", 2);\" \"user_pref(\\\"browser.download.dir\\\", \\\"/home/td/Downloads\\\");\" > \"$root/.user.js.tmp\" && /bin/td-util chmod 0600 \"$root/.user.js.tmp\" && /bin/mv \"$root/.user.js.tmp\" \"$root/profile/user.js\";; *) :;; esac'\n\
         after=seat,td-firstboot\n\
         requires=seat,td-firstboot\n\
         timeout=30\n\
         \n\
         # Firefox is also QEMU boot evidence. td-login passes a literal argv and\n\
         # td-jail resolves argv[0] through the immutable image registry. Under\n\
         # autotest only, Firefox receives the volatile profile, verified URL,\n\
         # and loopback-only Marionette server used by the support oracle;\n\
         # ordinary boots retain Firefox's own first-run and default-profile flow.\n\
         # placement-evidence: Firefox's window maps only once the view is back\n\
         # on the first workspace and its count is taken, so the tile beside\n\
         # the shell is its.\n\
         [firefox]\n\
         type=daemon\n\
         cgroup=session\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) exec /bin/td-authd application-start {ui_uid} {firefox_name} direct -- --marionette --profile {firefox_autotest_profile} {firefox_tls_url};; *) exec /bin/td-authd application-start {ui_uid} {firefox_name} direct --;; esac'\n\
         after=audio,busd,portal,wayland,firefox-handoff,firefox-autotest,firefox-tls-origin,placement-evidence,firefox-fetch,software-evidence,grant-request\n\
         requires=wayland,firefox-autotest,firefox-tls-origin,td-firstboot\n\
         ready=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) exec /bin/td-login exec-primary -- /bin/td-compositor probe-application {firefox_window_ready_socket} {firefox_app_id} {firefox_content_rgb_a} {firefox_content_rgb_b} --quiet;; *) exit 0;; esac'\n\
         ready-timeout={firefox_ready_timeout}\n\
         restart=on-failure\n\
         \n\
         # An oracle installs Firefox before it starts, so its readiness\n\
         # deadline measures a launch, not a download (applications/updates.md#flathub-applications),\n\
         # through root's application-cache operation, the path td-software's\n\
         # Install takes: the boot's feed, then Flathub. It runs exactly when\n\
         # Firefox autostarts; anywhere else nothing installs until the owner\n\
         # asks in td-software. Its output, the operation's diagnostic and\n\
         # td-app's last line on a failure, is copied to the console whole\n\
         # lines at a time, so it cannot split another unit's marker. That is\n\
         # all it shows: td-app's progress stays root's, and a run td-svc\n\
         # kills at its bound shows only td-svc's timeout.\n\
         [firefox-fetch]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/td-authd application-cache {ui_uid} {firefox_name} install\n\
         after=td-firstboot,netup\n\
         requires=td-firstboot\n\
         timeout={application_fetch}\n\
         log=/var/log/svc/firefox-fetch.log\n\
         console=yes\n\
         \n\
         # td-software's request path, end to end, before Firefox starts so\n\
         # the marker precedes the greeter (td-software/DESIGN.md §6.4): as\n\
         # the human, the control socket's `install` (an update of the Firefox\n\
         # just installed, against the feed), then `status` until root reports\n\
         # that install's success and a later record naming `current`; then\n\
         # root's runtime-cache status must name the runtime store's\n\
         # `current`, and Firefox's cache must deploy its application alone.\n\
         # An\n\
         # `unavailable` (root reading the status first) is asked again until\n\
         # a deadline on /proc/uptime. A failed install, or the deadline\n\
         # passing, prints td-ctl's last answer. It\n\
         # writes the console directly, so it follows firefox-tls-setup as\n\
         # the other exact-line evidence does.\n\
         [software-evidence]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; read up rest </proc/uptime; end=$((${{up%%.*}}+{software_evidence_wait})); n=0; asked=; last=; while read up rest </proc/uptime && [ \"${{up%%.*}}\" -lt \"$end\" ]; do if [ -z \"$asked\" ]; then last=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} install {firefox_name} 2>&1) && asked=1; elif last=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} status {firefox_name} 2>&1); then case \"$last\" in *\"last=install\"?\"failed\"*) /bin/td-util printf \"software-evidence: the install failed: %s\\n\" \"$last\"; exit 1;; *\"operation=none\"*\"last=install\"?\"ok\"*\"record=current\"*\"current=\"[0-9]*) store=$(/bin/td-authd runtime-cache {firefox_runtime} status 2>&1); case \"$store\" in *\"kind=runtime\"*\"current=\"[0-9]*) :;; *) /bin/td-util printf \"software-evidence: the runtime store has no current generation: %s\\n\" \"$store\"; exit 1;; esac; deploys=$(/bin/ls -1 -A {firefox_deploys} 2>&1); case \"$deploys\" in \"\"|*[!0-9a-f]*) /bin/td-util printf \"software-evidence: the application cache deploys more than its application: %s\\n\" \"$deploys\"; exit 1;; esac; /bin/echo {software_marker}; exit 0;; esac; fi; n=$((n+1)); /bin/td-util sleep 1; done; /bin/td-util printf \"software-evidence: no install record after %s polls: %s\\n\" \"$n\" \"$last\"; exit 1'\n\
         after=firefox-fetch,wayland,firefox-tls-setup\n\
         requires=wayland\n\
         timeout={software_evidence}\n\
         \n\
         # The grant request path (td-authd/DESIGN.md, \"Grant requests\"),\n\
         # before Firefox starts so its launch publishes what it adds: as\n\
         # the human, a private directory in the home, then the control\n\
         # socket's `grant` of it read-only to Firefox's account, which the\n\
         # compositor forwards as private request `2c` and root's one writer\n\
         # adds to the grant table, then `grants` listing it. An answer short\n\
         # of `added` or `unchanged` is asked again, a second apart, a bounded\n\
         # number of times. grant-evidence checks what the launch published.\n\
         [grant-request]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; home=$(/bin/td-login exec-primary -- /bin/printenv HOME) || exit 1; /bin/td-login exec-primary -- /bin/mkdir -p -m 0700 \"$home/{grant_directory}\" || exit 1; n=0; granted=; while [ \"$n\" -lt {grant_request_attempts} ]; do granted=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} grant application {firefox_name} ro {grant_directory} 2>&1); case \"$granted\" in added|unchanged) break;; esac; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {grant_request_attempts} ] || {{ /bin/td-util printf \"grant-request: the grant was not made: %s\\n\" \"$granted\"; exit 1; }}; listed=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} grants application {firefox_name} 2>&1); case \"$listed\" in *\"ro\"?\"{grant_directory}\"*) exit 0;; esac; /bin/td-util printf \"grant-request: the listing lacks the grant: %s\\n\" \"$listed\"; exit 1'\n\
         after=software-evidence,wayland\n\
         requires=wayland\n\
         timeout={grant_request}\n\
         \n\
         # What Firefox's launch made of grant-request's row: root's manifest\n\
         # for its account lists the directory read-only, and the view it\n\
         # names is mounted read-only and idmapped. Then, as the human, the\n\
         # control socket's `revoke`, answered `revoked`, and a listing\n\
         # without it that keeps the seeded `Downloads`. The running Firefox\n\
         # keeps its view; its next launch publishes none.\n\
         [grant-evidence]\n\
         type=oneshot\n\
         unless-exists={applications_on_demand}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; view=$(/bin/rg -o -r \"\\$1\" \"^([0-9]+)\\tro\\t{grant_directory}$\" {firefox_grant_views}/manifest) || {{ /bin/td-util printf \"grant-evidence: the manifest lists no read-only view: %s\\n\" \"$(/bin/td-util cat {firefox_grant_views}/manifest 2>&1)\"; exit 1; }}; /bin/rg -q \"^[0-9]+ [0-9]+ [0-9]+:[0-9]+ [^ ]+ {firefox_grant_views}/$view ro,[^ ]*idmapped\" /proc/self/mountinfo || {{ /bin/td-util printf \"grant-evidence: view %s is not mounted read-only and idmapped\\n\" \"$view\"; exit 1; }}; revoked=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} revoke application {firefox_name} {grant_directory} 2>&1); [ \"$revoked\" = revoked ] || {{ /bin/td-util printf \"grant-evidence: the revoke was not made: %s\\n\" \"$revoked\"; exit 1; }}; listed=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {control_socket} grants application {firefox_name} 2>&1); case \"$listed\" in *\"{grant_directory}\"*) :;; *\"rw\"?\"Downloads\"*) /bin/echo {grant_marker}; exit 0;; esac; /bin/td-util printf \"grant-evidence: the listing after the revoke: %s\\n\" \"$listed\"; exit 1'\n\
         after=firefox\n\
         timeout={grant_evidence}\n\
         \n\
         # This application is test evidence, not deployment health. The exact\n\
         # compositor, live-cgroup and Firefox support probes must succeed before\n\
         # trusted unit code prints the marker, but mutable user state cannot\n\
         # block bootsuccess.\n\
         # A failed cold start is covered by bounded cheap polling, not td-svc's\n\
         # exponential restart backoff. Once those probes pass, at most three\n\
         # separately deadline-bounded support sessions may run. The network oracle\n\
         # adds one bounded public Firefox navigation before publication. Any later\n\
         # publication error is terminal, so the navigation cannot be repeated. No\n\
         # unit consumes this unit's spawn-ready state; atomic marker publication is\n\
         # the authority.\n\
         [firefox-evidence]\n\
         type=daemon\n\
         unless-exists={live_medium}\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {autotest_cmdline_token} \"*) :;; *) exit 0;; esac; n=0; s=0; while [ \"$n\" -lt {firefox_evidence_wait} ]; do if application=$(/bin/td-login exec-primary -- /bin/td-compositor probe-application {firefox_window_ready_socket} {firefox_app_id} {firefox_content_rgb_a} {firefox_content_rgb_b} 2>/dev/null) && content=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-process-token {firefox_name} -contentproc 2>/dev/null) && /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-resource-caps {firefox_name}; then if support=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-support); then network=; case \" $(/bin/cat /proc/cmdline) \" in *\" {nettest_cmdline_token} \"*) network=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-network) || exit 1; [ \"$network\" = {firefox_network_marker} ] || exit 1;; esac; /bin/rm -f {firefox_evidence_tmp_path} {firefox_completion_tmp_path} && /bin/td-util printf \"%s\\n\" {firefox_evidence} > {firefox_evidence_tmp_path} && /bin/td-util chmod 0644 {firefox_evidence_tmp_path} && /bin/mv {firefox_evidence_tmp_path} {firefox_evidence_path} && /bin/td-util printf \"%s\\n\" \"$application\" && /bin/td-util printf \"%s\\n\" \"$content\" && /bin/td-util printf \"%s\\n\" \"$support\" && /bin/td-util printf \"%s\\n\" \"$network\" && /bin/echo {firefox_marker} && /bin/echo {firefox_content_marker} && /bin/echo {firefox_support_marker} && /bin/td-util printf \"%s\\n\" {firefox_completion} > {firefox_completion_tmp_path} && /bin/td-util chmod 0644 {firefox_completion_tmp_path} && /bin/mv {firefox_completion_tmp_path} {firefox_completion_path} && exit 0; exit 1; fi; s=$((s+1)); [ \"$s\" -lt {firefox_support_attempts} ] || exit 1; fi; n=$((n+1)); /bin/td-util sleep 1; done; exit 1'\n\
         after=firefox,netup\n\
         restart=never\n\
         \n\
         # The first full-system QEMU boot alone asks this root-owned oracle to\n\
         # stage physical virtio input. It first waits for the support oracle's\n\
         # atomic completion so two Marionette sessions never race. Firefox then\n\
         # arms content and chrome listeners. The host waits for Firefox's\n\
         # compositor-observed cursor after the first tablet position, then a\n\
         # separate bounded stage observes the second position as real motion\n\
         # with document/input focus. A physical click at that attested point\n\
         # establishes compositor keyboard focus before the host injects a\n\
         # PS/2 key. It then advances through an open-menu,\n\
         # outside-dismiss, terminal-to-browser clipboard, and real\n\
         # HTTPS download and real FileChooser handshakes. The FileChooser arm\n\
         # and fresh read-only evidence sessions prove a trusted browser-focus\n\
         # click, then close before physical Control+O invokes Firefox's native\n\
         # Open File command. Only the portal's captured success line admits a\n\
         # fresh result session, so automation supplies no competing input or\n\
         # DOM mutation. A separate bounded unit then holds one Marionette\n\
         # session across 31 exact local HTTPS navigations over five minutes.\n\
         [terminal-authority-evidence]\n\
         type=oneshot\n\
         cgroup=session\n\
         exec=/bin/td-login exec-primary -- /bin/td-compositor probe-terminal-authority\n\
         after=firefox-evidence,placement-evidence\n\
         requires=wayland,terminal\n\
         timeout=90\n\
         \n\
         [firefox-input]\n\
         type=daemon\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {firefox_input_cmdline_token} \"*) :;; *) exit 0;; esac; primary_home=$(/bin/td-login exec-primary -- /bin/printenv HOME) || {firefox_input_give_up}; /bin/td-login exec-primary -- /bin/rm -f \"$primary_home/Downloads/{firefox_download_name}\" \"$primary_home/Downloads/{firefox_download_name}.part\" || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_input_evidence_wait} ]; do evidence=$(/bin/td-util cat {firefox_completion_path} 2>/dev/null); [ \"$evidence\" = {firefox_completion} ] && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_evidence_wait} ] || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_input_wait} ]; do /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input arm && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_wait} ] || {firefox_input_give_up}; /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input focus || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_input_wait} ]; do /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input menu && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_wait} ] || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_input_wait} ]; do /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input final && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_wait} ] || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_input_wait} ]; do /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input clipboard-refocus-arm && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_wait} ] || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_input_wait} ]; do /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input clipboard-refocus && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_wait} ] || {firefox_input_give_up}; /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input clipboard || {firefox_input_give_up}; /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input download || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_download_observe_wait} ]; do if download=$(/bin/td-login exec-primary -- /bin/td-jail --probe-firefox-download); then /bin/td-util printf \"%s\\n\" \"$download\" && break; fi; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_download_observe_wait} ] || {firefox_input_give_up}; portal_done=$(/bin/rg -c \"^{portal_file_chooser_completed} .* response=0$\" {portal_service_log} 2>/dev/null || :); [ -n \"$portal_done\" ] || portal_done=0; /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input file-chooser || {firefox_input_give_up}; /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input file-chooser-focus || {firefox_input_give_up}; n=0; while [ \"$n\" -lt {firefox_file_chooser_wait} ]; do portal_now=$(/bin/rg -c \"^{portal_file_chooser_completed} .* response=0$\" {portal_service_log} 2>/dev/null || :); [ -n \"$portal_now\" ] || portal_now=0; [ \"$portal_now\" -gt \"$portal_done\" ] && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_file_chooser_wait} ] || {firefox_input_give_up}; /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-input file-chooser-result || {firefox_input_give_up}; /bin/rm -f {firefox_input_completion_tmp_path} && /bin/td-util printf \"%s\\n\" {firefox_input_completion} > {firefox_input_completion_tmp_path} && /bin/td-util chmod 0644 {firefox_input_completion_tmp_path} && /bin/mv {firefox_input_completion_tmp_path} {firefox_input_completion_path} && exit 0; {firefox_input_give_up}'\n\
         after=terminal-authority-evidence\n\
         requires=terminal-authority-evidence\n\
         restart=never\n\
         \n\
         # The staged input marker is private coordination, not success. Only\n\
         # this unit publishes the completion the greeter accepts, after the\n\
         # same Firefox process, D-Bus connections and Wayland connection survive\n\
         # complete navigation soak. On the separate audit variant, a root-only\n\
         # helper then queues the audit end barrier and the bounded retry waits\n\
         # until kauditd has printed it.\n\
         [firefox-soak]\n\
         type=daemon\n\
         exec=/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {firefox_input_cmdline_token} \"*) :;; *) exit 0;; esac; n=0; while [ \"$n\" -lt {firefox_input_pre_soak_wait} ]; do input=$(/bin/td-util cat {firefox_input_completion_path} 2>/dev/null); [ \"$input\" = {firefox_input_stages_completion} ] && break; n=$((n+1)); /bin/td-util sleep 1; done; [ \"$n\" -lt {firefox_input_pre_soak_wait} ] || exit 1; process_before=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-process-token {firefox_name} --marionette) || exit 1; set -- $process_before; [ \"$#\" = 5 ] || exit 1; case \"$4\" in pid=*) firefox_pid=${{4#pid=}};; *) exit 1;; esac; case \"$firefox_pid\" in \"\"|*[!0-9]*|0) exit 1;; esac; bus_before=$(/bin/td-login exec-primary -- /bin/td-busd application {bus_socket} {firefox_name}) || exit 1; wayland_before=$(/bin/td-login exec-primary -- /bin/td-compositor probe-application {firefox_window_ready_socket} {firefox_app_id} {firefox_content_rgb_a} {firefox_content_rgb_b}) || exit 1; soak=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-soak) || exit 1; [ \"$soak\" = \"{firefox_soak_marker}\" ] || exit 1; process_after=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-process-token {firefox_name} --marionette) || exit 1; [ \"$process_after\" = \"$process_before\" ] || exit 1; bus_after=$(/bin/td-login exec-primary -- /bin/td-busd application {bus_socket} {firefox_name}) || exit 1; [ \"$bus_after\" = \"$bus_before\" ] || exit 1; wayland_after=$(/bin/td-login exec-primary -- /bin/td-compositor probe-application {firefox_window_ready_socket} {firefox_app_id} {firefox_content_rgb_a} {firefox_content_rgb_b}) || exit 1; [ \"$wayland_after\" = \"$wayland_before\" ] || exit 1; seccomp=; case \" $(/bin/cat /proc/cmdline) \" in *\" {firefox_audit_cmdline_token} \"*) {seccomp_probe} --audit-marker end || exit 1; n=0; /bin/rm -f {firefox_seccomp_audit_error_path} || exit 1; while [ \"$n\" -lt {firefox_seccomp_audit_wait} ]; do if seccomp=$(/bin/dmesg | /bin/td-jail --probe-firefox-seccomp-audit \"$firefox_pid\" 2>{firefox_seccomp_audit_error_path}); then break; fi; n=$((n+1)); /bin/td-util sleep 1; done; if [ \"$n\" -ge {firefox_seccomp_audit_wait} ]; then /bin/td-util cat {firefox_seccomp_audit_error_path} >&2; exit 1; fi; /bin/rm -f {firefox_seccomp_audit_error_path} || exit 1; [ \"$seccomp\" = \"{firefox_seccomp_audit_marker}\" ] || exit 1;; *) :;; esac; /bin/td-util printf \"%s\\n\" \"$soak\"; [ -z \"$seccomp\" ] || /bin/td-util printf \"%s\\n\" \"$seccomp\"; /bin/rm -f {firefox_input_completion_tmp_path} && /bin/td-util printf \"%s\\n\" {firefox_input_final_completion} > {firefox_input_completion_tmp_path} && /bin/td-util chmod 0644 {firefox_input_completion_tmp_path} && /bin/mv {firefox_input_completion_tmp_path} {firefox_input_completion_path} && exit 0'\n\
         after=firefox-input\n\
         restart=never\n\
         \n\
         [bootsuccess]\n\
         type=oneshot\n\
         exec=/etc/bootsuccess\n\
         # Keep the process-heavy runtime probe farm out of the profiler's first\n\
         # bounded capture. This is ordering only: profiler evidence cannot decide\n\
         # whether a deployment is healthy, and a failed evidence unit still settles.\n\
         after={sysinit},busd,wayland,terminal,seat-access-evidence,profiler-evidence,sshd,zram\n\
         requires=terminal,seat-access-evidence,hostname,zram\n\
         timeout={bootsuccess}\n\
         \n\
         [bootfail]\n\
         type=oneshot\n\
         exec=/etc/bootfail\n\
         after={sysinit}\n\
         timeout={bootfail}\n\
         \n\
         # td-sshd binds all interfaces on port 22 as root, then puts the\n\
         # network-facing pre-auth process behind its dedicated locked uid,\n\
         # chroot, and seccomp filter. The rendered config names only the\n\
         # per-machine Ed25519 host key, so a missing identity is fail-closed.\n\
         [td-admin]\n\
         type=daemon\n\
         exec=/bin/td-admin serve\n\
         after={sysinit}\n\
         restart=always\n\
         stop=leaf\n\
         log=/var/log/svc/td-admin.log\n\
         \n\
         [sshd]\n\
         type=daemon\n\
         exec=/bin/td-sshd -f {SSHD_CONFIG}\n\
         after={sysinit}\n\
         ready=/bin/td-netd reach 127.0.0.1 22\n\
         restart=always\n\
         # sshd is the one shipped service that talks to the network, so its\n\
         # output is what a failed login has to be reconstructed from. Rotated\n\
         # by td-svc, because /var is a persistent volume this could fill.\n\
         log=/var/log/svc/sshd.log\n\
         # ...and COPIED to the console, because before capture existed sshd\n\
         # inherited td-svc's stderr and its failures reached the serial line.\n\
         # The boot oracle prints \"Last serial output\" when sshd's marker is\n\
         # missing; capturing alone would take sshd's reason out of exactly the\n\
         # text that gets printed when sshd is why the boot failed.\n\
         console=yes\n\
         # A stop, restart or shutdown kills its whole leaf and waits for it to\n\
         # empty, so td-sshd's sessions, which start sessions of their own and so\n\
         # leave sshd's process group, end with it. A listener crash restarts in\n\
         # place and keeps them (td-svc/DESIGN.md §4, `stop=leaf`).\n\
         stop=leaf\n\
         \n\
         # The auto-login greeter. tty= hands it /dev/ttyS0 and, per td-svc/DESIGN.md,\n\
         # exempts it from process_group(0) so getty's setsid() succeeds — grouping it\n\
         # would yield a console with no controlling terminal on every boot.\n\
         [greeter]\n\
         type=daemon\n\
         exec=/etc/tty-session\n\
         after={sysinit}\n\
         tty=ttyS0\n\
         restart=always\n",
        hostname = svc_timeouts::HOSTNAME,
        firstboot = svc_timeouts::FIRSTBOOT,
        rootcheck = svc_timeouts::ROOTCHECK,
        seat = svc_timeouts::SEAT,
        netup = svc_timeouts::NETUP,
        bootsuccess = svc_timeouts::BOOTSUCCESS,
        bootfail = svc_timeouts::BOOTFAIL,
        ui_uid = UI_UID,
        broker_user = BROKER_USER,
        compositor_uid = COMPOSITOR_RESERVED_UID,
        compositor_user = COMPOSITOR_USER,
        wayland_socket = WAYLAND_SOCKET,
        audio_uid = AUDIO_UID,
        audio_gid = AUDIO_GID,
        audio_user = AUDIO_USER,
        audio_socket = td_engine::permissions::TD_AUDIO_SOCKET_PATH,
        portal_settings = TD_PORTAL_SETTINGS_PATH,
        portal_runtime_marker = TD_PORTAL_RUNTIME_MARKER,
        portal_request_runtime_marker = TD_PORTAL_REQUEST_RUNTIME_MARKER,
        portal_unavailable_runtime_marker = TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER,
        portal_wayland_socket = PORTAL_WAYLAND_SOCKET,
        control_socket = CONTROL_SOCKET,
        portal_service_log = PORTAL_SERVICE_LOG,
        portal_file_chooser_completed = PORTAL_FILE_CHOOSER_COMPLETED,
        ui_gid = UI_GID,
        profiler_uid = PROFILER_UID,
        profiler_read_gid = PROFILER_READ_GID,
        profiler_capture_secs = PROFILER_CAPTURE_SECS,
        profiler_capture_root = PROFILER_CAPTURE_ROOT,
        profiler_evidence_timeout_secs = PROFILER_EVIDENCE_TIMEOUT_SECS,
        profiler_attribution_evidence_timeout_secs =
            PROFILER_ATTRIBUTION_EVIDENCE_TIMEOUT_SECS,
        profiler_evidence_service_timeout_secs = PROFILER_EVIDENCE_SERVICE_TIMEOUT_SECS,
        profiler_attribution_cmdline_token = AUTOTEST_CMDLINE_TOKEN,
        autotest_cmdline_token = AUTOTEST_CMDLINE_TOKEN,
        nettest_cmdline_token = NETTEST_CMDLINE_TOKEN,
        firefox_tls_setup_timeout = svc_timeouts::FIREFOX_TLS_SETUP,
        firefox_name = FIREFOX_NAME,
        firefox_app_id = FIREFOX_APP_ID,
        firefox_content_rgb_a = FIREFOX_CONTENT_RGB_A,
        firefox_content_rgb_b = FIREFOX_CONTENT_RGB_B,
        firefox_autotest_host_root = FIREFOX_AUTOTEST_HOST_ROOT,
        firefox_autotest_profile = FIREFOX_AUTOTEST_PROFILE,
        firefox_tls_url = FIREFOX_TLS_URL,
        firefox_window_ready_socket = FIREFOX_WINDOW_READY_SOCKET,
        firefox_marker = TD_FIREFOX_BOOT_MARKER,
        mail_name = TD_MAIL_NAME,
        news_name = TD_NEWS_NAME,
        mail_program = entry_program(TD_MAIL_ENTRY),
        news_program = entry_program(TD_NEWS_ENTRY),
        web_name = TD_WEB_NAME,
        web_program = entry_program(TD_WEB_ENTRY),
        mail_uid = MAIL_UID,
        news_uid = NEWS_UID,
        web_uid = WEB_UID,
        pdf_name = TD_PDF_NAME,
        pdf_program = entry_program(TD_PDF_ENTRY),
        pdf_uid = PDF_UID,
        window_record = WINDOW_RECORD,
        focused_record = FOCUSED_WINDOW_RECORD,
        live_cmdline_token = td_boot_protocol::LIVE_CMDLINE_TOKEN,
        setup_app_id = SETUP_APP_ID,
        setup_intake = SETUP_INTAKE_SOCKET,
        installer_user = INSTALLER_USER,
        setup_marker = TD_SETUP_LIVE_MARKER,
        setup_min_height = SETUP_MIN_HEIGHT,
        setup_min_width = SETUP_MIN_WIDTH,
        setup_ready_timeout = SETUP_READY_TIMEOUT_SECS,
        live_medium = LIVE_MEDIUM,
        applications_on_demand = APPLICATIONS_ON_DEMAND,
        application_fetch = svc_timeouts::APPLICATION_FETCH,
        mail_marker = TD_MAIL_BOOT_MARKER,
        news_marker = TD_NEWS_BOOT_MARKER,
        web_marker = TD_WEB_BOOT_MARKER,
        pdf_marker = TD_PDF_BOOT_MARKER,
        pdf_card_marker = TD_PDF_CARD_READY_MARKER,
        pdf_opened_marker = TD_PDF_OPENED_MARKER,
        pdf_open_token = PDF_OPEN_CMDLINE_TOKEN,
        pdf_open_file = PDF_OPEN_FILE,
        pdf_open_document = QuotedLines(PDF_OPEN_DOCUMENT),
        pdf_card_attempts = PDF_CARD_ATTEMPTS,
        pdf_open_attempts = PDF_OPEN_ATTEMPTS,
        pdf_open_evidence = svc_timeouts::PDF_OPEN_EVIDENCE,
        vgem_dmabuf_token = VGEM_DMABUF_CMDLINE_TOKEN,
        dmabuf_probe = DMABUF_PROBE_PATH,
        dmabuf_evidence = svc_timeouts::DMABUF_EVIDENCE,
        web_link_marker = TD_WEB_LINK_MARKER,
        web_link = TD_WEB_LINK_TARGET,
        web_link_attempts = WEB_LINK_ATTEMPTS,
        web_link_open_attempts = WEB_LINK_OPEN_ATTEMPTS,
        web_link_evidence = svc_timeouts::WEB_LINK_EVIDENCE,
        fetch_marker = TD_FETCH_BOOT_MARKER,
        application_settle = APPLICATION_SETTLE_SECS,
        application_workspace = TERMINAL_APPLICATION_WORKSPACE,
        application_evidence = svc_timeouts::APPLICATION_EVIDENCE,
        application_place = svc_timeouts::APPLICATION_PLACE,
        software_evidence = svc_timeouts::SOFTWARE_EVIDENCE,
        software_evidence_wait = SOFTWARE_EVIDENCE_WAIT_SECS,
        software_marker = TD_SOFTWARE_INSTALL_MARKER,
        grant_request = svc_timeouts::GRANT_REQUEST,
        grant_request_attempts = GRANT_REQUEST_ATTEMPTS,
        grant_evidence = svc_timeouts::GRANT_EVIDENCE,
        grant_directory = GRANT_EVIDENCE_DIRECTORY,
        firefox_grant_views = FIREFOX_GRANT_VIEWS,
        grant_marker = TD_GRANT_REQUEST_MARKER,
        sandbox_default = svc_timeouts::SANDBOX_DEFAULT,
        sandbox_evidence = svc_timeouts::SANDBOX_EVIDENCE,
        sandbox_marker = TD_SANDBOX_ACCOUNT_MARKER,
        firefox_runtime = FIREFOX_RUNTIME,
        firefox_deploys = FIREFOX_DEPLOYS,
        placed_marker = TD_APPLICATIONS_PLACED_MARKER,
        firefox_content_marker = TD_FIREFOX_CONTENT_MARKER,
        firefox_support_marker = TD_FIREFOX_SUPPORT_MARKER,
        firefox_network_marker = FIREFOX_NETWORK_RUNTIME_MARKER,
        firefox_evidence = FIREFOX_EVIDENCE,
        firefox_evidence_path = FIREFOX_EVIDENCE_PATH,
        firefox_evidence_tmp_path = FIREFOX_EVIDENCE_TMP_PATH,
        firefox_completion = FIREFOX_COMPLETION,
        firefox_completion_path = FIREFOX_COMPLETION_PATH,
        firefox_completion_tmp_path = FIREFOX_COMPLETION_TMP_PATH,
        firefox_ready_timeout = FIREFOX_READY_TIMEOUT_SECS,
        firefox_evidence_wait = FIREFOX_EVIDENCE_WAIT_ITERATIONS,
        firefox_input_evidence_wait = FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS,
        firefox_support_attempts = FIREFOX_SUPPORT_ATTEMPTS,
        firefox_input_cmdline_token = FIREFOX_INPUT_CMDLINE_TOKEN,
        firefox_input_give_up = firefox_input_give_up(),
        firefox_audit_cmdline_token = FIREFOX_AUDIT_CMDLINE_TOKEN,
        firefox_input_wait = FIREFOX_INPUT_ATTEMPTS,
        firefox_download_name = FIREFOX_DOWNLOAD_NAME,
        firefox_download_observe_wait = FIREFOX_DOWNLOAD_OBSERVE_ATTEMPTS,
        firefox_file_chooser_wait = FIREFOX_FILE_CHOOSER_TIMEOUT_SECS,
        firefox_input_completion = FIREFOX_INPUT_STAGES_COMPLETION,
        firefox_input_final_completion = FIREFOX_INPUT_COMPLETION,
        firefox_input_completion_path = FIREFOX_INPUT_COMPLETION_PATH,
        firefox_input_completion_tmp_path = FIREFOX_INPUT_COMPLETION_TMP_PATH,
        firefox_input_stages_completion = FIREFOX_INPUT_STAGES_COMPLETION,
        firefox_input_pre_soak_wait = FIREFOX_INPUT_PRE_SOAK_WAIT_ITERATIONS,
        firefox_soak_marker = TD_FIREFOX_SOAK_MARKER,
        firefox_seccomp_audit_marker = TD_FIREFOX_SECCOMP_AUDIT_MARKER,
        firefox_seccomp_audit_error_path = FIREFOX_SECCOMP_AUDIT_ERROR_PATH,
        firefox_seccomp_audit_wait = FIREFOX_SECCOMP_AUDIT_WAIT_ITERATIONS,
        seccomp_probe = FIREFOX_SECCOMP_PROBE_PATH,
        bus_socket = SESSION_BUS_SOCKET,
    )
}

/// The vendors' microcode, at the head of the deployment initramfs. The kernel's
/// early loader reads these from the uncompressed archive before unpacking it,
/// and hands the CPU a pointer into it, which Intel's SDM asks be 16-byte aligned
/// and newc aligns only to 4. Being first fixes the offset, whatever size td's
/// binaries are: `/lib` is here for its length as well as its use, and a test
/// holds the sum.
fn microcode_spec() -> String {
    let dir = super::cpu_microcode::DIR;
    let mut spec = format!(
        "dir /lib 0755 0 0\ndir /kernel 0755 0 0\ndir /kernel/x86 0755 0 0\ndir /{dir} 0755 0 0\n"
    );
    for file in super::cpu_microcode::FILES {
        spec.push_str(&format!(
            "file /{dir}/{file} {{in:cpu-microcode}}/{dir}/{file} 0444 0 0\n"
        ));
    }
    spec
}

/// The deployment initramfs: microcode first, device firmware on a desktop.
fn deployment_spec(sys: &SystemDef) -> String {
    let mut spec = microcode_spec();
    spec.push_str(&build_initramfs_spec("deployment-init", Phase::Deployment));
    if sys.desktop() {
        spec.push_str(&device_firmware_spec());
    }
    spec
}

/// Device firmware for the deployment initramfs, where the loader finds it when
/// a driver built into the kernel probes. The selector's initramfs has none, so
/// a selector never starts the GPU or Wi-Fi it hands over to its deployment.
fn device_firmware_spec() -> String {
    let mut spec = String::from("dir /lib/firmware 0755 0 0\n");
    for dir in super::device_firmware::directories() {
        spec.push_str(&format!("dir /lib/firmware/{dir} 0755 0 0\n"));
    }
    for (_, name) in super::device_firmware::FIRMWARE {
        spec.push_str(&format!(
            "file /lib/firmware/{name} {{in:device-firmware}}/{dir}/{name} 0444 0 0\n",
            dir = super::device_firmware::DIR
        ));
    }
    spec
}

/// The firmware/direct-boot initramfs always selects through td-boot and kexecs
/// the verified deployment. It has no selected-deployment branch, so an external
/// kernel command line cannot bypass current/previous selection.
///
/// The live branch is chosen by a file only install media provisioning appends
/// (td-install/MEDIA.md "Live boot"), never by the command line: td-boot
/// refuses the live tokens in any base line.
fn build_selector_init() -> String {
    format!(
        "#!/bin/td-boot initramfs\n\
         set -e\n\
         set -f\n\
         if /bin/td-util test -e /{marker}; then\n\
           exec /bin/td-boot live-boot /media \"$(/bin/td-util cat /proc/cmdline)\"\n\
         fi\n\
         exec /bin/td-boot on-volume boot /volume \"$(/bin/td-util cat /proc/cmdline)\"\n",
        marker = td_boot_protocol::LIVE_MEDIA_MARKER_PATH,
    )
}

#[cfg(test)]
pub(super) fn deployment_init_fixture() -> String {
    build_deployment_init(&SYSTEM)
}

/// Stage-1 init's login-directory step (td-login/TOKEN-LOGIN.md, "The login
/// record"), on every boot, the live medium's included, once `@var` is
/// mounted and right before the SSH policy is rendered. A refusal is its one
/// console line and no more: `|| :` keeps `set -e` from failing the boot.
const LOGIN_DIRECTORY_STEP: &str = "/bin/td-firstboot ensure-login-directory /sysroot || :";

/// Stage-1 init's build-identity step (td-install/DESIGN.md, "Installed startup
/// menu"): an assembled deployment's commit reaches `/etc/os-release` by a
/// read-only bind, the `/etc` file itself staying the recipe's. It needs `/run`
/// mounted. A refusal is its one console line, since a label must not cost a
/// boot; only a bind td-boot could neither make read-only nor take away fails
/// `/etc/rootcheck`.
const OS_RELEASE_STEP: &str = "/bin/td-boot os-release /sysroot || :";

/// The deployment init's admission step (td-install/ENCRYPTION.md "Verified
/// account handoff"), right after the system's `/run` tmpfs is mounted:
/// `td-boot admit` moves a protected release's record there from the
/// initramfs root and removes the member. Its failure writes nothing and is
/// no refusal, so `|| :` keeps `set -e` from failing the boot.
const ADMIT_STEP: &str = "/bin/td-boot admit /sysroot/run || :";

/// The deployment init's SSH policy render. A server's also names the
/// primary's root-owned provisioned keys (td-svc/DESIGN.md §10, "Profiles").
fn sshd_render_step(sys: &SystemDef) -> &'static str {
    if sys.desktop() {
        "/bin/td-firstboot render-primary-sshd /sysroot || exit 1"
    } else {
        "/bin/td-firstboot render-primary-sshd --provisioned-keys /sysroot || exit 1"
    }
}

/// The selected deployment initramfs requires exactly one td.deployment handoff,
/// validates that manifest and root payload, and enters the immutable root.
fn build_deployment_init(sys: &SystemDef) -> String {
    // The loop node is created at RUNTIME, not by a `nod` line in the cpio: /dev is
    // devtmpfs from the first line below, which shadows whatever the cpio put at
    // /dev/loop0. So it has to be made in the devtmpfs, after the mount — and it
    // has to be made at all, because the kernel only populates loop0 there when the
    // loop driver registered it, which is a config away from not happening.
    //
    // The selected UUID names one Btrfs filesystem. The top-level vfsmount stays read-only,
    // while the shared Btrfs superblock becomes writable for the @var mount. The
    // mount flag prevents accidental writes, not a privileged remount by root.
    // The verified loop keeps root.erofs open, so the top-level mount cannot be
    // unmounted; move it below the new root's volatile /run instead.
    let mut init = "#!/bin/td-boot initramfs\n\
     set -e\n\
     set -f\n\
     autotest=\n\
     deployment=\n\
     deployment_seen=\n\
     feed=\n\
     feed_seen=\n\
     live=\n\
     volume=\n\
     for word in $(/bin/td-util cat /proc/cmdline); do\n\
       case \"$word\" in\n\
         td.deployment=*) \
           /bin/td-util test -z \"$deployment_seen\" || { echo 'td-init: duplicate td.deployment handoff' >&2; exit 1; }; \
           deployment_seen=1; deployment=${word#td.deployment=} ;;\n\
         td.live=1) live=1 ;;\n\
         td.volume=*) volume=${word#td.volume=} ;;\n\
         td.autotest=1) autotest=1 ;;\n\
         td.feed=*) \
           /bin/td-util test -z \"$feed_seen\" || { echo 'td-init: duplicate td.feed endpoint' >&2; exit 1; }; \
           feed_seen=1; feed=${word#td.feed=} ;;\n\
       esac\n\
     done\n\
     /bin/td-util test -n \"$deployment\" || { echo 'td-init: missing td.deployment handoff' >&2; exit 1; }\n\
     if ! /bin/td-util test -b /dev/loop0; then /bin/mknod /dev/loop0 b 7 0; fi\n"
        .to_string();
    // A live boot (td-install/MEDIA.md "Live boot") binds the root image on the
    // install medium and formats a volatile volume on brd's /dev/ram0 under the
    // selector's fresh UUID; `on-volume mount-root` then finds it exactly as it
    // finds an installed volume, and nothing after this differs. td-boot
    // re-parses td.volume= strictly; the shell copy only names it to mkfs.
    init.push_str(&format!(
        "if /bin/td-util test -n \"$live\"; then\n\
           /bin/td-util test -n \"$volume\" || {{ echo 'td-init: live boot without a td.volume handoff' >&2; exit 1; }}\n\
           /bin/td-boot live-root /media \"$deployment\" /dev/loop0\n\
           /bin/td-boot live-seed /media \"$deployment\" /live-seed\n\
           /bin/{mkfs} --quiet --uuid \"$volume\" --label {label} --rootdir /live-seed \
         --subvol rw:{subvol} /dev/ram0\n\
           /bin/td-boot on-volume mount-root /volume\n\
         else\n\
           /bin/td-boot on-volume mount-root /volume\n\
           /bin/td-boot root-loop /volume \"$deployment\" /dev/loop0\n\
         fi\n",
        mkfs = td_boot_protocol::MKFS_BTRFS,
        label = td_boot_protocol::VOLUME_LABEL,
        subvol = td_boot_protocol::VOLUME_SUBVOL,
    ));
    init.push_str(&format!(
        "/bin/mount -t erofs -o ro /dev/loop0 /sysroot\n\
     /bin/td-boot on-volume mount-var /sysroot/var\n\
     /bin/td-util printf '%s\\n' 2 > /proc/sys/kernel/perf_event_paranoid\n\
     /bin/td-util test \"$(/bin/td-util cat /proc/sys/kernel/perf_event_paranoid)\" = 2 || {{ echo 'td-init: kernel.perf_event_paranoid did not realize the pinned value 2' >&2; exit 1; }}\n\
     /bin/mount -t tmpfs -o mode=0755 tmpfs /sysroot/run\n\
     {ADMIT_STEP}\n\
     /bin/umount /sys\n\
     /bin/td-util printf '%s\\n' \"$deployment\" > /sysroot/run/td-deployment\n\
     /bin/td-util chmod 0600 /sysroot/run/td-deployment\n\
     {OS_RELEASE_STEP}\n\
     if /bin/td-util test -n \"$feed\" && /bin/td-util test -n \"$autotest\"; then\n\
       /bin/td-util printf '%s' \"$feed\" > /sysroot{BOOT_FEED}\n\
       /bin/td-util chmod 0644 /sysroot{BOOT_FEED}\n\
     fi\n\
     if /bin/td-util test -z \"$autotest\" || /bin/td-util test -n \"$live\"; then\n\
       /bin/td-util printf 'on-demand\\n' > /sysroot{APPLICATIONS_ON_DEMAND}\n\
       /bin/td-util chmod 0644 /sysroot{APPLICATIONS_ON_DEMAND}\n\
     fi\n\
     /bin/td-util mkdir -p /sysroot/run/td-volume\n\
     /bin/mount -o move /volume /sysroot/run/td-volume\n\
     if /bin/td-util test -n \"$live\"; then\n\
       /bin/td-util mkdir -p /sysroot/run/td-media\n\
       /bin/mount -o move /media /sysroot/run/td-media\n\
     fi\n\
     /bin/mount -t tmpfs -o mode=1777 tmpfs /sysroot/tmp\n\
     /bin/td-util mkdir -p /sysroot/var/log /sysroot/var/home",
    ));
    for user in sys.users {
        if gets_generic_persistent_home_setup(user) && user.uid != UI_UID {
            init.push_str(&format!(" /sysroot/var{}", user.home));
        }
    }
    init.push_str(
        "\n/bin/td-util chown 0:0 /sysroot/var /sysroot/var/home\n\
         /bin/td-util chmod 0755 /sysroot/var /sysroot/var/home\n",
    );
    init.push_str(&format!(
        "/bin/td-util mkdir -p /sysroot/var/lib/td-profiler/captures\n\
         /bin/td-util chown 0:0 /sysroot/var/lib /sysroot/var/lib/td-profiler\n\
         /bin/td-util chmod 0755 /sysroot/var/lib /sysroot/var/lib/td-profiler\n\
         /bin/td-util chown {PROFILER_UID}:{PROFILER_READ_GID} /sysroot/var/lib/td-profiler/captures\n\
         /bin/td-util chmod 2750 /sysroot/var/lib/td-profiler/captures\n\
         if /bin/td-util test -e /sysroot/var/lib/td-test/td-jail-seccomp-probe; then\n\
         /bin/td-util test -f /sysroot/var/lib/td-test/td-jail-seccomp-probe\n\
         /bin/td-util chown 0:0 /sysroot/var/lib /sysroot/var/lib/td-test \
         /sysroot/var/lib/td-test/td-jail-seccomp-probe\n\
         /bin/td-util chmod 0755 /sysroot/var/lib /sysroot/var/lib/td-test\n\
         /bin/td-util chmod 0555 /sysroot/var/lib/td-test/td-jail-seccomp-probe\n\
         fi\n\
         if /bin/td-util test -e /sysroot{DMABUF_PROBE_PATH}; then\n\
         /bin/td-util test -f /sysroot{DMABUF_PROBE_PATH}\n\
         /bin/td-util chown 0:0 /sysroot/var/lib /sysroot/var/lib/td-test \
         /sysroot{DMABUF_PROBE_PATH}\n\
         /bin/td-util chmod 0755 /sysroot/var/lib /sysroot/var/lib/td-test\n\
         /bin/td-util chmod 0555 /sysroot{DMABUF_PROBE_PATH}\n\
         fi\n\
         if /bin/td-util test -e /sysroot{QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY}; then\n\
         /bin/td-util test -f /sysroot{QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY}\n\
         /bin/td-util test -f /sysroot{SSHD_AUTHORIZED_KEYS_STATE}\n\
         /bin/td-util chown 0:0 /sysroot/var/lib /sysroot/var/lib/td-test \
         /sysroot{QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} /sysroot/var/lib/td \
         /sysroot/var/lib/td/ssh /sysroot{SSHD_AUTHORIZED_KEYS_STATE}\n\
         /bin/td-util chmod 0755 /sysroot/var/lib /sysroot/var/lib/td-test \
         /sysroot/var/lib/td\n\
         /bin/td-util chmod 0700 /sysroot/var/lib/td/ssh\n\
         /bin/td-util chmod 0600 /sysroot{QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} \
         /sysroot{SSHD_AUTHORIZED_KEYS_STATE}\n\
         fi\n"
    ));
    init.push_str(&format!(
        "primary_home=$(/bin/td-firstboot prepare-primary-profile /sysroot) || exit 1\n\
         {LOGIN_DIRECTORY_STEP}\n\
         {}\n",
        sshd_render_step(sys)
    ));
    if sys.desktop() {
        init.push_str(&format!(
            "downloads=\"$primary_home/Downloads\"\n\
         if /bin/td-util readlink \"/sysroot$downloads\" >/dev/null 2>&1; then\n\
           echo 'td-init: Firefox Downloads source is a symlink; grant disabled' >&2\n\
         elif /bin/td-util test -e \"/sysroot$downloads\" && ! /bin/td-util test -d \"/sysroot$downloads\"; then\n\
           echo 'td-init: Firefox Downloads source is not a directory; grant disabled' >&2\n\
         elif /bin/td-util mkdir -p \"/sysroot$downloads\"; then\n\
           /bin/td-util chown {UI_UID}:{UI_GID} \"/sysroot$downloads\"\n\
           /bin/td-util chmod 0700 \"/sysroot$downloads\"\n\
         else\n\
           echo 'td-init: cannot prepare Firefox Downloads source; grant disabled' >&2\n\
         fi\n"
        ));
    }
    init.push_str(
        "/bin/sh -c 'umask 077; /bin/td-util mkdir -p /sysroot/var/root'\n\
         /bin/td-util rm -rf /sysroot/var/run\n\
         /bin/td-util ln -s /run /sysroot/var/run\n\
         /bin/td-util chown 0:0 /sysroot/var/log /sysroot/var/root\n\
         /bin/td-util chmod 0755 /sysroot/var/log\n\
         /bin/td-util chmod 0700 /sysroot/var/root\n",
    );
    // Each persistent home is its user's from the moment it exists: td-firstboot
    // provisions the applications' configuration into it at sysinit,
    // before rootcheck, and refuses a home the user does not own.
    for user in sys.users {
        if gets_generic_persistent_home_setup(user) && user.uid != UI_UID {
            init.push_str(&format!(
                "/bin/td-util chown {}:{} /sysroot/var{}\n\
                 /bin/td-util chmod 0700 /sysroot/var{}\n",
                user.uid, user.gid, user.home, user.home
            ));
        }
    }
    // Child Stdio::null and shell redirections still need the real /dev/null.
    // /proc stays: switch_root reads its mount table to know the old root may be
    // freed, moves it across and reaches the old root through it. Without it the
    // whole initramfs stays in memory until the machine stops.
    init.push_str("/bin/umount /dev\nexec /bin/switch_root /sysroot /init\n");
    init
}

/// The ttyS0 session wrapper, run by init AS ROOT (inittab `respawn`). It runs the
/// normal getty -> autologin -> `td-login login-primary` flow, then, when that session
/// ENDS — the greeter user types `exit` / Ctrl-D — tears the system down and resets
/// the machine so the VM stops. The auto-login user is UNPRIVILEGED and cannot shut
/// the system down itself; this wrapper runs as root (init's child), so it does it on
/// the user's behalf, making `exit` a clean way out of the VM. Under qemu's
/// `-no-reboot`, the resulting reset makes qemu exit 0.
///
/// It ASKS td-svc rather than tearing the system down itself. The supervisor owns the
/// ordered teardown (stop every unit in reverse dependency order, run `/etc/shutdown`,
/// then exec the power applet); this wrapper is only the decision point, and one word
/// on td-svc's control socket is the whole of that decision. It used to inline
/// `{ /etc/shutdown; exec /bin/reboot; }`, which reset the machine with services still
/// running — fine when nothing was supervised, wrong now that something is.
///
/// The reboot is gated on `getty` SUCCEEDING (`&&`): getty sets up the tty and execs the
/// login chain, returning the user shell's exit status, so a normal `exit`/Ctrl-D returns
/// 0 -> power off. But if getty/login FAILS to start a session at all (e.g. it cannot open
/// ttyS0), getty returns non-zero, the `&&` short-circuits, and the wrapper exits non-zero
/// so init RESPAWNS it — a visible retry loop — rather than firing `reboot` and letting
/// `-no-reboot` mask a broken greeter as a clean exit-0 shutdown (re #541, Codex review).
/// Keeping the `&&` keeps "the greeter never started" and "the user logged out"
/// distinguishable, which is the only thing that makes a retry loop possible.
///
/// `>/dev/console` is for td-svc's OWN diagnostics — a refused or unreachable socket must
/// be visible. By the time this runs the greeter shell (SESSION LEADER of getty's ttyS0
/// session) has exited, so the kernel has vhangup'd that terminal and writes through the
/// inherited descriptor return EIO. Under busybox init the same script needed no redirect;
/// verified by observing exactly that failure — reboot with no output at all — before
/// adding it. The teardown's own output no longer rides this descriptor: td-svc opens the
/// console itself for `/etc/shutdown` (supervise.rs `run_teardown`), so the marker the boot
/// oracle latches survives even if this client is gone by then.
fn build_tty_session() -> String {
    "#!/bin/sh\n\
     /bin/getty -L -n -l /etc/autologin 115200 ttyS0 vt100 && exec /bin/td-svc reboot >/dev/console 2>&1\n"
        .into()
}

fn build_shutdown(sys: &SystemDef) -> String {
    if !sys.desktop() {
        // No application or portal files to release.
        return format!(
            "#!/bin/sh\n\
             ok=1\n\
             /bin/td-init sync || {{ echo 'td-shutdown: sync failed' >&2; ok=0; }}\n\
             /bin/umount /var || {{ echo 'td-shutdown: umount /var failed' >&2; ok=0; }}\n\
             /bin/umount -a -r --exclude /run || {{ echo 'td-shutdown: final unmount failed' >&2; ok=0; }}\n\
             /bin/td-util test \"$ok\" = 1 && echo {SYSTEM_SHUTDOWN_MARKER}\n"
        );
    }
    // Run by td-svc once every service is down, immediately before it hands off to the
    // power applet. Keep this a strict tripwire, but attempt every safety step after
    // any failure.
    //
    // `--exclude /run` is load-bearing, not tidiness. td-svc records a shutdown in
    // flight at /run/td-svc/shutdown BEFORE it stops anything (DESIGN.md I6), and PID 1
    // respawns td-svc unconditionally — so a supervisor that dies while this script is
    // running has to find that marker and resume to the power applet. `umount -a` would
    // take the /run tmpfs with it, and the replacement would instead see a clean start
    // and bring services up against filesystems this script has already released. The
    // exclusion is EXACT, so the moved btrfs at /run/td-volume is still released; /run
    // itself is tmpfs holding nothing that needs releasing.
    format!(
        "#!/bin/sh\n\
         ok=1\n\
         /bin/td-init sync || {{ echo 'td-shutdown: sync failed' >&2; ok=0; }}\n\
         /bin/td-authd release-grant-views || {{ echo 'td-shutdown: grant view release failed' >&2; ok=0; }}\n\
         /bin/td-authd release-portal-files || {{ echo 'td-shutdown: portal file release failed' >&2; ok=0; }}\n\
         /bin/td-authd release-portal-handoff || {{ echo 'td-shutdown: portal handoff release failed' >&2; ok=0; }}\n\
         /bin/umount /var || {{ echo 'td-shutdown: umount /var failed' >&2; ok=0; }}\n\
         /bin/umount -a -r --exclude /run || {{ echo 'td-shutdown: final unmount failed' >&2; ok=0; }}\n\
         /bin/td-util test \"$ok\" = 1 && echo {SYSTEM_SHUTDOWN_MARKER}\n"
    )
}

/// getty (-n -l) execs this with the tty already set up. The console's one
/// login is the primary selector, which td-login refuses while login keys are
/// enrolled or their state is unavailable (td-login/THREAT-MODEL.md#authentication-policy); a
/// forced `login -f NAME` is not refused there, so no image logs in by it, and
/// an autologin account that is not the primary one refuses the build.
fn build_autologin(sys: &SystemDef) -> Result<String, String> {
    if sys
        .users
        .iter()
        .any(|user| user.name == sys.autologin && user.uid == UI_UID)
    {
        Ok("#!/bin/sh\nexec /bin/td-login login-primary\n".into())
    } else {
        Err(format!(
            "autologin account {:?} is not the primary account (UID {UI_UID}); the console \
             logs in only through td-login login-primary",
            sys.autologin
        ))
    }
}

/// The boot self-check run once at sysinit AS ROOT on the REAL (post-switch_root) root
/// (re #550). It prints the diagnostic markers the headless oracle asserts: `/` and
/// `/etc` remain immutable, while the direct state and volatile mounts accept writes.
/// Each non-root user's `/var`-backed home is already its own: stage-1 init hands it
/// over when it creates it, because td-firstboot provisions into it before this runs.
fn build_rootcheck(sys: &SystemDef) -> String {
    let mut s = String::new();
    s.push_str("#!/bin/sh\nok=1\n");
    // td-sshd chroots its network-facing pre-auth process here before switching
    // to the dedicated locked account. Recreate the volatile directory on every
    // boot so it is empty, root-owned, and settled before the sshd unit starts.
    s.push_str(&format!(
        "/bin/rm -rf {SSHD_PRIVSEP_PATH}\n\
         /bin/mkdir {SSHD_PRIVSEP_PATH} || ok=0\n\
         /bin/chown 0:0 {SSHD_PRIVSEP_PATH} || ok=0\n\
         /bin/chmod 0755 {SSHD_PRIVSEP_PATH} || ok=0\n"
    ));
    // These probes WRITE rather than ask `test -w`: POSIX `-w` is access(2),
    // and a mode-bits answer would read root's own bit on 0755 `/var` and
    // report success for a system that had failed. Negative attempts run
    // in nested shells: a failed special-builtin redirection exits td-sh,
    // but the parent still needs to run the remaining checks.
    //
    // Root clears only the protected probe paths on both sides: a stale
    // root-owned file could otherwise mask a world-writable directory.
    // The child clears and writes its own HOME with dropped credentials;
    // its positive redirection can abort that child directly on failure.
    s.push_str(&format!(
        "/bin/td-util rm -f /var/.tdwr-probe /var/root/.tdwr-probe || ok=0\n\
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         '/bin/td-util test -d /var/root || exit 1; \
         /bin/sh -c \": > /var/.tdwr-probe\" 2>/dev/null && exit 1; \
         /bin/sh -c \": > /var/root/.tdwr-probe\" 2>/dev/null && exit 1; \
         /bin/td-util rm -f \"$HOME/.tdwr-probe\" || exit 1; \
         : > \"$HOME/.tdwr-probe\" || exit 1; \
         /bin/td-util rm -f \"$HOME/.tdwr-probe\"'; then \
         echo {SYSTEM_STATE_OWNER_MARKER}; else ok=0; fi\n\
         /bin/td-util rm -f /var/.tdwr-probe /var/root/.tdwr-probe || ok=0\n"
    ));
    // `/` is a read-only erofs mount (fields: <src> <mnt> <fstype> <opts> …; erofs is
    //     always mounted `ro`, so the options field begins `ro`).
    s.push_str(&format!(
        "if /bin/grep -Eq '^[^ ]+ / erofs ro[, ]' /proc/mounts; then echo {SYSTEM_ROOT_RO_MARKER}; else ok=0; fi\n"
    ));
    // Root runs this check, so a failed /etc write proves the filesystem rejects writes,
    // not merely that file modes deny an unprivileged process. Run the redirection in a
    // child shell: ash exits a non-interactive shell when a special builtin redirection
    // fails, instead of returning control to the parent `if`.
    s.push_str(&format!(
        "if /bin/sh -c ': > /etc/.tdwr' 2>/dev/null; then /bin/td-util rm -f /etc/.tdwr; ok=0; else echo {SYSTEM_ETC_RO_MARKER}; fi\n"
    ));
    // Read-only like the file it binds over, but for td-boot's unbind this would
    // fail a boot. The line names what an assembled deployment reports, for the
    // oracles that boot one. td has no /usr, which td-builder's guard
    // (builder/src/stage0.rs, HostFacts) relies on: on td it takes one for a
    // Flathub runtime's, so a root that grew one would refuse its own control
    // plane. shape_check refuses one in the composed tree too.
    s.push_str(
        "if /bin/sh -c ': >> /etc/os-release' 2>/dev/null; then \
         echo 'rootcheck: /etc/os-release accepts writes'; ok=0; fi\n\
         if [ -e /usr ] || [ -L /usr ]; then \
         echo 'rootcheck: /usr exists - td has none, and td-builder refuses a td system that has one'; ok=0; fi\n\
         if b=$(/bin/grep '^BUILD_ID=' /etc/os-release); then echo \"TD-OS-RELEASE $b\"; fi\n",
    );
    // State is the persistent Btrfs @var subvolume; only run/tmp are volatile.
    // Homes remain stable paths through immutable symlinks into /var.
    // The td-volume line needs `ro` as a whole comma-delimited option, not a substring:
    // `errors=remount-ro` and `rootcontext=…` both carry the letters. An awk field test
    // used to spell that; an ERE anchored on the space-delimited fields is equivalent
    // over procfs, which emits exactly six single-space-separated fields per line and
    // escapes any literal blank as `\040` (see `rootcheck_pins_the_td_volume_ere`).
    // ANY matching line satisfies it, exactly as the awk's `found=1` did — so a volume
    // mounted ro and later over-mounted rw still reads healthy here.
    s.push_str(
        "/bin/grep -Eq '^[^ ]+ /var btrfs ' /proc/mounts || ok=0\n\
         /bin/grep -Eq '^[^ ]+ /run/td-volume btrfs ([^ ]*,)?ro(,[^ ]*)?( |$)' \
         /proc/mounts || ok=0\n\
         for d in /run /tmp; do \
         /bin/grep -Eq \"^[^ ]+ $d tmpfs \" /proc/mounts || ok=0; \
         done\n",
    );
    s.push_str(
        "[ \"$(/bin/td-util readlink /home)\" = var/home ] || ok=0\n\
         [ \"$(/bin/td-util readlink /root)\" = var/root ] || ok=0\n\
         [ \"$(/bin/td-util readlink /var/run)\" = /run ] || ok=0\n",
    );
    // The pty instance sysinit mounted. Each option is checked because the mount
    // SUCCEEDS having ignored it: `mode=620,gid=5` is the tty convention (owner
    // read/write, tty group write -- how anything reaches a terminal it does not
    // own), and `ptmxmode=666` is the one whose absence stops td-term dead, an
    // instance ptmx being mode 0000 by default. `/dev/ptmx` must be the relative
    // symlink, which is the setup the kernel's devpts documentation describes;
    // `-c` beside it proves the node's TYPE, not its mode -- the node exists at
    // 0000 on a mount that dropped `ptmxmode`, which is the leg above's to catch.
    // `newinstance` is deliberately NOT matched -- modern kernels accept it and
    // echo nothing back. The SLAVE's own gid and mode are proven by opening one,
    // which lands with the client that opens the first pty.
    //
    // The numbers here are the kernel's spelling, NOT the mount's: devpts prints
    // its modes with `%03o`, so the `mode=0620` this image asks for comes back as
    // `mode=620` and a check written to match what was passed would red every
    // correct boot.
    s.push_str(
        "/bin/grep -Eq '^devpts /dev/pts devpts ([^ ]*,)?mode=620(,[^ ]*)?( |$)' \
         /proc/mounts || ok=0\n\
         /bin/grep -Eq '^devpts /dev/pts devpts ([^ ]*,)?gid=5(,[^ ]*)?( |$)' \
         /proc/mounts || ok=0\n\
         /bin/grep -Eq '^devpts /dev/pts devpts ([^ ]*,)?ptmxmode=666(,[^ ]*)?( |$)' \
         /proc/mounts || ok=0\n\
         [ \"$(/bin/td-util readlink /dev/ptmx)\" = pts/ptmx ] || ok=0\n\
         [ -c /dev/pts/ptmx ] || ok=0\n",
    );
    s.push_str(&build_mutable_etc_check());
    // Exclude exactly the primary account probed above: its HOME write already
    // used its credentials.
    let mut probe_paths = "/var /run /tmp /home /root".to_string();
    for user in sys.users {
        if gets_generic_persistent_home_setup(user) && user.name != sys.autologin {
            probe_paths.push(' ');
            probe_paths.push_str(user.home);
        }
    }
    s.push_str(&format!(
        "for d in {probe_paths}; do \
         if /bin/sh -c ': > \"$1/.tdwr\"' td-probe \"$d\" 2>/dev/null; then /bin/td-util rm -f \"$d/.tdwr\"; else ok=0; fi; \
         done\n"
    ));
    if let Some(user) = sys.users.iter().find(|user| user.name == sys.autologin) {
        s.push_str(&format!(
            "if /bin/grep -q -F '{BOOT_FAIL_TARGET_CMDLINE_TOKEN}' /proc/cmdline; then \
             /bin/td-util printf '%s\\n' waiting > /run/td-boot-parked \
             && /bin/td-util chown {}:{} /run/td-boot-parked \
             && /bin/td-util chmod 0600 /run/td-boot-parked || ok=0; \
             fi\n",
            user.uid, user.gid
        ));
    }
    // The login directory's own marker, never `ok`: a damaged directory is
    // the unavailable state, which boot health accepts. The check writes
    // nothing; its reason is stage-1 init's console line, not a second one.
    s.push_str(&format!(
        "if /bin/td-firstboot check-login-directory / 2>/dev/null; then \
         echo {SYSTEM_LOGIN_DIRECTORY_MARKER}; fi\n"
    ));
    s.push_str(&format!(
        "if [ \"$ok\" = 1 ]; then \
         echo {SYSTEM_STATE_WRITABLE_MARKER}; \
         /bin/td-util printf '%s\\n' td-rootcheck-v1 > /run/td-rootcheck-ok \
         && /bin/td-util chmod 0600 /run/td-rootcheck-ok; \
         fi\n"
    ));
    s.push_str(&format!(
        "if /bin/grep -q -F '{PERSIST_WRITE_CMDLINE_TOKEN}' /proc/cmdline; then \
         if /bin/td-util test ! -e /var/lib/td/boot-marker \
         && /bin/td-util mkdir -p /var/lib/td \
         && /bin/td-util printf '%s\\n' td-persistent-v1 > /var/lib/td/boot-marker \
         && /bin/td-init sync; then \
         echo {SYSTEM_PERSIST_WRITE_MARKER}; fi; \
         fi\n\
         if /bin/grep -q -F '{PERSIST_READ_CMDLINE_TOKEN}' /proc/cmdline \
         && /bin/td-util test \"$(/bin/td-util cat /var/lib/td/boot-marker 2>/dev/null)\" = td-persistent-v1; then \
         echo {SYSTEM_PERSIST_READ_MARKER}; \
         fi\n"
    ));
    s
}

/// The mutable-`/etc` contract, checked on the RUNNING system rather than only in the
/// staged image — the half of this design that a build check cannot reach.
///
/// Emitted from `/etc/rootcheck`, which runs at sysinit right AFTER `td-firstboot`, so
/// the persistent targets exist by now while the volatile ones do not (td-netd writes
/// those later in the same sequence). Its own flag, not `rootcheck`'s `ok`: folding it
/// in would make one firstboot failure withhold the unrelated state-writable marker and
/// send whoever reads the console after the wrong component (the lesson
/// `build_bootsuccess` records).
///
/// The private-key leg is a BEHAVIOURAL mode check rather than a `stat` comparison: the
/// unprivileged login user must be unable to read the host key and able to read its
/// `.pub`. That is the property that actually matters, and busybox ships no `stat`.
fn build_mutable_etc_check() -> String {
    let mut s = String::from("me=1\n");
    for entry in MUTABLE_ETC {
        // Every entry: the symlink must say exactly what the table records. A
        // symlink that moved is a file whose writes land somewhere unreviewed.
        s.push_str(&format!(
            "[ \"$(/bin/td-util readlink /etc/{})\" = {} ] || me=0\n",
            entry.etc, entry.target
        ));
        // Persistent entries only: td-firstboot has already run, so these must
        // RESOLVE — which is the proof that a read through the read-only /etc
        // reaches writable /var.
        if entry.state == State::Persistent {
            s.push_str(&format!(
                "/bin/td-util test -f /etc/{} || me=0\n",
                entry.etc
            ));
        }
    }
    // The id must be the shape every reader expects, read back THROUGH /etc.
    s.push_str("/bin/grep -Eq '^[0-9a-f]{32}$' /etc/machine-id || me=0\n");
    // Require one successful child to prove both halves. A failed
    // credential switch cannot stand in for an unreadable private key.
    s.push_str(&format!(
        "if {launcher} /bin/sh -c \
         'if /bin/td-util cat {key} >/dev/null 2>&1; then exit 1; fi; \
         /bin/td-util cat {key}.pub >/dev/null 2>&1'; then :; else me=0; fi\n",
        launcher = PRIMARY_PROBE_LAUNCHER,
        key = SSHD_HOST_KEY,
    ));
    s.push_str(&format!(
        "if [ \"$me\" = 1 ]; then echo {SYSTEM_ETC_MUTABLE_MARKER}; fi\n"
    ));
    s
}

/// How root-run health probes become the human account: through the primary
/// selector, since the autologin account is the primary one (`build_autologin`).
/// Each probe is `{PRIMARY_PROBE_LAUNCHER} /bin/sh -c '…'`, whose shell starts in
/// `/` with only `HOME`, `SHELL`, `USER`, `LOGNAME` and `PATH`, `SHELL` being the
/// account's; `every_primary_probe_reads_only_what_it_assigns_or_its_identity`
/// holds each body to that.
const PRIMARY_PROBE_LAUNCHER: &str = "/bin/td-login exec-primary --";

/// The supplementary gids the SHIPPED `/etc/group` grants `user`, derived by reading the
/// generated file the way td-login will read it at boot rather than by restating the gids
/// here. The health probe below compares against this, so a `wheel` that changed gid — or a
/// membership the generator stopped emitting — moves both sides together instead of turning
/// the credential assertion into a false failure (or, worse, a vacuous pass).
///
/// A user's PRIMARY group is deliberately not in this list: `build_group` writes those lines
/// with an empty member field, so td-login's `/etc/group` walk does not see them either, and
/// `Credentials::new` is the one place that folds the primary gid into the set.
fn supplementary_gids(sys: &SystemDef, user: &str) -> Vec<u32> {
    let mut gids = Vec::new();
    for line in build_group(sys).lines() {
        let fields: Vec<&str> = line.split(':').collect();
        let (Some(gid), Some(members)) = (fields.get(2), fields.get(3)) else {
            continue;
        };
        let Ok(gid) = gid.parse::<u32>() else {
            continue;
        };
        if members.split(',').any(|m| !m.is_empty() && m == user) {
            gids.push(gid);
        }
    }
    gids.sort_unstable();
    gids.dedup();
    gids
}

/// The td-login leg of the health target: run THROUGH `PRIMARY_PROBE_LAUNCHER` (td-login's
/// `exec-primary`) and have the switched process read its own credentials back out of
/// `/proc/self/status`.
///
/// The other unprivileged health legs also use td-login's credential switch,
/// so a td-login that fails to start a session reds them all — but
/// a `setuid(2)` issued before `setgroups(2)` starts a perfectly working session that has
/// silently kept root's supplementary groups, and every marker still prints. So this asserts
/// the RESULT: all four uid columns, all four gid columns, and the exact supplementary set.
///
/// Double quotes only, never single: this is pasted inside the health target's single-quoted
/// `/bin/sh -c '…'` argument, where one `'` would end it and hand the rest to the wrong shell.
fn td_login_probe(sys: &SystemDef) -> String {
    let Some(user) = sys.users.iter().find(|user| user.name == sys.autologin) else {
        // Fail CLOSED. `system_def_is_self_consistent` makes this unreachable, but an
        // EMPTY probe body is a `/bin/sh -c ''` that exits 0, so the marker would print
        // unconditionally and the oracle would green a switch nothing checked. A
        // vacuous pass is worse than the build error it replaces.
        return "echo \"td-login: no autologin user to verify credentials for\"; false".into();
    };
    let groups: Vec<String> = supplementary_gids(sys, user.name)
        .iter()
        .map(|gid| gid.to_string())
        .collect();
    format!(
        "l=1; /bin/td-login --list >/dev/null 2>&1 || \
         {{ echo \"td-login: --list failed\"; l=0; }}; \
         /bin/td-login verify-credentials --uid {uid} --gid {gid} --groups \"{groups}\" || \
         {{ echo \"td-login: the exec-primary credential switch did not produce uid {uid} gid {gid} \
         groups [{groups}]\"; l=0; }}; [ \"$l\" = 1 ]",
        uid = user.uid,
        gid = user.gid,
        groups = groups.join(",")
    )
}

/// The `exec-as` half of the td-login leg, which runs as ROOT rather than through
/// `exec-primary`.
///
/// It has to: `exec-as` changes credentials, so a copy running as the unprivileged user
/// would change nothing and prove nothing about the applet. That is also
/// why it cannot join `td_login_probe` above — the two legs need different privilege.
///
/// What it exercises is the whole path a supervisor unit will take, end to end and on the
/// real image: the parser, the shared `authorize` policy, the credential switch, and the
/// `exec`. It does that by pointing `exec-as` at the READBACK — `exec-as USER --
/// td-login verify-credentials …` — so the process that reports whether the switch took
/// is the process `exec-as` itself started. The root caller first sets health_user
/// through the checked account launcher; this leg retains direct coverage of the
/// literal exec-as CLI as well as the credential implementation used by selectors.
///
/// Single quotes are fine here, unlike every probe inside a `/bin/sh -c '…'` body:
/// this one is a root-level command in the generated script rather than an argument to
/// one.
fn td_login_exec_as_probe(sys: &SystemDef) -> String {
    let Some(user) = sys.users.iter().find(|user| user.name == sys.autologin) else {
        // Fail CLOSED, for `td_login_probe`'s reason: an empty command would be a
        // success the marker gate cannot tell from a real one.
        return "{ echo \"td-login: no autologin user to exec-as\"; false; }".into();
    };
    let groups: Vec<String> = supplementary_gids(sys, user.name)
        .iter()
        .map(|gid| gid.to_string())
        .collect();
    format!(
        "{{ /bin/td-login exec-as \"$health_user\" -- /bin/td-login verify-credentials \
         --uid {uid} --gid {gid} --groups \"{groups}\" || \
         {{ echo \"td-login: exec-as $health_user did not produce uid {uid} gid {gid} \
         groups [{groups}]\"; false; }}; }}",
        uid = user.uid,
        gid = user.gid,
        groups = groups.join(",")
    )
}

/// Each component marker is emitted by its OWN leg, not from one block gated on every leg
/// passing. Emitting them together meant any single failure withheld every marker, so the oracle
/// reported whichever it checked first — uutils — and the diagnostics the other farms went to
/// trouble to produce named a component nobody would look at. The `m*` flags keep a retry from
/// reprinting a marker it already earned. `SYSTEM_BOOT_SUCCESS_MARKER` stays gated on the whole
/// transaction, which is what it means.
/// The td-txt farm's greeter probes. Unlike td-util's `/bin/<applet> >/dev/null` loop these
/// assert an ANSWER, not an exit status, because the failure that matters for a text tool is
/// a wrong answer rather than a crash — a `grep -Eq` that selected the wrong line would let
/// `/etc/rootcheck` call a writable root read-only, in silence.
///
/// - `grep` runs rootcheck's own `-Eq` over the LIVE `/proc/mounts`, both ways: it must select
///   the read-only erofs root and must NOT select the `rw` spelling of the same line. Two
///   runs, so a grep that matched everything (or nothing) fails one of them. Reading
///   `/proc/mounts` at all is the other half — procfs files stat as zero-length, so a reader
///   that trusted `st_size` would see an empty file and quietly agree with whichever test
///   asked for "no match".
/// - `sed` has no boot-path duty, so it is exercised on its own, over `/etc/os-release`:
///   an `s///p` that must print `td`, and a `2p` that must print `ID=td`. Both compare
///   against a known value rather than just checking the exit status, for the same reason.
///
/// Every probe is unprivileged and read-only — no state to restore, unlike td-init's farm
/// where the reversible/irreversible split forced probing by refusal.
fn build_td_txt_probes() -> String {
    // NO SINGLE QUOTE may appear below: this whole string is interpolated INSIDE the
    // health target's `exec-primary -- /bin/sh -c '…'` argument, so one would close that argument
    // and scatter the rest of the probe into the outer shell as stray words — which
    // still PARSES, so `sh -n` would not catch it. Double quotes are literal there, and
    // none of these patterns contains `$`, a backtick or a backslash.
    // `td_txt_probes_survive_the_greeters_quoting` asserts the rule.
    let mut p = String::from("t=1; ");
    p.push_str(
        "/bin/grep -Eq \"^[^ ]+ / erofs ro[, ]\" /proc/mounts || \
         { echo \"td-txt: /bin/grep did not select the read-only root in /proc/mounts\"; \
         t=0; }; \
         if /bin/grep -Eq \"^[^ ]+ / erofs rw[, ]\" /proc/mounts; then \
         echo \"td-txt: /bin/grep selected a rw root line that is not there\"; t=0; fi; ",
    );
    p.push_str(
        "s=$(/bin/sed -n \"s/^ID=//p\" /etc/os-release) || \
         { echo \"td-txt: /bin/sed substitution failed\"; t=0; }; \
         [ \"$s\" = td ] || { echo \"td-txt: /bin/sed printed $s, want td\"; t=0; }; \
         n=$(/bin/sed -n \"2p\" /etc/os-release) || \
         { echo \"td-txt: /bin/sed line select failed\"; t=0; }; \
         [ \"$n\" = \"ID=td\" ] || \
         { echo \"td-txt: /bin/sed printed $n for line 2, want ID=td\"; t=0; }; ",
    );
    p
}

/// The `/proc` nodes whose mere EXISTENCE is one pinned kernel symbol, with the symbol
/// each stands for and what a jail loses without it.
///
/// Existence is a sound test for exactly these: procfs builds `/proc/<pid>/ns/<kind>`
/// from a table whose entries are `#ifdef`ed on their namespace symbol, and
/// `fs/notify/inotify/inotify_user.c` — compiled only under CONFIG_INOTIFY_USER —
/// is the sole registrant of the `fs/inotify` sysctl directory. So a missing node is a
/// missing feature and not a permission problem: the reader is the process itself,
/// which may always stat its own namespace links.
///
/// Note what is NOT sound this way, since it looks like it should be:
/// `/proc/sys/user/max_*_namespaces` exists whatever the namespace symbols say —
/// `kernel/ucount.c` registers all eight entries under CONFIG_SYSCTL alone. Those are
/// read for their VALUE in [`SANDBOX_KERNEL_UCOUNTS`] instead.
const SANDBOX_KERNEL_NODES: &[(&str, &str, &str)] = &[
    (
        "/proc/self/ns/ipc",
        "CONFIG_IPC_NS",
        "workloads cannot isolate their System V IPC objects",
    ),
    (
        "/proc/sysvipc/shm",
        "CONFIG_SYSVIPC",
        "PostgreSQL cannot allocate System V shared memory",
    ),
    (
        "/proc/cgroups",
        "CONFIG_CGROUPS",
        "no cgroup v2 at all, so an application has no aggregate CPU, memory, or pid cap",
    ),
    (
        "/proc/self/ns/user",
        "CONFIG_USER_NS",
        "unshare(CLONE_NEWUSER) returns EINVAL, so td-jail cannot build a sandbox at all",
    ),
    (
        "/proc/self/ns/pid",
        "CONFIG_PID_NS",
        "a jailed app would see, and could signal, every process on the machine",
    ),
    (
        "/proc/self/ns/uts",
        "CONFIG_UTS_NS",
        "a jail could not present a hostname of its own",
    ),
    (
        "/proc/self/ns/net",
        "CONFIG_NET_NS",
        "an app without shared=network could not be cut off from the network stack",
    ),
    (
        "/proc/sys/fs/inotify/max_user_watches",
        "CONFIG_INOTIFY_USER",
        "GLib file monitoring inside a jail degrades to polling",
    ),
];

/// The `/proc/self/status` fields procfs emits only under their symbol. `Seccomp:` is
/// written under CONFIG_SECCOMP and `Seccomp_filters:` under CONFIG_SECCOMP_FILTER, so
/// these two lines are how a running kernel reports a feature that has no node of its
/// own — and the second is the only runtime evidence for a symbol that cannot be pinned
/// (it is `def_bool y` on `SECCOMP && NET`, computed rather than answered).
const SANDBOX_KERNEL_STATUS_FIELDS: &[(&str, &str, &str)] = &[
    (
        "Seccomp:",
        "CONFIG_SECCOMP",
        "seccomp(2) returns ENOSYS, so td-jail would ship namespaces with no syscall filter",
    ),
    (
        "Seccomp_filters:",
        "CONFIG_SECCOMP_FILTER",
        "no BPF syscall filtering — SECCOMP or NET was taken away underneath it",
    ),
];

/// The cgroup controllers `/proc/cgroups` can be made to witness — which is NOT all of
/// them, and the exclusion is the interesting part.
///
/// `proc_cgroupstats_show` skips any subsystem for which `cgroup1_subsys_absent()`
/// holds: `legacy_cftypes == NULL && dfl_cftypes` — a controller with a v2 interface and
/// no v1 one. `pids` registers `legacy_cftypes` unconditionally so it is listed, but
/// memcg registers them under `#ifdef CONFIG_MEMCG_V1`, which resolves to `n` here — so
/// **`memory` is absent from `/proc/cgroups` on this kernel even though `CONFIG_MEMCG=y`**.
/// The kernel says so itself, once, on the console: "/proc/cgroups lists only v1
/// controllers, use cgroup.controllers of root cgroup for v2 info".
///
/// MEMCG's runtime witness is therefore the mounted cgroup2 table below rather than
/// this legacy table.
///
/// The match is anchored on the `enabled` column and not just the name, because a
/// `cgroup_disable=pids` on the command line leaves the row in place and clears that
/// column — the one failure no config guard can see, which is the whole reason a
/// runtime leg is worth having here at all.
const SANDBOX_KERNEL_CONTROLLERS: &[(&str, &str, &str)] = &[(
    "pids",
    "CONFIG_CGROUP_PIDS",
    "pids.max never exists, so nothing bounds a fork bomb inside a jail",
)];

/// The controllers the mounted unified hierarchy must actually expose. Unlike
/// `/proc/cgroups`, this is authoritative for the v2 memory controller.
const SANDBOX_KERNEL_CGROUP2_CONTROLLERS: &[(&str, &str, &str)] = &[
    (
        "cpu",
        "CONFIG_CGROUP_SCHED",
        "the cgroup v2 CPU controller does not exist",
    ),
    (
        "memory",
        "CONFIG_MEMCG",
        "memory.high and memory.max never exist, so a jail has no aggregate memory cap",
    ),
    (
        "pids",
        "CONFIG_CGROUP_PIDS",
        "pids.max never exists in cgroup v2, so a jail cannot contain a fork bomb",
    ),
];

/// Controller files whose presence witnesses scheduler features narrower than
/// the controller itself.
const SANDBOX_KERNEL_CGROUP2_NODES: &[(&str, &str, &str, &str)] = &[(
    crate::shared::TD_APPLICATION_CGROUP_SESSION,
    "cpu.weight",
    "CONFIG_FAIR_GROUP_SCHED",
    "fair-scheduler cgroup accounting does not exist",
)];

/// Rows compiled into controller files only with the named scheduler feature.
const SANDBOX_KERNEL_CGROUP2_ROWS: &[(&str, &str, &str, &str, &str)] = &[(
    crate::shared::TD_APPLICATION_CGROUP_SESSION,
    "cpu.stat",
    "nr_periods",
    "CONFIG_CFS_BANDWIDTH",
    "a jail cannot enforce CPU bandwidth",
)];

/// Per-namespace ucount ceilings for td-jail. Each is a kill switch a
/// compiled-in namespace cannot survive: set to 0, the
/// feature is present, its `/proc/self/ns/` node exists, and `unshare` fails `ENOSPC`.
///
/// Read for VALUE rather than existence: `kernel/ucount.c` registers the whole `user`
/// table under CONFIG_SYSCTL, so the FILE is there on a kernel with no namespaces at
/// all. That is also why the unreadable arm's diagnostic names a missing `/proc/sys`
/// rather than a missing namespace — the cause it used to name could not produce it.
const SANDBOX_KERNEL_UCOUNTS: &[(&str, &str)] = &[
    ("max_user_namespaces", "CLONE_NEWUSER"),
    ("max_pid_namespaces", "CLONE_NEWPID"),
    ("max_uts_namespaces", "CLONE_NEWUTS"),
    ("max_ipc_namespaces", "CLONE_NEWIPC"),
    ("max_net_namespaces", "CLONE_NEWNET"),
];

/// The kernel-capability farm (applications/kernel-prerequisite.md), run as the unprivileged login
/// user because that is the uid an application will be jailed at.
///
/// It observes the RUNNING kernel rather than re-reading the `.config` the producer
/// already grepped: a config pin constrains what was built, and this asserts that what
/// BOOTED still has the features — which is what makes a regression red the image
/// instead of the first application.
///
/// It runs ONCE, before the health-retry loop, and not inside it like every other farm.
/// The others test userland that can plausibly become ready a second later; a kernel's
/// capabilities are fixed at boot, so re-running only re-proves what cannot have
/// changed. That is not merely wasteful: on a kernel missing a symbol the loop would
/// reprint the same diagnostics every second for the whole retry budget, and the
/// 80-line console tail the oracle's error message tells an operator to read would be
/// filled with identical repeats — pushing out the other farms' diagnostics.
fn build_sandbox_kernel_probes() -> String {
    // NO SINGLE QUOTE may appear below: this string is interpolated INSIDE the health
    // target's `exec-primary -- /bin/sh -c '…'` argument, exactly as build_td_txt_probes is, and one
    // would close that argument and scatter the rest into the outer shell.
    let mut p = String::from("k=1; ");
    for (path, symbol, cost) in SANDBOX_KERNEL_NODES {
        p.push_str(&format!(
            "[ -e {path} ] || \
             {{ echo \"kernel: {path} missing ({symbol} off) — {cost}\"; k=0; }}; "
        ));
    }
    for (field, symbol, cost) in SANDBOX_KERNEL_STATUS_FIELDS {
        p.push_str(&format!(
            "/bin/grep -q \"^{field}\" /proc/self/status || \
             {{ echo \"kernel: no {field} field in /proc/self/status ({symbol} off) — {cost}\"; \
             k=0; }}; "
        ));
    }
    for (controller, symbol, cost) in SANDBOX_KERNEL_CONTROLLERS {
        // name, hierarchy, num_cgroups, enabled — the last must be 1, or the controller
        // is compiled in and switched off.
        p.push_str(&format!(
            "/bin/grep -Eq \"^{controller}[[:space:]].*[[:space:]]1$\" /proc/cgroups || \
             {{ echo \"kernel: /proc/cgroups does not list {controller} as enabled \
             ({symbol} off, or cgroup_disable={controller}) — {cost}\"; k=0; }}; "
        ));
    }
    for (controller, symbol, cost) in SANDBOX_KERNEL_CGROUP2_CONTROLLERS {
        p.push_str(&format!(
            "/bin/grep -Eq \"(^|[[:space:]]){controller}([[:space:]]|$)\" \
             /sys/fs/cgroup/cgroup.controllers || \
             {{ echo \"kernel: cgroup2 does not expose {controller} \
             ({symbol} off, disabled, or not mounted) — {cost}\"; k=0; }}; "
        ));
    }
    for (directory, node, symbol, cost) in SANDBOX_KERNEL_CGROUP2_NODES {
        p.push_str(&format!(
            "[ -e {directory}/{node} ] || \
             {{ echo \"kernel: {directory}/{node} missing \
             ({symbol} off, or td-svc cgroup delegation failed) — {cost}\"; k=0; }}; "
        ));
    }
    for (directory, node, row, symbol, cost) in SANDBOX_KERNEL_CGROUP2_ROWS {
        p.push_str(&format!(
            "/bin/grep -Eq \"^{row}[[:space:]][0-9]+$\" {directory}/{node} || \
             {{ echo \"kernel: {directory}/{node} lacks {row} \
             ({symbol} off, or td-svc cgroup delegation failed) — {cost}\"; k=0; }}; "
        ));
    }
    for (limit, clone_flag) in SANDBOX_KERNEL_UCOUNTS {
        // The unreadable arm substitutes 1 rather than 0 so the `case` falls through
        // silently: it has already reported and cleared `k`, and 0 would make the last
        // arm print a second, fabricated diagnostic for one cause.
        p.push_str(&format!(
            "m=$(/bin/cat /proc/sys/user/{limit} 2>/dev/null) || \
             {{ echo \"kernel: /proc/sys/user/{limit} unreadable — no /proc/sys, since \
             the kernel registers this file whatever the namespace symbols say\"; \
             k=0; m=1; }}; \
             case \"$m\" in \"\"|*[!0-9]*) \
             echo \"kernel: {limit} is not a number: $m\"; k=0;; \
             0) echo \"kernel: {limit} is 0 — unshare({clone_flag}) fails ENOSPC however \
             the kernel was built\"; k=0;; esac; "
        ));
    }
    p
}

/// What each td-util health probe is given to work on, if anything.
///
/// Shared with the test that asserts the generated script, which would otherwise
/// restate it — and a restated mapping is one that stays green while the script it
/// describes changes underneath it.
///
/// `which` needs a name to resolve. `less`'s operand is not cosmetic: with none it
/// reads STDIN, and the only reason that does not hang the whole boot today is that
/// td-svc hands a unit with no `tty=` a null stdin — a fact stated in supervise.rs,
/// nowhere near here, and true of `[bootsuccess]` only for as long as nobody gives
/// it a tty. An operand ties the probe to nothing but itself.
fn td_util_probe_args(applet: &str) -> &'static str {
    match applet {
        "diff" => " /etc/os-release /etc/os-release",
        "flock" => " -n -s /etc/os-release /bin/true",
        "tar" => " --help",
        "which" => " sh",
        "less" => " /etc/os-release",
        _ => "",
    }
}

fn td_util_probe_command(applet: &str) -> String {
    let whole = match applet {
        "dmesg" => Some(
            "td_dmesg=$(/bin/dmesg) && case \"$td_dmesg\" in \
             *TD-DMESG-INCOMPLETE*) false;; *) :;; esac",
        ),
        // A known answer, FIPS 180-4's "abc", on standard input: with no
        // operand it would otherwise read the boot's own.
        "sha256sum" => Some(
            "td_sha=$(printf abc | /bin/sha256sum) && [ \"$td_sha\" = \
             \"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  -\" ]",
        ),
        "sha512sum" => Some(
            "td_sha=$(printf abc | /bin/sha512sum) && [ \"$td_sha\" = \
             \"ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f  -\" ]",
        ),
        _ => None,
    };
    match whole {
        Some(command) => command.to_string(),
        None => format!("/bin/{applet}{}", td_util_probe_args(applet)),
    }
}

fn build_bootsuccess(sys: &SystemDef) -> String {
    use crate::shared::{ISOLATED_DNS_MARKER, ISOLATED_LEASE_MARKER, ISOLATED_NETWORK_TOKEN};
    let nocloud_key_token = crate::shared::NOCLOUD_KEY_CHECK_TOKEN;
    let metadata_keys = ssh_policy::SSHD_METADATA_AUTHORIZED_KEYS;
    let netd_credentials = netd_credentials();
    // A failed health transaction reboots a server (healthwatch), so a
    // token-free server boot retries its probes for the full ceiling.
    let retry_default = if sys.desktop() {
        BOOT_SUCCESS_RETRY_SECS
    } else {
        BOOT_SUCCESS_RETRY_MAX_SECS
    };
    let mut uutils_behavior_probes = String::new();
    for probe in UUTILS_BEHAVIOR_PROBES {
        uutils_behavior_probes.push_str(&uutils_behavior_probe(probe));
    }
    // These run through `exec-primary` as the unprivileged user, so the dmesg leg needs an unprivileged
    // /dev/kmsg read — which linux-x86-64 guarantees by pinning CONFIG_SECURITY_DMESG_RESTRICT
    // off. Drop dmesg from the farm and that pin is orphaned.
    let find_probe = crate::shared::FIND_BOOT_PROBE;
    let mut td_util_probes = String::new();
    for applet in TD_UTIL_APPLETS {
        let command = td_util_probe_command(applet);
        td_util_probes.push_str(&format!(
            "{command} >/dev/null 2>&1 || \
             {{ echo \"td-util: /bin/{applet} failed\"; u=0; }}; "
        ));
    }
    // The boot-glue farm. Unlike td-util's, this one cannot be plain invocations: running
    // `reboot` for real ends the boot, and `init`'s and `switch_root`'s success paths already
    // RAN — as PID 1 and as the pivot — before this script existed. So the reversible names
    // are invoked and the irreversible ones are driven into their refusal, which is the only
    // probe that can precede the marker it gates. See `Probe`.
    let mut td_init_probes = String::new();
    for (applet, probe) in TD_INIT_FARM {
        td_init_probes.push_str(&td_init_probe(applet, probe));
    }
    // The desktop's `zram` unit ran zram-swap as root at boot; what it left is
    // readable here: /dev/zram0 in the swap table at the priority it pins.
    let zram_swap_probe = if sys.desktop() { ZRAM_SWAP_PROBE } else { "" };
    let health_user_setup = match sys.users.iter().find(|user| user.name == sys.autologin) {
        Some(_) => format!("health_user=$({PRIMARY_PROBE_LAUNCHER} /bin/printenv USER) || fail"),
        None => "echo \"td-boot: no autologin account for health probes\"; fail".into(),
    };
    let td_login_probe = td_login_probe(sys);
    let td_login_exec_as_probe = td_login_exec_as_probe(sys);
    let td_txt_probes = build_td_txt_probes();
    let sandbox_kernel_probes = build_sandbox_kernel_probes();
    let channel = td_boot_protocol::VOLUME_CHANNEL_DIR;
    let idle_channel = crate::shared::DEPLOY_IDLE_CHANNEL;
    let update = td_boot_protocol::UPDATE_VERB;
    // The running session bus is a desktop health leg, with its grace sweeps;
    // a server packs no broker.
    let (busd_probe, busd_ready) = if sys.desktop() {
        (
            format!(
                "if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
                 'b=$(/bin/td-busd probe {SESSION_BUS_SOCKET} 2>&1) || \
                 {{ echo \"td-busd: the session bus did not answer on {SESSION_BUS_SOCKET}: \
                 $b\"; \
                 exit 1; }}'; then \
                 [ \"$mtb\" = 1 ] || {{ echo {TD_BUSD_RUNTIME_MARKER}; mtb=1; }}; \
                 else btb=$((btb+1)); fi; "
            ),
            "&& { [ \"$mtb\" = 1 ] || [ \"$btb\" -ge \"$bg\" ]; } ",
        )
    } else {
        (String::new(), "")
    };
    // The human may read its private self-test key but must not own the public
    // AuthorizedKeysFile that grants it access. Under the QEMU autotest token, a
    // separately preseeded root-only fixture authorizes a loopback root key in the
    // persistent default path, which the boot reads without changing: td-sshd must
    // refuse it, by its check on uid 0 before root's locked field or `PermitRootLogin
    // no` are looked at
    // (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch).
    let jail_evidence = sshd_jail_evidence();
    format!(
        "#!/bin/sh\n\
         set -f\n\
         finish() {{ /bin/td-util printf '%s\\n' \"$1\" > {HEALTH_RECORD}; \
         /bin/td-util chmod 0644 {HEALTH_RECORD}; }}\n\
         fail() {{ finish {HEALTH_RECORD_FAILURE}; exit 1; }}\n\
         /bin/grep -q -F '{BOOT_FAIL_TARGET_CMDLINE_TOKEN}' /proc/cmdline && exit 0\n\
         /bin/td-util test \"$(/bin/td-util cat /run/td-rootcheck-ok 2>/dev/null)\" = td-rootcheck-v1 || fail\n\
         {health_user_setup}\n\
         deployment=$(/bin/td-util cat /run/td-deployment 2>/dev/null)\n\
         /bin/td-util test -n \"$deployment\" || fail\n\
         wait={retry_default}; refusal_fixture=0\n\
         for token in $(/bin/td-util cat /proc/cmdline); do \
         case \"$token\" in \
         {ISOLATED_NETWORK_TOKEN}) \
         {PRIMARY_PROBE_LAUNCHER} /bin/grep -F -x -q \
         'eth0: connected, address 192.0.2.2 netmask 255.255.255.0 gateway none dns [192.0.2.1]' /run/td-netd/status || fail; \
         echo {ISOLATED_LEASE_MARKER}; answer=$({PRIMARY_PROBE_LAUNCHER} /bin/td-netd resolve fixture.test) || fail; \
         [ \"$answer\" = 192.0.2.42 ] || fail; echo {ISOLATED_DNS_MARKER};; \
         {nocloud_key_token}) /bin/sha256sum {metadata_keys} || fail;; \
         {AUTOTEST_CMDLINE_TOKEN}) refusal_fixture=1;; \
         {BOOT_SUCCESS_WAIT_CMDLINE_PREFIX}*) \
         wait=${{token#{BOOT_SUCCESS_WAIT_CMDLINE_PREFIX}}};; esac; done\n\
         case \"$wait\" in ''|*[!0-9]*|0) wait={retry_default};; esac\n\
         [ \"$wait\" -gt {BOOT_SUCCESS_RETRY_MAX_SECS} ] && wait={BOOT_SUCCESS_RETRY_MAX_SECS}\n\
         /bin/rm -f /run/td-ssh-selftest /run/td-ssh-selftest.pub \
         {SSHD_SELFTEST_AUTHORIZED_KEYS} /run/td-ssh-known-hosts\n\
         /bin/ssh-keygen -q -t ed25519 -N '' -C td-ssh-selftest -f /run/td-ssh-selftest || fail\n\
         /bin/chown {UI_UID}:{UI_GID} /run/td-ssh-selftest || fail\n\
         /bin/chmod 0600 /run/td-ssh-selftest || fail\n\
         /bin/chmod 0644 /run/td-ssh-selftest.pub || fail\n\
         set -- $(/bin/td-util cat /run/td-ssh-selftest.pub 2>/dev/null)\n\
         [ \"$1\" = ssh-ed25519 ] && [ -n \"$2\" ] || fail\n\
         /bin/td-util printf 'restrict,from=\"127.0.0.1\" %s %s td-ssh-selftest\\n' \
         \"$1\" \"$2\" > {SSHD_SELFTEST_AUTHORIZED_KEYS} || fail\n\
         /bin/chown 0:0 {SSHD_SELFTEST_AUTHORIZED_KEYS} || fail\n\
         /bin/chmod 0644 {SSHD_SELFTEST_AUTHORIZED_KEYS} || fail\n\
         /bin/rm -f /run/td-ssh-selftest.pub || fail\n\
         set -- $(/bin/td-util cat {SSHD_HOST_KEY}.pub 2>/dev/null)\n\
         [ \"$1\" = ssh-ed25519 ] && [ -n \"$2\" ] || fail\n\
         /bin/td-util printf '127.0.0.1 %s %s\\n' \"$1\" \"$2\" > /run/td-ssh-known-hosts || fail\n\
         /bin/chown {UI_UID}:{UI_GID} /run/td-ssh-known-hosts || fail\n\
         /bin/chmod 0644 /run/td-ssh-known-hosts || fail\n\
         if [ \"$refusal_fixture\" = 1 ]; then \
         /bin/td-util test -f {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} || fail; \
         /bin/grep -q -x -F '{ROOT_PASSWD_LINE}' /etc/passwd || \
         {{ echo \"td-login: root's password field is not locked\"; fail; }}; \
         rootssh=$(/bin/ssh -F /dev/null -v -i {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} \
         -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes \
         -o UserKnownHostsFile=/run/td-ssh-known-hosts \
         -o GlobalKnownHostsFile=/dev/null \
         -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=2 \
         -o KexAlgorithms={SSH_KEX_ALGORITHMS} \
         -o HostKeyAlgorithms={SSH_KEY_ALGORITHMS} \
         -o PubkeyAcceptedAlgorithms={SSH_KEY_ALGORITHMS} \
         -o Ciphers={SSH_CIPHERS} \
         root@127.0.0.1 /bin/echo TD-ROOT-SSH-ADMITTED 2>&1); rootssh_status=$?\n\
         [ \"$rootssh_status\" = 255 ] || \
         {{ echo \"td-ssh: root login was not refused: $rootssh\"; fail; }}\n\
         case \"$rootssh\" in \
         *'Offering public key: {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} ED25519 \
         {ROOT_SSH_REFUSAL_KEY_FINGERPRINT}'*'Permission denied (publickey)'*) ;; \
         *) echo \"td-ssh: the root key was not offered and then refused: $rootssh\"; \
         fail;; esac\n\
         echo {ROOT_SSH_REFUSED_MARKER}\n\
         {jail_evidence}\
         cad=$(/bin/td-util cat /proc/sys/kernel/cad_pid) || fail\n\
         uid=; eff=\n\
         while read -r k a b c d; do case \"$k\" in Uid:) uid=\"$a $b $c $d\";; \
         CapEff:) eff=$a;; esac; done </proc/$cad/status\n\
         [ \"$uid\" = '{CAD_SENTINEL_UID} {CAD_SENTINEL_UID} {CAD_SENTINEL_UID} {CAD_SENTINEL_UID}' ] \
         && [ \"$eff\" = 0000000000000000 ] || \
         {{ echo \"td-svc: the kernel's Ctrl-Alt-Del target $cad holds uid $uid caps $eff\"; \
         fail; }}\n\
         nw=0; ns=\n\
         while :; do \
         set +f; procs=$(/bin/td-util printf '%s\\n' /proc/[0-9]*/comm); set -f; \
         for f in $procs; do \
         [ \"$(/bin/td-util cat \"$f\" 2>/dev/null)\" = td-netd ] || continue; \
         ns=; while read -r k a b c d; do case \"$k\" in \
         Uid:) ns=\"$ns uid=$a,$b,$c,$d\";; Gid:) ns=\"$ns gid=$a,$b,$c,$d\";; \
         Groups:) ns=\"$ns groups=$a\";; CapPrm:) ns=\"$ns prm=$a\";; CapEff:) ns=\"$ns eff=$a\";; \
         CapInh:) ns=\"$ns inh=$a\";; CapAmb:) ns=\"$ns amb=$a\";; esac; done <\"${{f%/comm}}/status\"; \
         done; \
         [ \"$ns\" = '{netd_credentials}' ] && break; \
         nw=$((nw+1)); [ \"$nw\" -lt {NETD_CREDENTIAL_WAIT_SECS} ] || \
         {{ echo \"td-netd: the watcher holds$ns\"; fail; }}; \
         /bin/td-util sleep 1; done\n\
         bin=$(/bin/ls -1 -A /bin) || fail\n\
         /bin/td-util printf '%s\\n' \"$bin\" | /bin/grep -q -x -F sh || \
         {{ echo \"td-login: the /bin listing lacks sh\"; fail; }}\n\
         if /bin/td-util printf '%s\\n' \"$bin\" | /bin/grep -q -x -F su; then \
         echo \"td-login: /bin lists su\"; fail; fi\n\
         echo {SU_ABSENT_MARKER}; fi\n\
         n=0\n\
         bg={BUS_MARKER_GRACE_SWEEPS}\n\
         [ \"$bg\" -ge \"$wait\" ] && bg=$((wait-1))\n\
         mu=0; mrf=0; mg=0; ms=0; mtu=0; mti=0; mtl=0; mtt=0; mtb=0; btb=0\n\
         msk=0; mtj=0; mtk=0; mts=1\n\
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         '{sandbox_kernel_probes}[ \"$k\" = 1 ]'; then \
         echo {TD_SANDBOX_KERNEL_MARKER}; msk=1; fi\n\
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'j=$(TD_JAIL_TEST_LEAK_FD=1 /bin/td-jail --probe-transition 2>&1) || \
         {{ echo \"td-jail: target transition probe failed: $j\"; exit 1; }}; \
         [ \"$j\" = \"{TD_JAIL_TRANSITION_MARKER} pid=1\" ] || \
         {{ echo \"td-jail: target transition returned unexpected output: $j\"; \
         exit 1; }}'; then echo {TD_JAIL_TRANSITION_MARKER}; mtj=1; fi\n\
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'k=$(/bin/td-jail --probe-kill-reaps 2>&1) || \
         {{ echo \"td-jail: kill-reaps probe failed: $k\"; exit 1; }}; \
         /bin/td-util printf \"%s\\n\" \"$k\" | \
         /bin/grep -q -x -F {TD_JAIL_KILL_REAPS_MARKER} || \
         {{ echo \"td-jail: kill-reaps returned unexpected output: $k\"; \
         exit 1; }}'; then echo {TD_JAIL_KILL_REAPS_MARKER}; mtk=1; fi\n\
         if [ -e /var/lib/td-test/td-jail-seccomp-probe ]; then \
         mts=0; /bin/rm -rf /run/td-jail-seccomp-probe; \
         if [ -f /var/lib/td-test/td-jail-seccomp-probe ] \
         && /bin/mkdir /run/td-jail-seccomp-probe \
         && /bin/cp /var/lib/td-test/td-jail-seccomp-probe \
         /run/td-jail-seccomp-probe/probe \
         && /bin/td-jail --internal-write-seccomp-filter \
         >/run/td-jail-seccomp-probe/filter.bpf \
         && /bin/td-jail --internal-write-seccomp-filter mail \
         >/run/td-jail-seccomp-probe/filter-mail.bpf \
         && /bin/td-jail --internal-write-seccomp-filter news \
         >/run/td-jail-seccomp-probe/filter-news.bpf \
         && /bin/td-jail --internal-write-seccomp-filter web \
         >/run/td-jail-seccomp-probe/filter-web.bpf \
         && /bin/chown 0:0 /run/td-jail-seccomp-probe \
         /run/td-jail-seccomp-probe/probe /run/td-jail-seccomp-probe/filter.bpf \
         /run/td-jail-seccomp-probe/filter-mail.bpf \
         /run/td-jail-seccomp-probe/filter-news.bpf \
         /run/td-jail-seccomp-probe/filter-web.bpf \
         && /bin/chmod 0555 /run/td-jail-seccomp-probe \
         /run/td-jail-seccomp-probe/probe \
         && /bin/chmod 0444 /run/td-jail-seccomp-probe/filter.bpf \
         /run/td-jail-seccomp-probe/filter-mail.bpf \
         /run/td-jail-seccomp-probe/filter-news.bpf \
         /run/td-jail-seccomp-probe/filter-web.bpf; then \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         '[ -x /run/td-jail-seccomp-probe/probe ] \
         && [ ! -w /run/td-jail-seccomp-probe/probe ] \
         && [ -r /run/td-jail-seccomp-probe/filter.bpf ] \
         && [ ! -w /run/td-jail-seccomp-probe/filter.bpf ] \
         && [ -r /run/td-jail-seccomp-probe/filter-mail.bpf ] \
         && [ ! -w /run/td-jail-seccomp-probe/filter-mail.bpf ] \
         && [ -r /run/td-jail-seccomp-probe/filter-news.bpf ] \
         && [ ! -w /run/td-jail-seccomp-probe/filter-news.bpf ] \
         && [ -r /run/td-jail-seccomp-probe/filter-web.bpf ] \
         && [ ! -w /run/td-jail-seccomp-probe/filter-web.bpf ] \
         && [ ! -w /run/td-jail-seccomp-probe ] || \
         {{ echo \"td-jail: target seccomp inputs are not immutable\"; exit 1; }}; \
         p=$(/run/td-jail-seccomp-probe/probe \
         /run/td-jail-seccomp-probe/filter.bpf 2>&1) || \
         {{ echo \"td-jail: target seccomp behavior probe failed\"; exit 1; }}; \
         [ \"$p\" = {TD_JAIL_SECCOMP_PROBE_MARKER} ] || \
         {{ echo \"td-jail: target seccomp behavior returned unexpected output\"; \
         exit 1; }}; \
         p=$(/run/td-jail-seccomp-probe/probe --application-filter mail \
         /run/td-jail-seccomp-probe/filter-mail.bpf 2>&1) || \
         {{ echo \"td-jail: target mail filter probe failed\"; exit 1; }}; \
         [ \"$p\" = {TD_JAIL_APPLICATION_FILTER_PROBE_MARKER} ] || \
         {{ echo \"td-jail: target mail filter probe returned unexpected output\"; \
         exit 1; }}; \
         p=$(/run/td-jail-seccomp-probe/probe --application-filter news \
         /run/td-jail-seccomp-probe/filter-news.bpf 2>&1) || \
         {{ echo \"td-jail: target news filter probe failed\"; exit 1; }}; \
         [ \"$p\" = {TD_JAIL_APPLICATION_FILTER_PROBE_MARKER} ] || \
         {{ echo \"td-jail: target news filter probe returned unexpected output\"; \
         exit 1; }}; \
         p=$(/run/td-jail-seccomp-probe/probe --application-filter web \
         /run/td-jail-seccomp-probe/filter-web.bpf 2>&1) || \
         {{ echo \"td-jail: target web filter probe failed\"; exit 1; }}; \
         [ \"$p\" = {TD_JAIL_APPLICATION_FILTER_PROBE_MARKER} ] || \
         {{ echo \"td-jail: target web filter probe returned unexpected output\"; \
         exit 1; }}'; then echo {TD_JAIL_SECCOMP_PROBE_MARKER}; mts=1; fi; \
         else echo \"td-jail: could not prepare immutable target seccomp inputs\"; fi; fi\n\
         while [ \"$n\" -lt \"$wait\" ]; do \
         healthy=1; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'u=1; h=0; o=; m=; /bin/cat /etc/os-release >/dev/null 2>&1 || \
         {{ echo \"uutils: /bin/cat failed\"; u=0; }}; \
         /bin/rm -rf /tmp/td-uutils-probe; \
         /bin/mkdir /tmp/td-uutils-probe || \
         {{ echo \"uutils: /bin/mkdir could not create probe directory\"; u=0; }}; \
         {uutils_behavior_probes}/bin/rm -rf /tmp/td-uutils-probe || \
         {{ echo \"uutils: /bin/rm could not remove probe directory\"; u=0; }}; \
         [ \"$u\" = 1 ]'; then \
         [ \"$mu\" = 1 ] || {{ echo {UUTILS_RUNTIME_MARKER}; mu=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'n=$(/bin/hostname) && [ -n \"$n\" ] || exit 1; \
         r=$(/bin/rg --color never --no-filename --fixed-strings --line-regexp -- \
         \"$n\" /etc/hostname) || \
         {{ echo \"ripgrep: /bin/rg failed\"; exit 1; }}; \
         [ \"$r\" = \"$n\" ] || \
         {{ echo \"ripgrep: unexpected hostname result: $r\"; exit 1; }}; \
         f=$(/bin/fd --color never --absolute-path --max-depth 1 ^hostname$ /etc) || \
         {{ echo \"fd: /bin/fd failed\"; exit 1; }}; \
         [ \"$f\" = /etc/hostname ] || {{ echo \"fd: unexpected hostname path: $f\"; exit 1; }}'; then \
         [ \"$mrf\" = 1 ] || {{ echo {RIPGREP_FD_RUNTIME_MARKER}; mrf=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'HOME=/tmp/td-git-probe/home; export HOME; \
         XDG_CONFIG_HOME=/tmp/td-git-probe/xdg; export XDG_CONFIG_HOME; \
         GIT_CONFIG_GLOBAL=/dev/null; export GIT_CONFIG_GLOBAL; \
         GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM; \
         GIT_SSH_COMMAND=\"/bin/ssh -F /dev/null -i /run/td-ssh-selftest \
         -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes \
         -o UserKnownHostsFile=/run/td-ssh-known-hosts \
         -o GlobalKnownHostsFile=/dev/null \
         -o KexAlgorithms={SSH_KEX_ALGORITHMS} \
         -o HostKeyAlgorithms={SSH_KEY_ALGORITHMS} \
         -o PubkeyAcceptedAlgorithms={SSH_KEY_ALGORITHMS} \
         -o Ciphers={SSH_CIPHERS}\"; export GIT_SSH_COMMAND; \
         /bin/rm -rf /tmp/td-git-probe || \
         {{ echo \"git: could not clear the health-probe directory\"; exit 1; }}; \
         /bin/mkdir -p \"$HOME\" \"$XDG_CONFIG_HOME\" || \
         {{ echo \"git: could not create isolated HOME and XDG config\"; exit 1; }}; \
         cd /tmp/td-git-probe || \
         {{ echo \"git: could not enter the health-probe directory\"; exit 1; }}; \
         /bin/git init --bare -b main origin >/dev/null 2>&1 || \
         {{ echo \"git: bare init failed\"; exit 1; }}; \
         remote=\"ssh://$USER@127.0.0.1/tmp/td-git-probe/origin\"; \
         /bin/git clone \"$remote\" work >/dev/null 2>&1 || \
         {{ echo \"git: SSH upload-pack clone failed\"; exit 1; }}; \
         /bin/git -C work config user.name td-boot || \
         {{ echo \"git: setting the probe user name failed\"; exit 1; }}; \
         /bin/git -C work config user.email td-boot@example.invalid || \
         {{ echo \"git: setting the probe user email failed\"; exit 1; }}; \
         /bin/printf \"%s\\n\" installed > work/tracked || \
         {{ echo \"git: writing the tracked fixture failed\"; exit 1; }}; \
         /bin/git -C work add tracked || {{ echo \"git: add failed\"; exit 1; }}; \
         /bin/git -C work commit -m installed >/dev/null 2>&1 || \
         {{ echo \"git: commit failed\"; exit 1; }}; \
         push=$(/bin/git -C work push -u origin HEAD:refs/heads/main 2>&1) || \
         {{ echo \"git: receive-pack push failed: $push\"; exit 1; }}; \
         /bin/git clone \"$remote\" verify >/dev/null 2>&1 || \
         {{ echo \"git: SSH upload-pack reclone failed\"; exit 1; }}; \
         [ \"$(/bin/git -C verify rev-list --count main)\" = 1 ] || \
         {{ echo \"git: recloned history was not exactly one commit\"; exit 1; }}; \
         /bin/git -C verify fsck --strict >/dev/null 2>&1 || \
         {{ echo \"git: fsck rejected the recloned repository\"; exit 1; }}; \
         if /bin/git -C work submodule --td-invalid \
         >/tmp/td-git-probe/submodule.err 2>&1; then \
         echo \"git: submodule accepted an invalid option\"; exit 1; fi; \
         /bin/grep -q -F \"usage: git submodule\" \
         /tmp/td-git-probe/submodule.err || \
         {{ echo \"git: shell porcelain did not produce its usage text\"; exit 1; }}; \
         /bin/grep -q -F -- \"-----BEGIN CERTIFICATE-----\" \
         /etc/ssl/certs/ca-certificates.crt || \
         {{ echo \"git: the installed CA bundle has no PEM certificate\"; exit 1; }}'; then \
         [ \"$mg\" = 1 ] || {{ echo {GIT_RUNTIME_MARKER}; mg=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'o=$(/bin/ssh -F /dev/null -i /run/td-ssh-selftest \
         -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes \
         -o UserKnownHostsFile=/run/td-ssh-known-hosts \
         -o GlobalKnownHostsFile=/dev/null \
         -o KexAlgorithms={SSH_KEX_ALGORITHMS} \
         -o HostKeyAlgorithms={SSH_KEY_ALGORITHMS} \
         -o PubkeyAcceptedAlgorithms={SSH_KEY_ALGORITHMS} \
         -o Ciphers={SSH_CIPHERS} \
         \"$USER@127.0.0.1\" /bin/echo TD-SSH-ROUNDTRIP 2>&1) || \
         {{ echo \"td-ssh: loopback command failed: $o\"; exit 1; }}; \
         [ \"$o\" = TD-SSH-ROUNDTRIP ] || \
         {{ echo \"td-ssh: unexpected loopback output: $o\"; exit 1; }}'; then \
         [ \"$ms\" = 1 ] || {{ echo {SSHD_MARKER}; ms=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'u=1; /bin/td-util --list >/dev/null 2>&1 || \
         {{ echo \"td-util: --list failed\"; u=0; }}; \
         {find_probe}{td_util_probes}[ \"$u\" = 1 ]'; then \
         [ \"$mtu\" = 1 ] || {{ echo {TD_UTIL_RUNTIME_MARKER}; mtu=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'i=1; e=; /bin/td-init --list >/dev/null 2>&1 || \
         {{ echo \"td-init: --list failed\"; i=0; }}; \
         {td_init_probes}{zram_swap_probe}[ \"$i\" = 1 ]'; then \
         [ \"$mti\" = 1 ] || {{ echo {TD_INIT_RUNTIME_MARKER}; mti=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         '{td_login_probe}' && {td_login_exec_as_probe}; then \
         [ \"$mtl\" = 1 ] || {{ echo {TD_LOGIN_RUNTIME_MARKER}; mtl=1; }}; else healthy=0; fi; \
         if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         '{td_txt_probes}[ \"$t\" = 1 ]'; then \
         [ \"$mtt\" = 1 ] || {{ echo {TD_TXT_RUNTIME_MARKER}; mtt=1; }}; else healthy=0; fi; \
         {busd_probe}[ \"$msk\" = 1 ] || healthy=0; \
         [ \"$mtj\" = 1 ] || healthy=0; \
         [ \"$mtk\" = 1 ] || healthy=0; \
         [ \"$mts\" = 1 ] || healthy=0; \
         if [ \"$healthy\" = 1 ] \
         {busd_ready}&& /bin/td-boot on-volume success /run/td-update \"$deployment\" >/run/td-success-id; then \
         if /bin/grep -q -F '{DEPLOY_INSTALL_CMDLINE_TOKEN}' /proc/cmdline; then \
         if ! /bin/td-boot on-volume {update} /run/td-update /run/td-volume \
         /run/td-volume/{idle_channel} >/run/td-idle-id; then \
         echo 'td-boot update failed on a channel with nothing in it'; healthy=0; \
         elif [ -s /run/td-idle-id ]; then \
         echo 'td-boot update named a deployment for an empty channel'; healthy=0; \
         elif ! /bin/td-boot on-volume {update} /run/td-update /run/td-volume \
         /run/td-volume/{channel} >/run/td-installed-id; then \
         echo 'td-boot update failed on the channel holding a bundle'; healthy=0; \
         elif ! [ -s /run/td-installed-id ]; then \
         echo 'td-boot update installed nothing from the channel holding a bundle'; \
         healthy=0; \
         else echo {SYSTEM_DEPLOY_INSTALL_MARKER}; \
         if ! /bin/td-boot on-volume rollback /run/td-update \
         \"$(/bin/cat /run/td-installed-id)\" \"$deployment\" >/run/td-rolled-id; then \
         echo 'td-boot rollback failed after the update installed a deployment'; \
         healthy=0; \
         elif ! /bin/grep -q -x -F \"$deployment\" /run/td-rolled-id; then \
         echo 'td-boot rollback did not return to the deployment that booted'; \
         healthy=0; \
         elif ! /bin/td-boot on-volume success /run/td-update \"$deployment\" \
         >/run/td-rolled-current; then \
         echo 'td-boot rollback printed an id without making it current'; healthy=0; \
         elif ! /bin/td-boot on-volume {update} /run/td-update /run/td-volume \
         /run/td-volume/{channel} >/run/td-reinstalled-id; then \
         echo 'td-boot update could not reinstall the deployment after a rollback'; \
         healthy=0; \
         elif ! /bin/grep -q -x -F -f /run/td-installed-id /run/td-reinstalled-id; then \
         echo 'the reinstall after a rollback named a different deployment'; healthy=0; \
         else echo {SYSTEM_DEPLOY_ROLLBACK_MARKER}; fi; fi; \
         fi; \
         if [ \"$healthy\" = 1 ]; then \
         echo {SYSTEM_BOOT_SUCCESS_MARKER}; \
         finish {HEALTH_RECORD_SUCCESS}; exit 0; fi; \
         fi; \
         n=$((n+1)); /bin/td-util sleep 1; \
         done\n\
         fail\n",
    )
}

/// The failed-candidate watchdog, and the SECOND thing on this image that decides to reboot.
/// Like the greeter wrapper it asks td-svc rather than resetting the machine itself, so the
/// ordered teardown happens once, in one place; `reboots_run_the_teardown_first` holds that
/// invariant over all generated scripts.
fn build_bootfail() -> String {
    format!(
        "#!/bin/sh\n\
         set -f\n\
         /bin/grep -q -F '{BOOT_FAIL_TARGET_CMDLINE_TOKEN}' /proc/cmdline || exit 0\n\
         /bin/td-util test \"$(/bin/td-util cat /run/td-rootcheck-ok 2>/dev/null)\" = td-rootcheck-v1 || exit 1\n\
         wait={BOOT_FAIL_PARK_WAIT_SECS}\n\
         for token in $(/bin/td-util cat /proc/cmdline); do \
         case \"$token\" in {BOOT_SUCCESS_WAIT_CMDLINE_PREFIX}*) \
         wait=${{token#{BOOT_SUCCESS_WAIT_CMDLINE_PREFIX}}};; esac; done\n\
         case \"$wait\" in ''|*[!0-9]*|0) wait={BOOT_FAIL_PARK_WAIT_SECS};; esac\n\
         [ \"$wait\" -gt {BOOT_FAIL_PARK_WAIT_SECS} ] && wait={BOOT_FAIL_PARK_WAIT_SECS}\n\
         n=0\n\
         while [ \"$n\" -lt \"$wait\" ]; do \
         /bin/grep -q -x '{BOOT_FAIL_PARKED}' /run/td-boot-parked 2>/dev/null && \
         exec /bin/td-svc reboot >/dev/console 2>&1; \
         n=$((n+1)); /bin/td-util sleep 1; \
         done\n\
         echo 'td-boot: greeter park handshake timed out' >&2\n\
         exit 1\n"
    )
}

fn build_profile(sys: &SystemDef) -> String {
    // The login shell (td-sh, invoked as `-sh` by td-login) sources this. We print
    // the banner HERE via a literal here-doc rather than leaning on a `login` motd feature
    // — td-login has none, by design: printing files at a console is not the job of the
    // program that hands out credentials — and set a sane PATH/PS1.
    let mut s = String::new();
    // Just /bin — the store-native symlink farm. There is no /usr or /sbin in this image
    // (every /bin entry resolves into /td/store), so keep PATH honest and minimal.
    s.push_str("export PATH=/bin\n");
    if !sys.desktop() {
        // A server's login shells are td-sshd's sessions: no compositor
        // runtime to name, no greeter to report and no session to park.
        s.push_str("export PS1='\\u@\\h:\\w\\$ '\n");
        s.push_str("cat <<'__TD_MOTD__'\n");
        s.push_str(sys.motd);
        if !sys.motd.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("__TD_MOTD__\n");
        return s;
    }
    s.push_str(&format!("export XDG_RUNTIME_DIR=/run/user/{UI_UID}\n"));
    s.push_str(&format!("export WAYLAND_DISPLAY={WAYLAND_SOCKET}\n"));
    s.push_str("export PS1='\\u@\\h:\\w\\$ '\n");
    s.push_str(&format!(
        "if /bin/grep -q -F '{BOOT_FAIL_TARGET_CMDLINE_TOKEN}' /proc/cmdline; then \
         exec /bin/sh -c 'cd / \
         || exit 1; \
         if ! /bin/td-util printf \"%s\\n\" {BOOT_FAIL_PARKED} > /run/td-boot-parked; then \
         echo \"td-boot: could not park greeter\" >&2; fi; \
         while :; do /bin/td-util sleep 300; done'; fi\n"
    ));
    // The terminal hand-over, checked where it actually happened. `login` chowns the
    // session's terminal to the user and chmods it 0600, and a FAILED hand-over is
    // deliberately not fatal (see td-login/threat-model/terminal.md) — the shell
    // already holds the descriptor, so the session works and every marker still
    // prints. That is exactly why it needs saying out loud somewhere.
    //
    // It lives HERE, in the login session, rather than in /etc/bootsuccess: the health
    // target runs as root and drops through `exec-primary`, whose terminal is not this one, and making it
    // wait for a greeter that may not have started yet would couple the deployment
    // transaction to a session with its own timing. A console diagnostic in the one
    // process that can see the answer is the honest trade; `greeter_checks_the_login_
    // terminal_was_handed_over` asserts this is here.
    //
    // A subshell, because `set -f` in a sourced profile would persist into the
    // operator's interactive shell. `ls -ln` fields: mode, links, uid, gid.
    if let Some(user) = sys.users.iter().find(|user| user.name == sys.autologin) {
        s.push_str(&format!(
            "(t=$(/bin/tty 2>/dev/null); [ -n \"$t\" ] || exit 0; set -f; \
             set -- $(/bin/ls -ln \"$t\" 2>/dev/null); \
             [ \"$1\" = crw------- ] && [ \"$2\" = 1 ] && [ \"$3\" = {uid} ] && [ \"$4\" = {gid} ] || \
             echo \"td-login: login terminal $t is not 0600 {uid}:{gid} (got $1 $3:$4)\")\n",
            uid = user.uid,
            gid = user.gid
        ));
    }
    s.push_str("cat <<'__TD_MOTD__'\n");
    s.push_str(sys.motd);
    if !sys.motd.ends_with('\n') {
        s.push('\n');
    }
    s.push_str("__TD_MOTD__\n");
    // The greeter has been reached (login chain ran, shell live) — the primary success
    // line the qemu-boot-system oracle keys on.
    s.push_str(&format!("echo {GREETER_MARKER}\n"));
    // The wizard oracle drives a live session for as long as its script
    // takes, and only the wizard's restart ends it: the greeter parks rather
    // than let a live boot's settled health transaction reboot the machine
    // under it.
    s.push_str(&format!(
        "case \" $(/bin/td-util cat /proc/cmdline) \" in *\" {SETUP_INPUT_CMDLINE_TOKEN} \"*) \
         while :; do /bin/td-util sleep 300; done;; esac\n"
    ));
    // Autotest waits for the independent root-owned health transaction.
    s.push_str(&format!(
        "if /bin/grep -q -F '{AUTOTEST_CMDLINE_TOKEN}' /proc/cmdline 2>/dev/null; then \
         set -f; wait=0; for token in $(/bin/td-util cat /proc/cmdline); do \
         case \"$token\" in {BOOT_SUCCESS_WAIT_CMDLINE_PREFIX}*) \
         wait=${{token#{BOOT_SUCCESS_WAIT_CMDLINE_PREFIX}}};; esac; done; \
         case \"$wait\" in ''|*[!0-9]*|0) wait=1;; esac; \
         input_required=0; case \" $(/bin/td-util cat /proc/cmdline) \" in \
         *\" {firefox_input_cmdline_token} \"*) input_required=1;; esac; \
         n=0; firefox_wait=0; while [ \"$n\" -lt \"$wait\" ]; do \
         status=$(/bin/td-util cat {HEALTH_RECORD} 2>/dev/null); \
         firefox=$(/bin/td-util cat {firefox_evidence_path} 2>/dev/null); \
         firefox_complete=$(/bin/td-util cat {firefox_completion_path} 2>/dev/null); \
         input_ok=1; if [ \"$input_required\" = 1 ]; then input_ok=0; \
         input=$(/bin/td-util cat {firefox_input_completion_path} 2>/dev/null); \
         [ \"$input\" = {firefox_input_completion} ] && input_ok=1; fi; \
         [ \"$status\" = {HEALTH_RECORD_SUCCESS} ] && [ \"$firefox\" = {firefox_evidence} ] && \
         [ \"$firefox_complete\" = {firefox_completion} ] && [ \"$input_ok\" = 1 ] && [ -f {SANDBOX_COMPLETION_PATH} ] && break; \
         if [ \"$status\" = {HEALTH_RECORD_SUCCESS} ]; then \
         firefox_wait=$((firefox_wait+1)); \
         [ \"$firefox_wait\" -ge {firefox_greeter_wait} ] && break; fi; \
         [ \"$status\" = {HEALTH_RECORD_FAILURE} ] && break; \
         n=$((n+1)); /bin/td-util sleep 1; done; \
         exit 0; fi\n",
        firefox_evidence = FIREFOX_EVIDENCE,
        firefox_evidence_path = FIREFOX_EVIDENCE_PATH,
        firefox_completion = FIREFOX_COMPLETION,
        firefox_completion_path = FIREFOX_COMPLETION_PATH,
        firefox_input_cmdline_token = FIREFOX_INPUT_CMDLINE_TOKEN,
        firefox_input_completion = FIREFOX_INPUT_COMPLETION,
        firefox_input_completion_path = FIREFOX_INPUT_COMPLETION_PATH,
        firefox_greeter_wait = APPLICATION_GREETER_WAIT_ITERATIONS,
    ));
    s
}

/// The sysinit network bring-up glue, run AS ROOT once at boot. `td-netd up`
/// autodetects the link, DHCP-configures it, and writes resolv.conf + hosts (a
/// NIC-less boot is a clean no-op). Under the `NETTEST_CMDLINE_TOKEN` the headless
/// `native-boot-net` oracle appends, it additionally self-tests the stack — resolve
/// the default host via the DHCP-provided nameserver, TCP-reach it, then run an
/// unprivileged Git HTTPS query with the installed CA trust — printing the four
/// net markers on ttyS0. Off the token (normal boot, or the `-nic none`
/// `qemu-boot-system` oracle) the link still comes up but no marker is printed.
///
/// One `td-netd up`: `$up` records whether it configured the link so NET_UP is
/// asserted only on real success (a DHCP timeout drops the marker and reds the
/// oracle rather than false-passing). `-F`: the token is a fixed string, matched
/// literally (the `.` must not act as a regex wildcard), mirroring build_profile.
fn build_netup() -> String {
    format!(
        "#!/bin/sh\n\
         if /bin/td-netd up; then up=1; else up=0; fi\n\
         if /bin/grep -q -F '{NETTEST_CMDLINE_TOKEN}' /proc/cmdline 2>/dev/null; then \
         [ \"$up\" = 1 ] && echo {SYSTEM_NET_UP_MARKER}; \
         /bin/td-netd resolve {NETTEST_DEFAULT_HOST} && echo {SYSTEM_NET_RESOLVE_MARKER}; \
         /bin/td-netd reach {NETTEST_DEFAULT_HOST} {NETTEST_DEFAULT_PORT} && echo {SYSTEM_NET_REACH_MARKER}; \
         {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
         'HOME=/tmp/td-git-net-home; export HOME; \
         XDG_CONFIG_HOME=/tmp/td-git-net-xdg; export XDG_CONFIG_HOME; \
         GIT_CONFIG_GLOBAL=/dev/null; export GIT_CONFIG_GLOBAL; \
         GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM; \
         GIT_TERMINAL_PROMPT=0; export GIT_TERMINAL_PROMPT; \
         GIT_HTTP_LOW_SPEED_LIMIT=1; export GIT_HTTP_LOW_SPEED_LIMIT; \
         GIT_HTTP_LOW_SPEED_TIME=10; export GIT_HTTP_LOW_SPEED_TIME; \
         GIT_SSL_CAINFO=/etc/ssl/certs/ca-certificates.crt; export GIT_SSL_CAINFO; \
         /bin/rm -rf \"$HOME\" \"$XDG_CONFIG_HOME\" && \
         /bin/mkdir -p \"$HOME\" \"$XDG_CONFIG_HOME\" || exit 1; \
         r=$(/bin/git ls-remote {GIT_HTTPS_TEST_URL} HEAD) && \
         set -- $r && [ \"$#\" = 2 ] && [ \"${{#1}}\" = 40 ] && [ \"$2\" = HEAD ] && \
         /bin/curl -fsSL --proto =https -m 60 -o /dev/null \"{GIT_HTTPS_TEST_URL}/info/refs?service=git-upload-pack\"' && \
         echo {GIT_HTTPS_RUNTIME_MARKER}; \
         fi\n"
    )
}

fn build_os_release(sys: &SystemDef) -> String {
    format!(
        "NAME=\"{name}\"\nID={name}\nPRETTY_NAME=\"{name}\"\nVARIANT_ID={profile}\n",
        name = sys.os_name,
        profile = sys.stem,
    )
}

/// Whether a mutable `/etc` file's real bytes have to survive a reboot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Rebuilt from nothing every boot by its owner, so the target lives on the
    /// `/run` tmpfs and is absent at the start of each boot.
    Volatile,
    /// Per-machine identity on the persistent Btrfs `@var` subvolume. Minted once
    /// by `/bin/td-firstboot` and thereafter never rewritten.
    Persistent,
    /// A user choice seeded by td-install. Absence means no choice; updates
    /// retain it, and the application reader validates a present value.
    OptionalPersistent,
}

/// One reviewed hole in the immutable `/etc`.
///
/// `/etc` is deployment-owned content inside the read-only erofs image, and
/// `SYSTEM_ETC_RO_MARKER` is the boot-time assertion that it rejects writes even
/// from root. A writable `/etc` overlay would retire that assertion for the WHOLE
/// directory in exchange for mutability in a handful of files. So each mutable file
/// is instead one symlink out of `/etc` into writable state, named here with its
/// owner and the reason it cannot be image content — and this table is the only way
/// to add another: the staging steps and `shape_check` are both generated from it,
/// and the shape check additionally proves that no OTHER entry under `/etc` is a
/// symlink, because the invariant is only as strong as the list of holes in it.
///
/// `/home` and `/root` are NOT here: those are whole directories rather than
/// config, and they are staged separately (see `real_root_steps`).
struct MutableEtc {
    /// Path under `/etc` — the stable name every reader uses.
    etc: &'static str,
    /// Absolute symlink target: under `/run` for `Volatile`, under `/var/lib/td`
    /// for both persistent classes, seeded by td-firstboot or td-install.
    target: &'static str,
    state: State,
    /// Who writes the target, and why this cannot be image content. The reason has
    /// to be that the content differs PER MACHINE or PER BOOT; anything that can be
    /// identical everywhere belongs in the image, where it is immutable.
    why: &'static str,
}

/// td-firstboot's state directory, which every `Persistent` target above is under.
/// Test-only because the targets are `const` literals (there is no const `format!`)
/// — its whole job is to be the thing
/// `firstboot_and_the_mutable_etc_table_agree_on_every_path` checks the table and
/// that crate's own source against.
#[cfg(test)]
const STATE_DIR: &str = "/var/lib/td";

/// A name under the read-only `/etc` that points INTO the store.
///
/// The opposite of `MUTABLE_ETC` in every respect that matters: the target is
/// image content rather than per-machine state, so the symlink resolves at
/// build time rather than dangling, and it must never be written to. It
/// exists because some readers only know one path — ncurses looks a terminal
/// up under `TERMINFO`, and the store path a package lands at is content
/// addressed and so cannot be spelled in an environment variable.
struct ImmutableEtc {
    /// Path under `/etc` — the stable name the reader knows.
    etc: &'static str,
    /// Absolute symlink target inside the store.
    target: &'static str,
    /// Which reader only knows the `/etc` name, and why the store path cannot
    /// be given to it directly.
    why: &'static str,
    /// Whether only the desktop packs the target.
    desktop_only: bool,
}

/// The `IMMUTABLE_ETC` entries `sys` packs.
fn immutable_etc(sys: &SystemDef) -> Vec<&'static ImmutableEtc> {
    IMMUTABLE_ETC
        .iter()
        .filter(|entry| sys.desktop() || !entry.desktop_only)
        .collect()
}

const IMMUTABLE_ETC: &[ImmutableEtc] = &[
    ImmutableEtc {
        etc: "zoneinfo",
        target: "{in:tzdata}/share/zoneinfo",
        why: "The installer settings consumer needs a stable zoneinfo \
              path because its binary cannot name a content-addressed data hash",
        desktop_only: false,
    },
    ImmutableEtc {
        etc: "terminfo",
        target: "{in:td-term-terminfo}/share/terminfo",
        why: "ncurses resolves TERM through TERMINFO, and td-term hands its child \
              TERMINFO=/etc/terminfo because a content-addressed store path is not \
              a name any child could have been given",
        desktop_only: false,
    },
    ImmutableEtc {
        etc: "ssl/certs/ca-certificates.crt",
        target: "{in:ca-certificates}/share/ca-certificates/ca-bundle.crt",
        why: "The Git HTTP transport and td-curl need this CA bundle path, \
              while the pinned Mozilla extract remains immutable store content",
        desktop_only: false,
    },
    ImmutableEtc {
        etc: "fonts/jetbrains-mono-nerd",
        target: "{in:jetbrains-mono-nerd-font}/share/fonts/jetbrains-mono-nerd",
        why: "td-ui programs read their outline face by a fixed name, which a \
              jailed program under static-runtime spells the same way; a \
              content-addressed store path is neither",
        desktop_only: true,
    },
    ImmutableEtc {
        etc: "fonts/noto",
        target: "{in:noto-fonts}/share/fonts/noto",
        why: "td-ui programs read their proportional faces by a fixed name, \
              which a jailed program under static-runtime spells the same way; \
              a content-addressed store path is neither",
        desktop_only: true,
    },
];

const MUTABLE_ETC: &[MutableEtc] = &[
    MutableEtc {
        etc: "hostname",
        target: "/var/lib/td/hostname",
        state: State::Persistent,
        why:
            "td-install saves the chosen hostname; td-firstboot supplies a default only when absent",
    },
    MutableEtc {
        etc: "timezone",
        target: "/var/lib/td/timezone",
        state: State::OptionalPersistent,
        why: "td-install records an explicit offline timezone choice; absent means \
              no choice and td-jail keeps the application's existing UTC default",
    },
    MutableEtc {
        etc: "localtime",
        target: "/var/lib/td/localtime",
        state: State::OptionalPersistent,
        why: "td-time publishes validated TZif data for the selected timezone",
    },
    MutableEtc {
        etc: "resolv.conf",
        target: "/run/resolv.conf",
        state: State::Volatile,
        why: "td-netd writes this boot's DHCP-supplied nameservers",
    },
    MutableEtc {
        etc: "hosts",
        target: "/run/hosts",
        state: State::Volatile,
        why: "td-netd writes this boot's own address mapping",
    },
    MutableEtc {
        etc: "machine-id",
        target: "/var/lib/td/machine-id",
        state: State::Persistent,
        why: "one image boots many machines; a baked id would make them all the same machine",
    },
    MutableEtc {
        etc: "ssh/ssh_host_ed25519_key",
        target: "/var/lib/td/ssh/ssh_host_ed25519_key",
        state: State::Persistent,
        why: "a baked host key is a host identity every holder of the image can impersonate",
    },
    MutableEtc {
        etc: "ssh/ssh_host_ed25519_key.pub",
        target: "/var/lib/td/ssh/ssh_host_ed25519_key.pub",
        state: State::Persistent,
        why: "the fingerprint an operator pins, re-derived from the per-machine private key",
    },
    MutableEtc {
        etc: "ssh/authorized_keys",
        target: SSHD_AUTHORIZED_KEYS_STATE,
        state: State::Persistent,
        why: "sshd's persistent AuthorizedKeysFile, which admits no account on a td image \
              (td-login/TOKEN-LOGIN.md, \"SSH\"); per-machine so that keys an older \
              deployment that does not lock root would honour as root's belong to the machine, never the image, \
              and are removed without a rebuild",
    },
];

// Required early-boot output; sshd never falls back to an optional config.
const SSHD_CONFIG: &str = "/run/td-sshd.conf";
const SSHD_AUTHORIZED_KEYS_STATE: &str = "/var/lib/td/ssh/authorized_keys";
const QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY: &str = "/var/lib/td-test/root-ssh-refusal-key";

/// td-ssh's one suite (td-ssh/DESIGN.md §2), which the health probes' client
/// names so that nothing else can pass; td-sshd has no keyword for it.
const SSH_KEX_ALGORITHMS: &str = "mlkem768x25519-sha256,curve25519-sha256";
const SSH_KEY_ALGORITHMS: &str = "ssh-ed25519";
const SSH_CIPHERS: &str = "chacha20-poly1305@openssh.com";

/// The suite and every disabled feature are compiled into td-ssh, so the system
/// file holds the one choice that remains.
fn build_ssh_config() -> String {
    "HashKnownHosts yes\n".to_string()
}

/// What the jail evidence's client runs as its `SSH_ASKPASS`, and where the
/// verdict goes: its stdout is the answer to the host key question.
const SSHD_JAIL_PROBE: &str = "/run/td-sshd-jail-probe";
const SSHD_JAIL_VERDICT: &str = "/run/td-sshd-jail-verdict";
/// A second apart, within what the client's question waits: the transient a concurrent
/// connection shows lasts far less, and one that stays is a jail that did not close.
const SSHD_JAIL_RESCANS: u32 = 4;

/// td-ssh/DESIGN.md §9's marker. A client that does not yet trust the host asks
/// about its key after the exchange and before authentication, so while the
/// question is open the connection's pre-auth worker is alive, jailed and
/// waiting. The probe, as that question's askpass, reads every process's status,
/// a process that has gone costing only its own line, and answers no. A concurrent
/// connection's stage between the switch and the filter shows what a real hole would,
/// and this port is open to anyone, so a bad reading has to stay bad across rescans
/// before it can roll a boot back.
fn sshd_jail_evidence() -> String {
    let probe = format!(
        "scan() {{ set +f; procs=$(/bin/td-util printf \"%s\\n\" /proc/[0-9]*/status); set -f; \
         workers=0; bad=; \
         for f in $procs; do \
         st=$(/bin/td-util cat \"$f\" 2>/dev/null) || continue; \
         case \"$st\" in *\"Uid:\t{uid}\t{uid}\t{uid}\t{uid}\"*) ;; *) continue;; esac; \
         workers=$((workers+1)); \
         case \"$st\" in *\"Seccomp:\t2\"*) ;; *) bad=\"$bad $f:seccomp\";; esac; \
         case \"$st\" in *\"NoNewPrivs:\t1\"*) ;; *) bad=\"$bad $f:no_new_privs\";; esac; \
         case \"$st\" in *\"Gid:\t{gid}\t{gid}\t{gid}\t{gid}\"*) ;; *) bad=\"$bad $f:gid\";; esac; \
         case \"$st\" in *\"Groups:\t{gid} \n\"*) ;; *) bad=\"$bad $f:groups\";; esac; \
         root=$(/bin/td-util readlink \"${{f%/status}}/root\" 2>/dev/null); \
         [ \"$root\" = {SSHD_PRIVSEP_PATH} ] || bad=\"$bad $f:root\"; \
         done; }}; \
         scan; tries=0; \
         while [ -n \"$bad\" ] && [ \"$tries\" -lt {SSHD_JAIL_RESCANS} ]; do \
         /bin/td-util sleep 1; scan; tries=$((tries+1)); done; \
         /bin/td-util printf \"workers=%s bad=%s\\n\" \"$workers\" \"$bad\" > {SSHD_JAIL_VERDICT}; \
         echo no",
        uid = SSHD_PRIVSEP_UID,
        gid = SSHD_PRIVSEP_GID,
    );
    format!(
        "/bin/rm -f {SSHD_JAIL_PROBE} {SSHD_JAIL_VERDICT}\n\
         /bin/td-util printf '%s\\n' '#!/bin/sh' '{probe}' > {SSHD_JAIL_PROBE} || fail\n\
         /bin/chmod 0700 {SSHD_JAIL_PROBE} || fail\n\
         SSH_ASKPASS={SSHD_JAIL_PROBE} SSH_ASKPASS_REQUIRE=force /bin/ssh -F /dev/null \
         -i {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} -o IdentitiesOnly=yes \
         -o StrictHostKeyChecking=ask -o UserKnownHostsFile=/dev/null \
         -o GlobalKnownHostsFile=/dev/null -o ConnectTimeout=10 \
         -o ServerAliveInterval=5 -o ServerAliveCountMax=2 \
         root@127.0.0.1 /bin/true </dev/null >/dev/null 2>&1\n\
         jail=$(/bin/td-util cat {SSHD_JAIL_VERDICT} 2>/dev/null)\n\
         /bin/rm -f {SSHD_JAIL_PROBE} {SSHD_JAIL_VERDICT}\n\
         case \"$jail\" in \
         'workers=0 '*|'') echo \"td-sshd: no pre-auth worker to read: $jail\"; fail;; \
         *'bad=') ;; \
         *) echo \"td-sshd: a pre-auth worker is not jailed: $jail\"; fail;; esac\n\
         echo {SSHD_JAIL_MARKER}\n"
    )
}

/// Every parent directory needed by either `/etc` table, including intermediate
/// parents. The same list drives staging and the fail-closed directory and symlink
/// sweeps, so adding a nested immutable name cannot create an unchecked subtree.
fn etc_dirs(sys: &SystemDef) -> Vec<&'static str> {
    let mut dirs = Vec::new();
    for path in MUTABLE_ETC
        .iter()
        .map(|entry| entry.etc)
        .chain(immutable_etc(sys).into_iter().map(|entry| entry.etc))
    {
        for (index, _) in path.match_indices('/') {
            if let Some(dir) = path.get(..index) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

/// `/etc/mutable-state` describes writable-state symlinks and the separate
/// read-only account projections in an ordinary immutable image file.
///
/// The table above already decides the symlinks, so shipping it as text costs one
/// small file and answers, ON the machine, the question the design provokes: why is
/// this one file not immutable like the rest of `/etc`, and where do its writes go?
/// `shape_check` asserts every table entry appears here, so the answer cannot go
/// stale.
fn build_mutable_state() -> String {
    let mut s = String::from(
        "# Writable state reached through reviewed /etc symlinks.\n\
         #\n\
         # /etc is a read-only erofs directory (proved on each boot by /etc/rootcheck)\n\
         # and there is deliberately NO /etc overlay: each line below is one reviewed\n\
         # symlink out of it, so the set of mutable files is a fixed, auditable list\n\
         # rather than a whole writable directory.\n\
         # passwd and group may instead be read-only account projections\n\
         # prepared by td-firstboot from signed base tables and the saved username.\n\
         # Those two file binds preserve numeric identities and authentication fields.\n\
         # os-release may be a read-only bind that adds an assembled deployment's commit.\n\
         #\n\
         # volatile  = /run tmpfs, rebuilt every boot by td-netd\n\
         # persistent = /var Btrfs subvolume, minted once per machine by td-firstboot\n\
         # optional-persistent = /var state seeded only when explicitly chosen at installation\n\
         #\n\
         # <path>  <state>  <target>\n\
         #     why it cannot be image content\n",
    );
    for entry in MUTABLE_ETC {
        let state = match entry.state {
            State::Volatile => "volatile",
            State::Persistent => "persistent",
            State::OptionalPersistent => "optional-persistent",
        };
        s.push_str(&format!(
            "{}  {state}  {}\n    {}\n",
            entry.etc, entry.target, entry.why
        ));
    }
    s
}

fn build_application_config() -> String {
    crate::shared::TD_APPLICATION_CONFIG_TEXT.to_string()
}

fn application_etc_name(path: &'static str) -> &'static str {
    match path.strip_prefix("/etc/") {
        Some(name) => name,
        None => path,
    }
}

fn application_names(sys: &SystemDef) -> Vec<&'static str> {
    sys.applications
        .iter()
        .map(|application| application.name)
        .collect()
}

fn application_payload_inputs(sys: &SystemDef) -> Vec<&'static str> {
    let mut inputs: Vec<&str> = sys
        .applications
        .iter()
        .flat_map(|application| {
            std::iter::once(application.package)
                .chain(application.runtime_recipe.map(|_| application.runtime))
        })
        .collect();
    inputs.sort_unstable();
    inputs.dedup();
    inputs
}

/// What the image names as an application's runtime: its staged payload,
/// or the Flathub ref td-app fetches when no recipe builds it
/// (applications/updates.md#flathub-applications). A missing declaration falls back to the payload
/// form, which the tables step refuses as undeclared.
fn shipped_runtime(application: &ShippedApplication) -> String {
    match (
        application.runtime_recipe,
        td_engine::flathub_app::flathub_source(application.name),
    ) {
        (None, Some(source)) => source.runtime.exact_ref.to_string(),
        _ => format!("{{payload:{}}}", application.runtime),
    }
}

fn profiler_application_roots(sys: &SystemDef) -> String {
    let mut rows: Vec<_> = sys
        .applications
        .iter()
        .map(|application| {
            let package = (application.package_recipe)();
            // A Flathub ref is named as itself, foreign, and adds no root.
            let (runtime, provenance) = match application.runtime_recipe {
                Some(recipe) => {
                    let runtime = recipe();
                    (
                        format!("{}-{}", runtime.name, runtime.version),
                        runtime.is_foreign(),
                    )
                }
                None => (shipped_runtime(application), true),
            };
            format!(
                "{}\t{}-{}\t{}\t{runtime}\t{}\n",
                application.name,
                package.name,
                package.version,
                if package.is_foreign() {
                    "foreign"
                } else {
                    "source"
                },
                if provenance { "foreign" } else { "source" },
            )
        })
        .collect();
    rows.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    let mut table = String::from("td-profiler-application-roots-v1\n");
    for row in rows {
        table.push_str(&row);
    }
    table
}

/// QEMU-only trusted setup for Firefox's real NSS/TLS proof. The authority's
/// certificate, server identity and policy live on `/run`, so none survives a
/// boot or enters the installed browser's ordinary profile; the authority's
/// private key never leaves `td-test-https mint`.
fn build_firefox_tls_setup() -> String {
    format!(
        "#!/bin/sh\n\
         set -eu\n\
         case \" $(/bin/cat /proc/cmdline) \" in\n\
         *\" {autotest} \"*) :;;\n\
         *) exit 0;;\n\
         esac\n\
         /bin/td-netd loopback\n\
         root={root}\n\
         origin={origin}\n\
         umask 077\n\
         /bin/mkdir -p \"$origin\"\n\
         /bin/td-test-https mint \"$root\"\n\
         /bin/td-util printf '%s\\n' '{policy}' > \"$root/policies.json\"\n\
         /bin/td-util printf '%s\\n' '{document}' > \"$origin/content.html\"\n\
         /bin/td-util printf '%s\\n' '{soak_document}' > \"$origin/content-alt.html\"\n\
         /bin/td-util printf '%s\\n' '{download}' > \"$origin/download.txt\"\n\
         /bin/td-util chmod 0444 \"$root/ca.pem\" \"$root/policies.json\" \
           \"$root/server.pem\" \"$origin/content.html\" \
           \"$origin/content-alt.html\" \"$origin/download.txt\"\n\
         /bin/td-util chmod 0400 \"$root/server.key\"\n\
         /bin/chown {ui_uid}:{ui_gid} \"$root/server.key\"\n\
         /bin/td-util chmod 0755 \"$root\"\n\
         /bin/td-util chmod 0555 \"$origin\"\n\
         case \" $(/bin/cat /proc/cmdline) \" in\n\
         *\" {audit} \"*)\n\
           case \" $(/bin/cat /proc/cmdline) \" in\n\
           *\" {firefox_input} \"*) :;;\n\
           *) exit 1;;\n\
           esac\n\
           case \" $(/bin/cat /proc/cmdline) \" in\n\
           *\" {kernel_audit} \"*) :;;\n\
           *) exit 1;;\n\
           esac\n\
           case \" $(/bin/cat /proc/cmdline) \" in\n\
           *\" {audit_backlog} \"*) :;;\n\
           *) exit 1;;\n\
           esac\n\
           case \" $(/bin/cat /proc/cmdline) \" in\n\
           *\" {audit_log_buffer} \"*) :;;\n\
           *) exit 1;;\n\
           esac\n\
           /bin/td-util printf '%s\\n' 0 > /proc/sys/kernel/printk_ratelimit\n\
           [ \"$(/bin/cat /proc/sys/kernel/printk_ratelimit)\" = 0 ] || exit 1\n\
           /bin/td-util printf '%s\\n' {audit_console_loglevel} > /proc/sys/kernel/printk\n\
           set -- $(/bin/cat /proc/sys/kernel/printk)\n\
           [ \"$1\" = {audit_console_loglevel} ] || exit 1\n\
           {seccomp_probe} --audit-marker begin || exit 1;;\n\
         *) :;;\n\
         esac\n",
        autotest = AUTOTEST_CMDLINE_TOKEN,
        root = FIREFOX_TLS_ROOT,
        origin = FIREFOX_TLS_ORIGIN,
        policy = FIREFOX_TLS_POLICY.trim_end(),
        document = FIREFOX_HTTPS_DOCUMENT,
        soak_document = FIREFOX_HTTPS_SOAK_DOCUMENT,
        download = FIREFOX_DOWNLOAD_FIXTURE,
        ui_uid = UI_UID,
        ui_gid = UI_GID,
        firefox_input = FIREFOX_INPUT_CMDLINE_TOKEN,
        audit = FIREFOX_AUDIT_CMDLINE_TOKEN,
        kernel_audit = KERNEL_AUDIT_CMDLINE_TOKEN,
        audit_backlog = FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN,
        audit_log_buffer = FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN,
        audit_console_loglevel = FIREFOX_AUDIT_CONSOLE_LOGLEVEL,
        seccomp_probe = FIREFOX_SECCOMP_PROBE_PATH,
    )
}

/// The guest-local origin listens on IPv4 loopback only. `serve` returns only
/// on a setup error, and exec makes its exit the service's.
fn build_firefox_tls_origin() -> String {
    format!(
        "#!/bin/sh\n\
         set -eu\n\
         case \" $(/bin/cat /proc/cmdline) \" in\n\
         *\" {autotest} \"*) :;;\n\
         *) exit 0;;\n\
         esac\n\
         exec /bin/td-test-https serve --listen 127.0.0.1:8443 \
           --cert {root}/server.pem --key {root}/server.key --root {origin}\n",
        autotest = AUTOTEST_CMDLINE_TOKEN,
        origin = FIREFOX_TLS_ORIGIN,
        root = FIREFOX_TLS_ROOT,
    )
}

fn build_firefox_tls_ready() -> String {
    format!(
        "#!/bin/sh\n\
         set -eu\n\
         case \" $(/bin/cat /proc/cmdline) \" in\n\
         *\" {autotest} \"*) :;;\n\
         *) exit 0;;\n\
         esac\n\
         exec /bin/td-test-https probe --connect 127.0.0.1:8443 \
           --server-name localhost --ca {root}/ca.pem \
           --path /content.html --expect TD-FIREFOX-HTTPS-CONTENT-V1\n",
        autotest = AUTOTEST_CMDLINE_TOKEN,
        root = FIREFOX_TLS_ROOT,
    )
}

/// The v1 row: the session owner may perform every v1 operation. td-authd
/// consults it before any prompt.
fn build_elevation_table() -> String {
    format!(
        "td-elevation-v1\n{UI_UID}\tdeploy-rollback\tset-hostname\tdeploy-publish\tmanage-time\tenroll-admin-key\tmanage-volumes\treplace-publisher\tadmin-update\tsignal-processes\n"
    )
}

fn build_principals(sys: &SystemDef) -> String {
    let mut text = format!(
        "td-principals-v1\nsession\t{UI_UID}\t{COMPOSITOR_RESERVED_UID}\t{BROKER_RESERVED_UID}\t{PORTAL_RESERVED_UID}\n"
    );
    // An active notebook needs its account, which only the desktop ships.
    if sys.desktop() {
        text.push_str(&format!("notebook\t{UI_UID}\t{NOTEBOOK_RESERVED_UID}\n"));
    }
    // No application row: an application's account is the workload account
    // ledger's, which firstboot seeds with the carried rows.
    text
}

/// Each shipped application's declaration: its name, whether it runs as the
/// session's human or its own account, and the bus names it may own. No
/// uid: an own account's uid is the workload account ledger's.
fn build_bus_application_policy(sys: &SystemDef) -> Result<String, String> {
    let mut rules = Vec::new();
    for application in sys.applications {
        let recipe = (application.package_recipe)();
        let permissions = recipe
            .application_permissions
            .ok_or_else(|| format!("{} has no application permissions", application.name))?;
        let owned = permissions
            .session_bus()
            .filter(|(_, access)| *access == td_engine::permissions::BusAccess::Own)
            .map(|(name, _)| name.to_string())
            .collect();
        rules.push(bus_application_policy::Declaration {
            application: application.name.into(),
            class: application.class,
            owned,
        });
    }
    bus_application_policy::Declarations::new(UI_UID, rules).map(|policy| policy.to_tsv())
}

/// The generated /etc files (config + the login-glue and boot-check scripts). `exec`
/// marks the ones getty/init reference as executables. Shared by the real-root staging
/// (written under `{root}/real-root/etc`) and the shape check (which asserts they landed).
fn etc_files(sys: &SystemDef) -> Result<Vec<(&'static str, String, bool)>, String> {
    if !sys.desktop() {
        return Ok(server_etc_files(sys));
    }
    Ok(vec![
        (
            application_etc_name(BUS_APPLICATION_POLICY),
            build_bus_application_policy(sys)?,
            false,
        ),
        ("passwd", build_passwd(sys), false),
        (
            application_etc_name(PRINCIPALS_PATH),
            build_principals(sys),
            false,
        ),
        (
            application_etc_name(ELEVATION_TABLE),
            build_elevation_table(),
            false,
        ),
        ("group", build_group(sys), false),
        ("hostname-default", format!("{}\n", sys.hostname), false),
        ("os-release", build_os_release(sys), false),
        (
            td_portal_settings_etc_name(),
            TD_PORTAL_SETTINGS.to_string(),
            false,
        ),
        ("ssh/ssh_config", build_ssh_config(), false),
        ("mutable-state", build_mutable_state(), false),
        (
            application_etc_name(APPLICATION_CONFIG),
            build_application_config(),
            false,
        ),
        (
            application_etc_name(PROFILER_APPLICATION_ROOTS),
            profiler_application_roots(sys),
            false,
        ),
        ("inittab", build_inittab(sys), false),
        (td_svc_conf_etc_name(), build_td_svc_conf(sys), false),
        ("profile", build_profile(sys), false),
        // Executable glue (mode 0755): getty execs autologin; init respawns tty-session
        // and runs rootcheck at sysinit. They live in /etc so /bin stays a pure
        // store-symlink farm.
        ("autologin", build_autologin(sys)?, true),
        ("tty-session", build_tty_session(), true),
        ("shutdown", build_shutdown(sys), true),
        (ROOTCHECK_ETC_NAME, build_rootcheck(sys), true),
        ("netup", build_netup(), true),
        ("firefox-tls-setup", build_firefox_tls_setup(), true),
        ("firefox-tls-origin", build_firefox_tls_origin(), true),
        ("firefox-tls-ready", build_firefox_tls_ready(), true),
        ("bootsuccess", build_bootsuccess(sys), true),
        ("bootfail", build_bootfail(), true),
    ])
}

/// The server's generated /etc: the desktop's set without the session, bus,
/// portal, application and elevation tables, the greeter's glue, the Firefox
/// fixtures and the failed-candidate park, none of which a server runs.
fn server_etc_files(sys: &SystemDef) -> Vec<(&'static str, String, bool)> {
    vec![
        ("passwd", build_passwd(sys), false),
        (
            application_etc_name(PRINCIPALS_PATH),
            build_principals(sys),
            false,
        ),
        ("group", build_group(sys), false),
        ("hostname-default", format!("{}\n", sys.hostname), false),
        ("os-release", build_os_release(sys), false),
        ("ssh/ssh_config", build_ssh_config(), false),
        ("mutable-state", build_mutable_state(), false),
        (
            application_etc_name(PROFILER_APPLICATION_ROOTS),
            profiler_application_roots(sys),
            false,
        ),
        // td-jail keeps its product mode: the file's presence is what
        // refuses `--host` and reserves `workspace` to td's account.
        (
            application_etc_name(APPLICATION_CONFIG),
            build_application_config(),
            false,
        ),
        ("inittab", build_inittab(sys), false),
        (td_svc_conf_etc_name(), build_td_svc_conf(sys), false),
        ("profile", build_profile(sys), false),
        ("shutdown", build_shutdown(sys), true),
        (ROOTCHECK_ETC_NAME, build_rootcheck(sys), true),
        ("netup", build_netup(), true),
        ("bootsuccess", build_bootsuccess(sys), true),
        (HEALTHWATCH_ETC_NAME, build_healthwatch(), true),
    ]
}

/// The server's failed-health reboot (td-svc/DESIGN.md §10, "Profiles").
const HEALTHWATCH_ETC_NAME: &str = "healthwatch";

/// The health transaction's record: bootsuccess writes one of the two values
/// on its way out, and the desktop session and the server's healthwatch read
/// it, so all three name it here. td-secret's login VM fixture
/// (`login_system_vm.rs`) reads it too, with its own literals.
const HEALTH_RECORD: &str = "/run/td-boot-success-ok";
const HEALTH_RECORD_SUCCESS: &str = "td-boot-success-v1";
const HEALTH_RECORD_FAILURE: &str = "td-boot-failure-v1";

/// Runs once bootsuccess has decided, whatever it decided: a recorded success
/// ends it, anything else asks td-svc to reboot, so an unacknowledged
/// candidate's boot, whose attempt td-boot consumed at selection, ends and
/// the next selection counts down until td-boot can fall back.
/// A server has no console to repair it from and no greeter to park.
fn build_healthwatch() -> String {
    format!(
        "#!/bin/sh\n\
         set -f\n\
         if [ \"$(/bin/td-util cat {HEALTH_RECORD} 2>/dev/null)\" = {HEALTH_RECORD_SUCCESS} ]; then \
         echo {SERVER_HEALTH_STEADY_MARKER}; exit 0; fi\n\
         echo {SERVER_HEALTH_REBOOT_MARKER}\n\
         exec /bin/td-svc reboot >/dev/console 2>&1\n"
    )
}

/// The login-key tier marker (td-login/TOKEN-LOGIN.md, "Deployments"): the
/// record versions td-secret's codec reads, `login_record.rs`'s `READS`, in
/// the marker's grammar. Only the deployment initramfs carries it, as
/// `/etc/td-login-tier`, mode 0444, 0:0; a test holds it to `READS`.
const LOGIN_TIER_MARKER: &str = "td-login-tier-v1 1\n";
/// The marker's bytes in build scratch, which the deployment spec packs.
const LOGIN_TIER_SOURCE: &str = "{root}/td-login-tier";

/// Which of the two structurally distinct boot phases a cpio is packed for. They carry
/// DISJOINT capabilities, and each one's absence from the other phase is asserted: the
/// selector kexecs (`/bin/td-kexec`) and never pivots, the deployment phase pivots
/// (`/bin/switch_root`) and never kexecs. A phase that carried both would let an initramfs
/// do something its /init has no branch for.
///
/// The line is drawn at the /bin NAME, not at the binary: since the `mount(2)` amendment
/// BOTH phases pack td-init, because both mount devtmpfs and proc before doing anything
/// else. Only the deployment phase links `switch_root` to it — the pivot is the
/// capability the selector must not have — and the same test that pins it pins the
/// selector's `bin/switch_root` absent. `losetup` and `mknod` are in both: the
/// deployment binds its verified root, and the installed selector's staged-update
/// commit binds `current`'s root.erofs read-only to authenticate the staged pair
/// (td-install/ENCRYPTION.md "Selector update").
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Selector,
    Deployment,
}

/// A gen_init_cpio spec for one of the two structurally distinct boot phases.
fn build_initramfs_spec(init: &str, phase: Phase) -> String {
    let mut s = String::new();
    // Both phases discover the volume through sysfs. The selected phase also
    // reads back the root loop's read-only state through sysfs.
    for d in [
        "/dev",
        "/proc",
        "/run",
        "/sys",
        "/sysroot",
        "/td",
        "/td/store",
    ] {
        s.push_str(&format!("dir {d} 0755 0 0\n"));
    }
    s.push_str("dir /volume 0700 0 0\n");
    // The shell, at its content-addressed /td/store path, with the cpio's /bin/sh
    // pointing straight at it. This is td-sh, and busybox is NOT HERE: it was packed
    // into both initramfs images for this one symlink, so the flip does not merely
    // repoint /bin/sh, it takes the third-party multicall out of the boot path
    // altogether. td-sh is a static ET_EXEC with an empty runtime closure, which is
    // what lets it run here — nothing has mounted the real root yet, so a
    // dynamically-linked shell would be a kernel panic rather than a degraded boot.
    s.push_str("dir {in:td-sh} 0755 0 0\n");
    s.push_str("dir {in:td-sh}/bin 0755 0 0\n");
    s.push_str("file {in:td-sh}/bin/td-sh {in:td-sh}/bin/td-sh 0755 0 0\n");
    s.push_str("dir /bin 0755 0 0\n");
    s.push_str("slink /bin/sh {in:td-sh}/bin/td-sh 0777 0 0\n");
    s.push_str("dir {in:td-boot} 0755 0 0\n");
    s.push_str("dir {in:td-boot}/bin 0755 0 0\n");
    s.push_str("file {in:td-boot}/bin/td-boot {in:td-boot}/bin/td-boot 0755 0 0\n");
    s.push_str("slink /bin/td-boot {in:td-boot}/bin/td-boot 0777 0 0\n");
    // td-init, in BOTH phases: each /init mounts devtmpfs and proc as its first act, and
    // td-boot mounts the Btrfs volume through the same `/bin/mount`. td-init is a static
    // ET_EXEC with an empty runtime closure, which is what lets it run here at all — nothing
    // has mounted the real root yet, so a dynamically-linked mount would be a kernel panic
    // rather than a degraded boot.
    s.push_str("dir {in:td-init} 0755 0 0\n");
    s.push_str("dir {in:td-init}/bin 0755 0 0\n");
    s.push_str("file {in:td-init}/bin/td-init {in:td-init}/bin/td-init 0755 0 0\n");
    s.push_str("slink /bin/mount {in:td-init}/bin/td-init 0777 0 0\n");
    s.push_str("slink /bin/umount {in:td-init}/bin/td-init 0777 0 0\n");
    // The loop applet, and `mknod` for its node, in BOTH phases (D6): the
    // deployment /init binds the verified root with `td-boot root-loop`, and
    // the installed selector's staged-update commit binds `current`'s
    // root.erofs read-only to read its selector template, creating
    // /dev/loop0 first when devtmpfs has none.
    s.push_str("slink /bin/losetup {in:td-init}/bin/td-init 0777 0 0\n");
    s.push_str("slink /bin/mknod {in:td-init}/bin/td-init 0777 0 0\n");
    // td-util, for the same reason td-init is here: /init needs cat, printf, mkdir,
    // chmod, chown, ln, rm and sleep BEFORE the pivot, and uutils serves every one
    // of those names dynamically — against a closure no loader has been mounted for
    // yet. It is reached as `td-util <applet>`, not through /bin/<applet>, because
    // uutils owns those names on the real root and the farms are disjoint.
    s.push_str("dir {in:td-util} 0755 0 0\n");
    s.push_str("dir {in:td-util}/bin 0755 0 0\n");
    s.push_str("file {in:td-util}/bin/td-util {in:td-util}/bin/td-util 0755 0 0\n");
    s.push_str("slink /bin/td-util {in:td-util}/bin/td-util 0777 0 0\n");
    // The static td-luks (D6), in BOTH phases, at td-boot's
    // `/bin/{TD_LUKS}`: an installed selector opens a device-bound volume
    // after its release and takes the handoff's volume key with it, and
    // `td-boot on-volume mount-root` opens the volume with that key. Static,
    // so it runs before any root is mounted; its debug companion ships in
    // the real root with the package. The live selector carries it too,
    // since both selectors are the stock one, and never runs it.
    s.push_str("dir {in:td-luks} 0755 0 0\n");
    s.push_str("dir {in:td-luks}/bin 0755 0 0\n");
    s.push_str(&format!(
        "file {{in:td-luks}}/bin/{c} \
         {{in:td-luks}}/bin/{c} 0755 0 0\n",
        c = td_boot_protocol::TD_LUKS
    ));
    s.push_str(&format!(
        "slink /bin/{c} {{in:td-luks}}/bin/{c} 0777 0 0\n",
        c = td_boot_protocol::TD_LUKS
    ));
    match phase {
        Phase::Selector => {
            s.push_str("dir {in:td-kexec} 0755 0 0\n");
            s.push_str("dir {in:td-kexec}/bin 0755 0 0\n");
            s.push_str("file {in:td-kexec}/bin/td-kexec {in:td-kexec}/bin/td-kexec 0755 0 0\n");
            s.push_str("slink /bin/td-kexec {in:td-kexec}/bin/td-kexec 0777 0 0\n");
            // The installed selector's recovery flow reads the recovery key
            // and the reseal's confirmation through td-init's secret-line
            // (td-install/ENCRYPTION.md "Device-bound default"), and only
            // the selector has that flow; the live selector, the same
            // stock initramfs, carries the name and never runs it.
            s.push_str(&format!(
                "slink /bin/{} {{in:td-init}}/bin/td-init 0777 0 0\n",
                td_boot_protocol::SECRET_LINE_APPLET
            ));
            s.push_str(&format!(
                "slink /bin/{} {{in:td-init}}/bin/td-init 0777 0 0\n",
                td_boot_protocol::BOOT_MENU_APPLET
            ));
            // A staged selector update that `update` completes without a
            // predicted protector restarts the machine at once, so that its
            // owner is present for the warning boot (td-install/ENCRYPTION.md
            // "Selector update"). The deployment's /init never restarts.
            s.push_str(&format!(
                "slink /bin/{} {{in:td-init}}/bin/td-init 0777 0 0\n",
                td_boot_protocol::REBOOT_APPLET
            ));
        }
        // The pivot applet, and ONLY here. /init execs `/bin/switch_root`, and
        // the selector has no branch that enters a root: it kexecs. Carrying the
        // name there would give an initramfs a capability it has no branch for.
        Phase::Deployment => {
            // This static helper validates accounts and creates the primary home
            // before any reader starts and while the initramfs still has procfs.
            s.push_str("dir {in:td-firstboot} 0755 0 0\n");
            s.push_str("dir {in:td-firstboot}/bin 0755 0 0\n");
            s.push_str("file {in:td-firstboot}/bin/td-firstboot {in:td-firstboot}/bin/td-firstboot 0755 0 0\n");
            s.push_str("slink /bin/td-firstboot {in:td-firstboot}/bin/td-firstboot 0777 0 0\n");
            s.push_str("slink /bin/switch_root {in:td-init}/bin/td-init 0777 0 0\n");
            // Only a live boot's /init formats anything: its volatile volume on
            // /dev/ram0. Static, so it runs before any root is mounted; its
            // debug companion ships in the real root with the package. The
            // one td-btrfs ELF is the formatter by the name it is run as.
            s.push_str("dir {in:td-btrfs} 0755 0 0\n");
            s.push_str("dir {in:td-btrfs}/bin 0755 0 0\n");
            s.push_str("file {in:td-btrfs}/bin/td-btrfs {in:td-btrfs}/bin/td-btrfs 0755 0 0\n");
            s.push_str("slink /bin/mkfs.btrfs {in:td-btrfs}/bin/td-btrfs 0777 0 0\n");
            // The tier marker, read by td-authd's update consent and the
            // login worker through the deployment ID; nothing at boot reads it.
            s.push_str("dir /etc 0755 0 0\n");
            s.push_str(&format!(
                "file /etc/td-login-tier {LOGIN_TIER_SOURCE} 0444 0 0\n"
            ));
        }
    }
    s.push_str("nod /dev/console 0600 0 0 c 5 1\nnod /dev/kmsg 0600 0 0 c 1 11\n");
    s.push_str(&format!("file /init {{root}}/{init} 0755 0 0\n"));
    s
}

#[derive(Debug)]
enum RootError {
    Storage,
    Policy(String),
}

impl From<allocation::Error> for RootError {
    fn from(_: allocation::Error) -> Self {
        Self::Storage
    }
}
impl From<String> for RootError {
    fn from(reason: String) -> Self {
        Self::Policy(reason)
    }
}

/// Stage the REAL ROOT tree under `{root}/real-root` build scratch. The typed
/// PackErofs step later packs it into the deployment output. Uses typed steps (no shell): each
/// packaged multicall is copied to its /td/store path, /bin is a symlink farm into them
/// (the shell resolving to td-sh), /init is a symlink to td-init, /etc holds the generated
/// config, and the pseudo-fs + writable mountpoint dirs are created empty
/// (stage-1/init mount over them). `/home` and `/root`
/// are immutable symlinks into the writable `/var` mount; per-user ownership is fixed at
/// boot by `/etc/rootcheck`.
fn collect_root_steps(
    admission: &allocation::Alloc,
    mut steps: Vec<Step>,
    sys: &SystemDef,
) -> Result<Vec<Step>, RootError> {
    // Each declared applet contributes at least one symlink step.
    let applets = TD_SH_APPLETS.len()
        + TD_TXT_APPLETS.len()
        + TD_LOGIN_APPLETS.len()
        + TD_UTIL_APPLETS.len()
        + UUTILS_APPLETS.len();
    allocation::reserve_vec(admission, &mut steps, applets)?;
    let mut add = |step| allocation::push_in(admission, &mut steps, step);
    // Empty mountpoints and the immutable root-image skeleton. State directories are
    // created after /var is mounted, rather than hidden content packed into EROFS.
    for d in [
        "/dev",
        "/proc",
        "/sys",
        "/tmp",
        "/run",
        "/etc",
        "/bin",
        "/mnt",
        "/var",
        "/td",
        "/td/store",
    ] {
        add(Step::MkDir {
            path: format!("{{root}}/real-root{d}"),
        })?;
    }
    for (link, target) in [("/home", "var/home"), ("/root", "var/root")] {
        add(Step::Symlink {
            target: target.into(),
            link: format!("{{root}}/real-root{link}"),
        })?;
    }
    // td-netd is STATIC (empty runtime closure, like busybox), so copy its package
    // directly rather than through StageRuntimeClosure — scanning it as a runtime
    // root would mistake build-provenance strings for edges and pull its toolchain in.
    add(Step::CopyTree {
        from: "{in:td-netd}".into(),
        dest: "{root}/real-root{in:td-netd}".into(),
    })?;
    // td-boot is static and serves both initramfs selection and root-side
    // deployment transactions.
    add(Step::CopyTree {
        from: "{in:td-boot}".into(),
        dest: "{root}/real-root{in:td-boot}".into(),
    })?;
    // td-util is static too (ET_EXEC, empty closure — assert_static fail-closes on it),
    // so it copies directly rather than through StageRuntimeClosure.
    add(Step::CopyTree {
        from: "{in:td-util}".into(),
        dest: "{root}/real-root{in:td-util}".into(),
    })?;
    // td-txt is static too, and its empty closure matters for the same reason td-util's
    // does: /etc/rootcheck greps /proc/mounts to decide whether the root came up correctly,
    // so a text tool that needs a working runtime closure would be unusable exactly when the
    // machine is being asked to prove it has one.
    add(Step::CopyTree {
        from: "{in:td-txt}".into(),
        dest: "{root}/real-root{in:td-txt}".into(),
    })?;
    add(Step::CopyTree {
        from: "{in:td-sh}".into(),
        dest: "{root}/real-root{in:td-sh}".into(),
    })?;
    // td-init likewise — and here the empty closure is load-bearing rather than merely
    // convenient: this same binary is /init (PID 1) and the initramfs pivot, both of which
    // run where no dynamic loader is reachable.
    add(Step::CopyTree {
        from: "{in:td-init}".into(),
        dest: "{root}/real-root{in:td-init}".into(),
    })?;
    // td-firstboot is static too, and here the empty closure matters for the same
    // reason it does for td-util: this runs at sysinit on a machine with no identity
    // yet, and a provisioning tool that needs a working closure cannot report why
    // the machine has none.
    add(Step::CopyTree {
        from: "{in:td-firstboot}".into(),
        dest: "{root}/real-root{in:td-firstboot}".into(),
    })?;
    // td-ssh is static like td-netd: copied directly, since scanning it as a
    // runtime root would mistake build-provenance strings for edges.
    add(Step::CopyTree {
        from: "{in:td-ssh}".into(),
        dest: "{root}/real-root{in:td-ssh}".into(),
    })?;
    // Both live installers use the disk installation authority.
    {
        add(Step::CopyTree {
            from: "{in:td-authd}".into(),
            dest: "{root}/real-root{in:td-authd}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-authd}/bin/td-authd".into(),
            link: "{root}/real-root/bin/td-authd".into(),
        })?;
    }
    // td-login the same way, and for the same reason as td-util plus one of its own: a
    // `login` that cannot run without the dynamic closure locks an operator out of the
    // console exactly when the closure is what broke.
    add(Step::CopyTree {
        from: "{in:td-login}".into(),
        dest: "{root}/real-root{in:td-login}".into(),
    })?;
    // td-svc the same way. Its empty closure is load-bearing like td-init's: PID 1 execs
    // this before anything has established that the dynamic loader works, and it is the
    // process that would otherwise be reporting that it does not.
    add(Step::CopyTree {
        from: "{in:td-svc}".into(),
        dest: "{root}/real-root{in:td-svc}".into(),
    })?;
    // The static system-wide collector and offline reader. It opens perf while
    // privileged, then runs and writes captures as the dedicated account.
    add(Step::CopyTree {
        from: "{in:td-profiler}".into(),
        dest: "{root}/real-root{in:td-profiler}".into(),
    })?;
    // The td-ui window programs, the terminal among them, have no display
    // on a server. td-term's terminfo entry stays: an SSH client running in
    // td-term names TERM=td-term.
    if sys.desktop() {
        add(Step::CopyTree {
            from: "{in:td-time}".into(),
            dest: "{root}/real-root{in:td-time}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-time}/bin/td-time".into(),
            link: "{root}/real-root/bin/td-time".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-disks}".into(),
            dest: "{root}/real-root{in:td-disks}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-disks}/bin/td-disks".into(),
            link: "{root}/real-root/bin/td-disks".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-taskmgr}".into(),
            dest: "{root}/real-root{in:td-taskmgr}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-taskmgr}/bin/td-taskmgr".into(),
            link: "{root}/real-root/bin/td-taskmgr".into(),
        })?;
        // td-review, the integrator's review and landing window: a static
        // system-tree program over the image's own `/bin/git`.
        add(Step::CopyTree {
            from: "{in:td-review}".into(),
            dest: "{root}/real-root{in:td-review}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-review}/bin/td-review".into(),
            link: "{root}/real-root/bin/td-review".into(),
        })?;
        // td-agent, the coding agent's window (td-agent/DESIGN.md §8): a static
        // system-tree program of td's account that runs its tools through
        // `/bin/td-jail --workspace` and `/bin/td-txt`, its workspaces' network
        // through the egress relay below, and its model requests through the
        // fetch service.
        add(Step::CopyTree {
            from: "{in:td-agent}".into(),
            dest: "{root}/real-root{in:td-agent}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-agent}/bin/td-agent".into(),
            link: "{root}/real-root/bin/td-agent".into(),
        })?;
        // td-term, the terminal (td-term/DESIGN.md): a static system-tree program
        // the session starts and the launcher opens, and its compiled terminfo
        // entry, a data package `/etc/terminfo` names.
        add(Step::CopyTree {
            from: "{in:td-term}".into(),
            dest: "{root}/real-root{in:td-term}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-term}/bin/td-term".into(),
            link: "{root}/real-root/bin/td-term".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-sandbox}".into(),
            dest: "{root}/real-root{in:td-sandbox}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-sandbox}/bin/td-sandbox".into(),
            link: "{root}/real-root/bin/td-sandbox".into(),
        })?;
    }
    add(Step::CopyTree {
        from: "{in:td-term-terminfo}".into(),
        dest: "{root}/real-root{in:td-term-terminfo}".into(),
    })?;
    if sys.desktop() {
        // td-photo, the photo tool, a static system-tree program run from the
        // terminal (td-photo/DESIGN.md).
        add(Step::CopyTree {
            from: "{in:td-photo}".into(),
            dest: "{root}/real-root{in:td-photo}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-photo}/bin/td-photo".into(),
            link: "{root}/real-root/bin/td-photo".into(),
        })?;
        // td-pass, the encrypted notebook (td-pass/DESIGN.md): the same static
        // executable a foreign host runs. On td it refuses until td mode is
        // built, so the image carries the artifact and its debug companion.
        add(Step::CopyTree {
            from: "{in:td-pass}".into(),
            dest: "{root}/real-root{in:td-pass}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-pass}/bin/td-pass".into(),
            link: "{root}/real-root/bin/td-pass".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-desktop}".into(),
            dest: "{root}/real-root{in:td-desktop}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-desktop}/bin/td-desktop".into(),
            link: "{root}/real-root/bin/td-desktop".into(),
        })?;
        // td-dua, the disk usage analyzer, a static system-tree program run from
        // the terminal (td-dua/DESIGN.md).
        add(Step::CopyTree {
            from: "{in:td-dua}".into(),
            dest: "{root}/real-root{in:td-dua}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-dua}/bin/td-dua".into(),
            link: "{root}/real-root/bin/td-dua".into(),
        })?;
        // td-software, the application manager, a static system-tree program
        // the launcher card starts (td-software/DESIGN.md).
        add(Step::CopyTree {
            from: "{in:td-software}".into(),
            dest: "{root}/real-root{in:td-software}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-software}/bin/td-software".into(),
            link: "{root}/real-root/bin/td-software".into(),
        })?;
        // td-mixer, the sound panel, a static system-tree program the
        // launcher's SOUND entry starts (applications/audio.md#the-daemon-and-its-account).
        add(Step::CopyTree {
            from: "{in:td-mixer}".into(),
            dest: "{root}/real-root{in:td-mixer}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-mixer}/bin/td-mixer".into(),
            link: "{root}/real-root/bin/td-mixer".into(),
        })?;
        // td-editor, the text editor, a static system-tree program run from the
        // terminal (td-editor/DESIGN.md).
        add(Step::CopyTree {
            from: "{in:td-editor}".into(),
            dest: "{root}/real-root{in:td-editor}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-editor}/bin/td-editor".into(),
            link: "{root}/real-root/bin/td-editor".into(),
        })?;
    }
    // td-jail is static so the running-kernel transition oracle does not depend
    // on the dynamic userland it helps confine.
    add(Step::CopyTree {
        from: "{in:td-jail}".into(),
        dest: "{root}/real-root{in:td-jail}".into(),
    })?;
    add(Step::CopyTree {
        from: "{in:td-update}".into(),
        dest: "{root}/real-root{in:td-update}".into(),
    })?;
    for link in [
        "{root}/real-root/bin/td-update",
        "{root}/real-root/bin/td-admin",
    ] {
        add(Step::Symlink {
            target: "{in:td-update}/bin/td-update".into(),
            link: link.into(),
        })?;
    }
    {
        // The installer core a live boot serves from, started by td-authd for
        // the installer wizard below.
        add(Step::CopyTree {
            from: "{in:td-install}".into(),
            dest: "{root}/real-root{in:td-install}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-install}/bin/td-install".into(),
            link: "{root}/real-root/bin/td-install".into(),
        })?;
        // The installer wizard, a static td-ui client the live session starts
        // ([setup]); it holds no disk authority.
        add(Step::CopyTree {
            from: "{in:td-setup}".into(),
            dest: "{root}/real-root{in:td-setup}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-setup}/bin/td-setup".into(),
            link: "{root}/real-root/bin/td-setup".into(),
        })?;
    }
    if sys.desktop() {
        // The software UI is static and owns no dynamic runtime closure.
        add(Step::CopyTree {
            from: "{in:td-vm-guest}".into(),
            dest: "{root}/real-root{in:td-vm-guest}".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-vm-guest}/bin/td-vm-guest".into(),
            link: "{root}/real-root/bin/td-vm-guest".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-vm-guest}/bin/td-vm-ssh".into(),
            link: "{root}/real-root/bin/td-vm-ssh".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-seatd}".into(),
            dest: "{root}/real-root{in:td-seatd}".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-audio}".into(),
            dest: "{root}/real-root{in:td-audio}".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:td-compositor}".into(),
            dest: "{root}/real-root{in:td-compositor}".into(),
        })?;
        // The session bus broker: static, dependency-free, and copied directly like
        // the rest of the session substrate above it.
        add(Step::CopyTree {
            from: "{in:td-busd}".into(),
            dest: "{root}/real-root{in:td-busd}".into(),
        })?;
    }
    // The fetch service (applications/updates.md#td-mail-and-td-news): the target-built td-net
    // multicall, static, copied whole like the session substrate; the
    // /bin/td-fetchd link below selects its applet by name.
    add(Step::CopyTree {
        from: "{in:td-net}".into(),
        dest: "{root}/real-root{in:td-net}".into(),
    })?;
    // The activated Settings portal is a separate static process. Its root
    // supervisor and unprivileged child execute the same binary, while the
    // broker retains the capability that authorizes only that direct child.
    if sys.desktop() {
        add(Step::CopyTree {
            from: "{in:td-portal}".into(),
            dest: "{root}/real-root{in:td-portal}".into(),
        })?;
    }
    // The CA extract is immutable data, not an executable runtime closure. Copy
    // the package at its canonical store path so IMMUTABLE_ETC can expose the
    // conventional filename without duplicating the bundle in /etc.
    add(Step::CopyTree {
        from: "{in:ca-certificates}".into(),
        dest: "{root}/real-root{in:ca-certificates}".into(),
    })?;
    // td-ui's faces are pinned upstream data with no ELF runtime closure.
    if sys.desktop() {
        add(Step::CopyTree {
            from: "{in:jetbrains-mono-nerd-font}".into(),
            dest: "{root}/real-root{in:jetbrains-mono-nerd-font}".into(),
        })?;
        add(Step::CopyTree {
            from: "{in:noto-fonts}".into(),
            dest: "{root}/real-root{in:noto-fonts}".into(),
        })?;
    }
    // Device firmware for the drivers in the kernel, after switch_root: ath11k
    // asks again to recover a crashed device. Its ELFs run on the device's own
    // processor, so the profiler index below leaves this store item out.
    if sys.desktop() {
        add(Step::CopyTree {
            from: "{in:device-firmware}".into(),
            dest: "{root}/real-root{in:device-firmware}".into(),
        })?;
        add(Step::MkDir {
            path: "{root}/real-root/lib".into(),
        })?;
        add(Step::Symlink {
            target: format!("{{in:device-firmware}}/{}", super::device_firmware::DIR),
            link: "{root}/real-root/lib/firmware".into(),
        })?;
    }
    // Microcode's licences, in every profile. Its files are only in the initramfs.
    add(Step::MkDir {
        path: "{root}/real-root{in:cpu-microcode}".into(),
    })?;
    add(Step::CopyTree {
        from: "{in:cpu-microcode}/share".into(),
        dest: "{root}/real-root{in:cpu-microcode}/share".into(),
    })?;
    // Timezone data is an immutable package with no ELF runtime closure.
    add(Step::CopyTree {
        from: "{in:tzdata}".into(),
        dest: "{root}/real-root{in:tzdata}".into(),
    })?;
    add(Step::Require {
        paths: [
            "share/zoneinfo/Etc/UTC",
            "share/zoneinfo/America/Vancouver",
            "share/zoneinfo/iso3166.tab",
            "share/zoneinfo/zone.tab",
            "share/zoneinfo/zone1970.tab",
            "share/zoneinfo/zonenow.tab",
            "share/doc/tzdata/version",
            "share/doc/tzdata/LICENSE",
        ]
        .iter()
        .map(|path| format!("{{root}}/real-root{{in:tzdata}}/{path}"))
        .collect(),
        exec: false,
    })?;
    // A live boot's deployment initramfs runs mkfs.btrfs from this package; the
    // image carries the static binary and its debug companion.
    add(Step::MkDir {
        path: "{root}/real-root{in:td-btrfs}".into(),
    })?;
    for child in ["bin", "lib/debug"] {
        add(Step::CopyTree {
            from: format!("{{in:td-btrfs}}/{child}"),
            dest: format!("{{root}}/real-root{{in:td-btrfs}}/{child}"),
        })?;
    }
    // A live installer formats the destination with the same static binary,
    // bound at /bin in the hashed root rather than found through PATH (D7).
    // td-btrfs is mkfs.btrfs when run by that name.
    add(Step::Symlink {
        target: "{in:td-btrfs}/bin/td-btrfs".into(),
        link: format!("{{root}}/real-root/bin/{}", td_boot_protocol::MKFS_BTRFS),
    })?;
    // A live installer formats a device-bound volume with the static
    // td-luks, bound at /bin in the hashed root as mkfs.btrfs is (D6). The
    // image carries the binary and its debug companion; both initramfs
    // carry the binary, the selector's for its release and the deployment
    // initramfs's for its unlock (ENCRYPTION.md "Selector release"), the companion
    // staying here.
    add(Step::MkDir {
        path: "{root}/real-root{in:td-luks}".into(),
    })?;
    for child in ["bin", "lib/debug"] {
        add(Step::CopyTree {
            from: format!("{{in:td-luks}}/{child}"),
            dest: format!("{{root}}/real-root{{in:td-luks}}/{child}"),
        })?;
    }
    add(Step::Symlink {
        target: format!("{{in:td-luks}}/bin/{}", td_boot_protocol::TD_LUKS),
        link: format!("{{root}}/real-root/bin/{}", td_boot_protocol::TD_LUKS),
    })?;
    // Stage the dynamically linked userland and every transitively referenced store item
    // at its canonical absolute path. uutils, ripgrep, fd and Git pull their
    // td glibc closures. The engine admits only direct recipe inputs, so a Rust bootstrap
    // or other build-only reference fails closed rather than entering the EROFS image.
    let mut runtime_roots = vec![
        "{in:uutils}".into(),
        "{in:ripgrep}".into(),
        "{in:fd}".into(),
        "{in:git-x86-64}".into(),
        "{in:gcc-runtime}".into(),
        "{in:zlib-x86-64}".into(),
        "{in:td-link-runtime}".into(),
    ];
    for input in application_payload_inputs(sys) {
        let value = allocation::format_in(admission, format_args!("{{payload:{input}}}"))
            .map_err(|_| RootError::Storage)?;
        allocation::push_in(admission, &mut runtime_roots, value)?;
    }
    add(Step::StageRuntimeClosure {
        roots: runtime_roots,
        dest: "{root}/real-root".into(),
    })?;
    add(Step::CompileApplicationTables {
        names: sys
            .applications
            .iter()
            .map(|application| application.name.to_string())
            .collect(),
        packages: sys
            .applications
            .iter()
            .map(|application| format!("{{payload:{}}}", application.package))
            .collect(),
        runtimes: sys.applications.iter().map(shipped_runtime).collect(),
        registry: format!("{{root}}/real-root{APPLICATION_REGISTRY}"),
        launcher: format!("{{root}}/real-root{APPLICATION_LAUNCHER_TABLE}"),
    })?;
    // All shell names use the same interpreter.
    for app in TD_SH_APPLETS {
        add(Step::Symlink {
            target: "{in:td-sh}/bin/td-sh".into(),
            link: format!("{{root}}/real-root/bin/{app}"),
        })?;
    }
    // The core file/text userland resolves into the uutils `coreutils` multicall instead of
    // busybox (#547). uutils dispatches on argv[0]'s basename exactly like busybox, so a
    // /bin/<applet> -> coreutils symlink runs that applet.
    for app in UUTILS_APPLETS {
        add(Step::Symlink {
            target: "{in:uutils}/bin/coreutils".into(),
            link: format!("{{root}}/real-root/bin/{app}"),
        })?;
    }
    for (name, target) in [
        ("awk", "{in:td-awk}/bin/td-awk"),
        ("rg", "{in:ripgrep}/bin/rg"),
        ("fd", "{in:fd}/bin/fd"),
        ("git", "{in:git-x86-64}/bin/git"),
        // Git's HTTP(S) transport, which it finds on PATH as a helper.
        ("git-remote-http", "{in:td-net}/bin/td-net"),
        ("git-remote-https", "{in:td-net}/bin/td-net"),
        // A small download client that says it is not curl (net/src/td_curl.rs).
        ("td-curl", "{in:td-net}/bin/td-net"),
        ("curl", "{in:td-net}/bin/td-net"),
        ("git-receive-pack", "{in:git-x86-64}/bin/git-receive-pack"),
        (
            "git-upload-archive",
            "{in:git-x86-64}/bin/git-upload-archive",
        ),
        ("git-upload-pack", "{in:git-x86-64}/bin/git-upload-pack"),
    ] {
        add(Step::Symlink {
            target: target.into(),
            link: format!("{{root}}/real-root/bin/{name}"),
        })?;
    }
    // Application launches go through root; a human shell has no direct
    // /bin/APP route to td-jail.

    // /init is PID 1 on the real root, and it is td-init. switch_root execs it under the
    // OPERAND's name (`/init`), so argv[0]'s basename is `init` and the multicall dispatches
    // to the init applet exactly as a /bin/<applet> symlink would — the symlink's TARGET
    // name never enters that decision.
    add(Step::Symlink {
        target: "{in:td-init}/bin/td-init".into(),
        link: "{root}/real-root/init".into(),
    })?;
    // /bin/td-netd resolves into the store td-netd package (a single static binary,
    // NOT a multicall — it is its own /bin entry, unlike the busybox/uutils farms).
    add(Step::Symlink {
        target: "{in:td-netd}/bin/td-netd".into(),
        link: "{root}/real-root/bin/td-netd".into(),
    })?;
    add(Step::Symlink {
        target: "{in:td-boot}/bin/td-boot".into(),
        link: "{root}/real-root/bin/td-boot".into(),
    })?;
    add(Step::CopyTree {
        from: "{in:td-secret}".into(),
        dest: "{root}/real-root{in:td-secret}".into(),
    })?;
    add(Step::Symlink {
        target: "{in:td-secret}/bin/td-secret".into(),
        link: "{root}/real-root/bin/td-secret".into(),
    })?;
    // /bin/td-firstboot — a single static binary, not a multicall, so it is its own
    // /bin entry. The inittab runs it at sysinit; nothing else invokes it.
    add(Step::Symlink {
        target: "{in:td-firstboot}/bin/td-firstboot".into(),
        link: "{root}/real-root/bin/td-firstboot".into(),
    })?;
    // /bin/td-svc — the service supervisor, a single static binary. PID 1's ONLY
    // respawn line, so its absence is not a degraded boot but no userland at all: no
    // identity, no network, no sshd, no console. Static with an empty runtime closure
    // for exactly that reason.
    add(Step::Symlink {
        target: "{in:td-svc}/bin/td-svc".into(),
        link: "{root}/real-root/bin/td-svc".into(),
    })?;
    add(Step::Symlink {
        target: "{in:td-jail}/bin/td-jail".into(),
        link: "{root}/real-root/bin/td-jail".into(),
    })?;
    if sys.desktop() {
        add(Step::Symlink {
            target: "{in:td-seatd}/bin/td-seatd".into(),
            link: "{root}/real-root/bin/td-seatd".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-audio}/bin/td-audio".into(),
            link: "{root}/real-root/bin/td-audio".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-compositor}/bin/td-compositor".into(),
            link: "{root}/real-root/bin/td-compositor".into(),
        })?;
        // /bin/td-ctl — the control client. A name in `/bin` because a person in a
        // terminal is who runs it, and the session hands it its socket through the
        // environment the compositor was started with.
        add(Step::Symlink {
            target: "{in:td-compositor}/bin/td-ctl".into(),
            link: "{root}/real-root/bin/td-ctl".into(),
        })?;
        // /bin/td-busd — the session bus. Named in full by the busd unit's exec and
        // ready lines; no basename dispatch and no applet farm.
        add(Step::Symlink {
            target: "{in:td-busd}/bin/td-busd".into(),
            link: "{root}/real-root/bin/td-busd".into(),
        })?;
    }
    // Small launchers fetch the pinned toolchain on first use.
    for name in [
        "td-rust",
        "rustc",
        "rustdoc",
        "cargo",
        "cargo-clippy",
        "clippy-driver",
        "rustfmt",
        "cargo-fmt",
    ] {
        add(Step::Symlink {
            target: "{in:td-net}/bin/td-net".into(),
            link: format!("{{root}}/real-root/bin/{name}"),
        })?;
    }
    for name in ["td-link", "cc"] {
        add(Step::Symlink {
            target: "{in:td-link-runtime}/bin/td-link".into(),
            link: format!("{{root}}/real-root/bin/{name}"),
        })?;
    }
    let mut rust_config = format!("td-rust-v1\n{}\n{}\n{{in:gcc-runtime}}/lib/libgcc_s.so.1\n{{in:zlib-x86-64}}/lib/libz.so.1\n", super::rust_toolchain::recipe().version, crate::shared::BUILD_ROOT_GLIBC);
    for (name, key) in [
        ("rustc", "rust-rustc-dist"),
        ("std", "rust-std-dist"),
        ("cargo", "rust-cargo-dist"),
        ("clippy", "rust-clippy-dist"),
        ("rustfmt", "rust-rustfmt-dist"),
    ] {
        let pin =
            crate::source_pins::by_key(key).ok_or_else(|| format!("missing Rust pin {key}"))?;
        allocation::write_fmt_in(
            admission,
            &mut rust_config,
            format_args!("{name}\t{}\t{}\n", pin.url, pin.sha256),
        )
        .map_err(|_| RootError::Storage)?;
    }
    add(Step::WriteFile {
        path: "{root}/real-root/etc/td-rust.tsv".into(),
        content: rust_config,
        exec: false,
    })?;
    // /bin/td-fetchd — the fetch service (applications/updates.md#td-mail-and-td-news), an applet
    // of the target-built td-net multicall: the link's basename selects it, as the applet links do
    // on the host. Named in full by the fetchd unit's exec, ready and evidence lines.
    if sys.desktop() {
        add(Step::Symlink {
            target: "{in:td-net}/bin/td-net".into(),
            link: "{root}/real-root/bin/td-fetchd".into(),
        })?;
        // /bin/td-egressd — the egress relay (td-agent/DESIGN.md §10), the same
        // multicall's applet, named in full by the egressd unit.
        add(Step::Symlink {
            target: "{in:td-net}/bin/td-net".into(),
            link: "{root}/real-root/bin/td-egressd".into(),
        })?;
    }
    // The explicit source-cache consumer shares the already shipped multicall.
    add(Step::Symlink {
        target: "{in:td-net}/bin/td-net".into(),
        link: "{root}/real-root/bin/td-feed".into(),
    })?;
    add(Step::Symlink {
        target: "{in:td-net}/bin/td-net".into(),
        link: "{root}/real-root/bin/td-release".into(),
    })?;
    // The application cache, the Firefox fixture origin and the portal: a
    // server ships no application and has no session.
    if sys.desktop() {
        // /bin/td-app — the Flathub cache's applet (applications/updates.md#flathub-applications),
        // which td-jail runs by this full path as the application's account.
        add(Step::Symlink {
            target: "{in:td-net}/bin/td-net".into(),
            link: "{root}/real-root/bin/td-app".into(),
        })?;
        // /bin/td-test-https — the QEMU-only Firefox HTTPS origin's mint, server
        // and readiness probe (applications/packages.md#the-sandboxed-application-marker item 6).
        add(Step::Symlink {
            target: "{in:td-net}/bin/td-net".into(),
            link: "{root}/real-root/bin/td-test-https".into(),
        })?;
        add(Step::Symlink {
            target: "{in:td-portal}/bin/td-portal".into(),
            link: "{root}/real-root/bin/td-portal".into(),
        })?;
    }
    // /bin/td-util is the multicall's own entry (`td-util <applet>`, and `--list`); the loop
    // below is the argv[0] farm the diagnostics names resolve through.
    add(Step::Symlink {
        target: "{in:td-util}/bin/td-util".into(),
        link: "{root}/real-root/bin/td-util".into(),
    })?;
    // Keep find out of the generated build scripts that probe the farm.
    add(Step::Symlink {
        target: allocation::string_in(admission, "{in:td-util}/bin/td-util")?,
        link: allocation::string_in(admission, "{root}/real-root/bin/find")?,
    })?;
    for app in TD_UTIL_APPLETS {
        add(Step::Symlink {
            target: "{in:td-util}/bin/td-util".into(),
            link: format!("{{root}}/real-root/bin/{app}"),
        })?;
    }
    add(Step::CopyTree {
        from: allocation::string_in(admission, "{in:td-awk}")?,
        dest: allocation::string_in(admission, "{root}/real-root{in:td-awk}")?,
    })?;
    // /bin/td-txt is the multicall's own entry (`td-txt <applet>`, and `--list`); the loop
    // below is the argv[0] farm `grep` and `sed` resolve through — the two names that left
    // busybox once the conformance corpus covered the image's own invocation shapes.
    add(Step::Symlink {
        target: "{in:td-txt}/bin/td-txt".into(),
        link: "{root}/real-root/bin/td-txt".into(),
    })?;
    for app in TD_TXT_APPLETS {
        add(Step::Symlink {
            target: "{in:td-txt}/bin/td-txt".into(),
            link: format!("{{root}}/real-root/bin/{app}"),
        })?;
    }
    // /bin/td-init is the multicall's own entry (`td-init <applet>`, and `--list`); the loop
    // below is the argv[0] farm the boot-glue names resolve through.
    add(Step::Symlink {
        target: "{in:td-init}/bin/td-init".into(),
        link: "{root}/real-root/bin/td-init".into(),
    })?;
    for app in td_init_applets() {
        add(Step::Symlink {
            target: "{in:td-init}/bin/td-init".into(),
            link: format!("{{root}}/real-root/bin/{app}"),
        })?;
    }
    // /bin/td-login is the multicall's own entry (`td-login <applet>`, `--list`, and the
    // `verify-credentials` readback the health target runs); the loop below is the argv[0]
    // farm `login` resolves through. The probe deliberately gets NO symlink — it is
    // not an applet, and a /bin name no farm list accounts for is a name nothing checks.
    add(Step::Symlink {
        target: "{in:td-login}/bin/td-login".into(),
        link: "{root}/real-root/bin/td-login".into(),
    })?;
    for app in TD_LOGIN_APPLETS {
        add(Step::Symlink {
            target: "{in:td-login}/bin/td-login".into(),
            link: format!("{{root}}/real-root/bin/{app}"),
        })?;
    }
    // The mutable /etc: one symlink per reviewed MUTABLE_ETC entry, out of the
    // read-only erofs /etc into writable state. Every one is deliberately DANGLING
    // at build time — the volatile targets are written each boot by td-netd, the
    // persistent ones once per machine by td-firstboot. A dangling symlink is the
    // correct shipped state: it is what makes "this file is per-machine" a property
    // of the image rather than a convention.
    for dir in etc_dirs(sys) {
        add(Step::MkDir {
            path: format!("{{root}}/real-root/etc/{dir}"),
        })?;
    }
    for entry in MUTABLE_ETC {
        add(Step::Symlink {
            target: entry.target.into(),
            link: format!("{{root}}/real-root/etc/{}", entry.etc),
        })?;
    }
    // The immutable /etc: names that resolve INTO the store. Unlike the table
    // above these are not dangling — the target is image content — and nothing
    // ever writes through them.
    for entry in immutable_etc(sys) {
        add(Step::Symlink {
            target: entry.target.into(),
            link: format!("{{root}}/real-root/etc/{}", entry.etc),
        })?;
    }
    // td-ssh's client, key tool and daemon, each stage of which re-executes its
    // own file: nothing else of an SSH implementation is in the image.
    for (name, binary) in SSH_BIN_LINKS {
        add(Step::Symlink {
            target: format!("{{in:td-ssh}}/bin/{binary}"),
            link: format!("{{root}}/real-root/bin/{name}"),
        })?;
    }
    add(Step::Symlink {
        target: "{in:td-profiler}/bin/td-profiler".into(),
        link: "{root}/real-root/bin/td-profiler".into(),
    })?;
    // Generated /etc.
    for (name, content, exec) in etc_files(sys)? {
        add(Step::WriteFile {
            path: format!("{{root}}/real-root/etc/{name}"),
            content,
            exec,
        })?;
    }
    // Compile the final deployment's object map only after all source-built
    // closures and generated application tables exist. The registry names exact
    // package roots; the indexer binds their builder-authenticated manifest/spec
    // metadata to the catalog-derived package/runtime provenance table. Application
    // manifest provenance describes containment and is deliberately not transferred
    // to either root.
    let mut index = vec![
        "{in:td-profiler}/bin/td-profiler",
        "index",
        "{root}/real-root",
        "{root}/real-root/etc/td-profiler-objects.tsv",
        "--exclude-store-item",
        "{in:glibc-x86-64}",
        "--exclude-store-item",
        "{in:gcc-runtime}",
    ];
    if sys.desktop() {
        allocation::extend_from_slice_in(
            admission,
            &mut index,
            &["--exclude-store-item", "{in:device-firmware}"],
        )?;
    }
    allocation::extend_from_slice_in(
        admission,
        &mut index,
        &[
            "--exclude-registry",
            "{root}/real-root/etc/td-applications.tsv",
            "{root}/real-root/etc/td-profiler-application-roots.tsv",
        ],
    )?;
    add(Step::run("{root}", &index))?;
    Ok(steps)
}

/// A producer-rung shape check on the deployment bundle and staged real-root
/// scratch tree. For the cpio: real newc magic, a size floor (the static shell alone is
/// larger), a td-util `cpio -t` parse (a reader separate from the packer's writer and
/// cross-checked against GNU cpio in td-util-test), the members that make it bootable (incl. the /init pivot script), and
/// each packed binary under /td/store. For the root tree: /init and /bin/sh are
/// symlinks into /td/store, the key /etc files exist, and no `/bin/busybox`
/// multiplexer entry is packed; the package itself is no input of this recipe, so
/// no store path of it can be. That assertion replaced its own opposite when `getty` moved
/// to td-init: the check that the binary WAS packed, and that it implemented every name
/// symlinked at it. What used to be config drift leaving a dead `/bin/getty` is now a
/// build tool leaking into an image, and both are things only a build-time check sees.
/// For the
/// uutils farm: the `coreutils` multicall is staged and every UUTILS_APPLETS /bin symlink
/// exists. Its transitive store closure is enforced and staged by `StageRuntimeClosure`.
/// All strings are ASCII (td-builder's config reader is Latin-1).
///
/// The td-init legs are the exception to "shape assert, not behavioural test", and
/// deliberately so. Every other farm here fails visibly at runtime — a dead /bin name
/// prints an error to somebody's terminal — but td-init's names ARE the boot: a table PID 1
/// rejects, or a pivot that refuses, is an image that does not come up, which the oracle can
/// only report as a timeout. So this step EXECUTES the packed static binary (it can: ET_EXEC,
/// empty closure) and drives the two failures that would otherwise be silent — the shipped
/// `/etc/inittab` through `init --dry-run`, and `switch_root`'s fail-early refusal — turning
/// each into a named build error on a per-change check instead of an unbootable artifact on
/// a nightly one. The boot ITSELF is still exercised by `td-recipe-eval run` and the headless
/// `qemu-boot-system` oracle; this only moves the cheaply-decidable half earlier.
fn render_shape_check(sys: &SystemDef, server_absent_bin: &str) -> String {
    let immutable = immutable_etc(sys);
    profile_sections(sys.profile, "selector='{out}/boot/selector-initramfs.cpio'; selector_manifest='{out}/boot/manifest'; init='{out}/deployment/initramfs.cpio'; root='{root}/real-root'; disk='{out}/deployment/root.erofs'; manifest='{out}/deployment/manifest'; tu='{in:td-util}/bin/td-util'; \
     for archive in \"$selector\" \"$init\"; do \
         sz=$(wc -c < \"$archive\"); \
         [ \"$sz\" -ge 65536 ] || { echo \"initramfs $archive: implausibly small ($sz bytes) - the static shell alone is larger\" >&2; exit 1; }; \
         set -- $(od -An -tx1 -N 6 \"$archive\"); \
         [ \"$1$2$3$4$5$6\" = 303730373031 ] || { echo \"initramfs $archive: missing the newc cpio magic 070701\" >&2; exit 1; }; \
         \"$tu\" cpio -t < \"$archive\" >/dev/null 2>&1 || { echo \"initramfs $archive: td-util cpio -t could not parse the archive\" >&2; exit 1; }; \
     done; \
     selector_list=$(\"$tu\" cpio -t < \"$selector\" 2>/dev/null); \
     init_list=$(\"$tu\" cpio -t < \"$init\" 2>/dev/null); \
     for m in init bin/sh bin/td-boot bin/mount bin/umount bin/td-util dev/console proc run volume sysroot; do \
         printf '%s\\n' \"$selector_list\" | grep -q -x -F \"$m\" || { echo \"selector initramfs: cpio member '$m' missing\" >&2; exit 1; }; \
         printf '%s\\n' \"$init_list\" | grep -q -x -F \"$m\" || { echo \"deployment initramfs: cpio member '$m' missing\" >&2; exit 1; }; \
     done; \
     printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-init$' || { echo 'selector initramfs: td-init store member missing - its /bin/mount and /bin/umount symlinks would dangle and the boot would stop before its first mount' >&2; exit 1; }; \
     printf '%s\\n' \"$selector_list\" | grep -q -x -F bin/td-kexec || { echo 'selector initramfs: td-kexec missing' >&2; exit 1; }; \
     if printf '%s\\n' \"$init_list\" | grep -q -x -F bin/td-kexec; then echo 'deployment initramfs: td-kexec must be selector-only' >&2; exit 1; fi; \
     printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-boot$' || { echo 'selector initramfs: td-boot store member missing' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-boot$' || { echo 'deployment initramfs: td-boot store member missing' >&2; exit 1; }; \
     printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-kexec$' || { echo 'selector initramfs: td-kexec store member missing' >&2; exit 1; }; \
     if printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-kexec$'; then echo 'deployment initramfs: td-kexec store member must be selector-only' >&2; exit 1; fi; \
     for m in kernel/x86/microcode/GenuineIntel.bin kernel/x86/microcode/AuthenticAMD.bin; do printf '%s\\n' \"$init_list\" | grep -q -x -F \"$m\" || { echo \"deployment initramfs: microcode member $m missing\" >&2; exit 1; }; done; \
     printf '%s\\n' \"$init_list\" | grep -q -x -F bin/td-firstboot || { echo 'deployment initramfs: primary home provisioner missing' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-firstboot$' || { echo 'deployment initramfs: provisioner store member missing' >&2; exit 1; }; \
     if printf '%s\\n' \"$selector_list\" | grep -q -x -F bin/td-firstboot; then echo 'selector initramfs: home provisioner must be deployment-only' >&2; exit 1; fi; \
     printf '%s\\n' \"$init_list\" | grep -q -x -F etc/td-login-tier || { echo 'deployment initramfs: the login tier marker etc/td-login-tier is missing - an enrolled machine would refuse to install it' >&2; exit 1; }; \
     if printf '%s\\n' \"$selector_list\" | grep -q -x -F etc/td-login-tier; then echo 'selector initramfs: the login tier marker must be deployment-only' >&2; exit 1; fi; \
     printf '%s\\n' \"$init_list\" | grep -q -x -F bin/switch_root || { echo 'deployment initramfs: bin/switch_root missing - its /init would exec nothing and the boot would end in a 300s timeout with no cause' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-init$' || { echo 'deployment initramfs: td-init store member missing - the switch_root and mount/umount symlinks would dangle' >&2; exit 1; }; \
     for l in \"$selector_list\" \"$init_list\"; do printf '%s\\n' \"$l\" | grep -qE '^td/store/[^/]+/bin/td-util$' || { echo 'initramfs: td-util store member missing - /bin/td-util would dangle and the /init would stop at its first cat/sleep under set -e, with no cause on the console' >&2; exit 1; }; done; \
     if printf '%s\\n' \"$selector_list\" | grep -q -x -F bin/switch_root; then echo 'selector initramfs: switch_root must be deployment-only - the selector kexecs, it never pivots' >&2; exit 1; fi; \
     printf '%s\\n' \"$init_list\" | grep -q -x -F bin/mkfs.btrfs || { echo 'deployment initramfs: bin/mkfs.btrfs missing - a live boot could not format its volatile volume' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-btrfs$' || { echo 'deployment initramfs: td-btrfs store member missing - /bin/mkfs.btrfs would dangle' >&2; exit 1; }; \
     if printf '%s\\n' \"$selector_list\" | grep -q -x -F bin/mkfs.btrfs; then echo 'selector initramfs: mkfs.btrfs must be deployment-only - the selector formats nothing' >&2; exit 1; fi; \
     if printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-btrfs$'; then echo 'selector initramfs: the mkfs.btrfs payload must be deployment-only' >&2; exit 1; fi; \
     [ -f \"$root{in:td-btrfs}/lib/debug/bin/td-btrfs.debug\" ] || { echo 'root tree: td-btrfs lacks its debug companion' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/mkfs.btrfs\" 2>/dev/null)\" = \"{in:td-btrfs}/bin/td-btrfs\" ] && [ -f \"$root{in:td-btrfs}/bin/td-btrfs\" ] && [ -x \"$root{in:td-btrfs}/bin/td-btrfs\" ] || { echo 'root tree: /bin/mkfs.btrfs must link the static td-btrfs a live installer formats with' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-luks\" 2>/dev/null)\" = \"{in:td-luks}/bin/td-luks\" ] && [ -f \"$root{in:td-luks}/bin/td-luks\" ] && [ -x \"$root{in:td-luks}/bin/td-luks\" ] || { echo 'root tree: /bin/td-luks must link the static td-luks a live installer formats device-bound volumes with' >&2; exit 1; }; \
     [ ! -e \"$root/bin/cryptsetup\" ] && [ ! -L \"$root/bin/cryptsetup\" ] || { echo 'root tree: retired cryptsetup present' >&2; exit 1; }; \
     [ ! -e \"$root/usr\" ] && [ ! -L \"$root/usr\" ] || { echo 'root tree: /usr present - td has none, and td-builder refuses a td system that has one, taking it for a Flathub runtime' >&2; exit 1; }; \
     for l in \"$selector_list\" \"$init_list\"; do if printf '%s\\n' \"$l\" | grep -qE '(^|/)cryptsetup([.]static)?$'; then echo 'initramfs: retired cryptsetup present' >&2; exit 1; fi; done; \
     [ -s \"$root{in:td-luks}/lib/debug/bin/td-luks.debug\" ] || { echo 'root tree: td-luks lacks its debug companion' >&2; exit 1; }; \
     printf '%s\\n' \"$selector_list\" | grep -q -x -F bin/td-luks || { echo 'selector initramfs: bin/td-luks missing - an installed selector could not open a device-bound volume after its release' >&2; exit 1; }; \
     printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-luks$' || { echo 'selector initramfs: td-luks store member missing - /bin/td-luks would dangle' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -q -x -F bin/td-luks || { echo 'deployment initramfs: bin/td-luks missing - td-boot could not open a device-bound volume with the handed-off key' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-luks$' || { echo 'deployment initramfs: td-luks store member missing - /bin/td-luks would dangle' >&2; exit 1; }; \
     for a in \"$selector\" \"$init\"; do \"$tu\" cpio -tv < \"$a\" 2>/dev/null | grep -q -x -F 'bin/td-luks -> {in:td-luks}/bin/td-luks' || { echo \"initramfs $a: /bin/td-luks must link the static td-luks td-boot opens volumes with\" >&2; exit 1; }; done; \
     printf '%s\\n' \"$init_list\" | grep -q -x -F bin/losetup || { echo 'deployment initramfs: bin/losetup missing - td-boot root-loop could not bind the verified root and the boot would stop there' >&2; exit 1; }; \
     for a in \"$selector\" \"$init\"; do for p in losetup mknod; do \"$tu\" cpio -tv < \"$a\" 2>/dev/null | grep -q -x -F \"bin/$p -> {in:td-init}/bin/td-init\" || { echo \"initramfs $a: /bin/$p must link td-init - the deployment binds its verified root with it and a staged selector update's commit binds current's root.erofs\" >&2; exit 1; }; done; done; \
     \"$tu\" cpio -tv < \"$selector\" 2>/dev/null | grep -q -x -F 'bin/secret-line -> {in:td-init}/bin/td-init' || { echo 'selector initramfs: /bin/secret-line must link td-init - the recovery flow could not read the recovery key and an encrypted boot that reaches recovery would halt' >&2; exit 1; }; \
     \"$tu\" cpio -tv < \"$selector\" 2>/dev/null | grep -q -x -F 'bin/boot-menu -> {in:td-init}/bin/td-init' || { echo 'selector initramfs: /bin/boot-menu must link td-init - the installed selector could not offer a version choice' >&2; exit 1; }; \
     if printf '%s\\n' \"$init_list\" | grep -q -x -F bin/secret-line; then echo 'deployment initramfs: secret-line must be selector-only - only the selector has a recovery flow' >&2; exit 1; fi; \
     \"$tu\" cpio -tv < \"$selector\" 2>/dev/null | grep -q -x -F 'bin/reboot -> {in:td-init}/bin/td-init' || { echo 'selector initramfs: /bin/reboot must link td-init - a selector update completed by update could not restart the machine' >&2; exit 1; }; \
     if printf '%s\\n' \"$init_list\" | grep -q -x -F bin/reboot; then echo 'deployment initramfs: reboot must be selector-only - its /init never restarts' >&2; exit 1; fi; \
     if [ -e \"$root/bin/secret-line\" ] || [ -L \"$root/bin/secret-line\" ]; then echo 'root tree: secret-line must be selector-only - no root farm links it' >&2; exit 1; fi; \
     [ \"$(wc -l < \"$selector_manifest\")\" -eq 2 ] || { echo 'selector manifest: expected header plus one payload entry' >&2; exit 1; }; \
     [ \"$(head -n 1 \"$selector_manifest\")\" = td-deployment-v1 ] || { echo 'selector manifest: unsupported header' >&2; exit 1; }; \
     grep -q -E '^[0-9a-f]{64}  selector-initramfs\\.cpio$' \"$selector_manifest\" || { echo 'selector manifest: missing strict SHA-256 entry' >&2; exit 1; }; \
     printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-sh$' || { echo 'selector initramfs: the shell store member is missing - /bin/sh would dangle and the kernel could not run /init' >&2; exit 1; }; \
     printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-sh$' || { echo 'deployment initramfs: the shell store member is missing - /bin/sh would dangle and the kernel could not run /init' >&2; exit 1; }; \
     [ -f \"$root/init\" ] || [ -L \"$root/init\" ] || { echo 'root tree: /init missing' >&2; exit 1; }; \
     case $(readlink \"$root/init\") in /td/store/*) : ;; *) echo 'root tree: /init is not a symlink into /td/store' >&2; exit 1;; esac; \
     case $(readlink \"$root/bin/sh\") in /td/store/*) : ;; *) echo 'root tree: /bin/sh is not a symlink into /td/store - the store-native /bin farm regressed' >&2; exit 1;; esac; \
     for f in @ETC_FILES@; do \
         [ -f \"$root/etc/$f\" ] || { echo \"root tree: /etc/$f missing\" >&2; exit 1; }; \
         if [ -L \"$root/etc/$f\" ]; then echo \"root tree: /etc/$f is a symlink - immutable image config must be a regular file in the erofs, not a hole in the read-only /etc\" >&2; exit 1; fi; \
     done; \
     [ \"$(ls -ld \"$root/etc/passwd\" | cut -c1-10)\" = -rw-r--r-- ] || { echo 'root tree: passwd must have mode 0644 for shared account admission' >&2; exit 1; }; \
     @DESKTOP{@\
     [ \"$(ls -ld \"$root/etc/@BUS_APPLICATION_POLICY_NAME@\" | cut -c1-10)\" = -r--r--r-- ] || { echo 'root tree: bus application policy must have mode 0444' >&2; exit 1; }; \
     [ -f \"$root/etc/@ELEVATION_TABLE_NAME@\" ] && [ ! -L \"$root/etc/@ELEVATION_TABLE_NAME@\" ] && [ \"$(ls -ld \"$root/etc/@ELEVATION_TABLE_NAME@\" | cut -c1-10)\" = -r--r--r-- ] || { echo 'root tree: the elevation principal table must be a regular file of mode 0444' >&2; exit 1; }; \
     @}DESKTOP@\
     for f in @APPLICATION_REGISTRY_NAME@ @APPLICATION_LAUNCHER_NAME@; do \
         [ -f \"$root/etc/$f\" ] || { echo \"root tree: /etc/$f missing - compileApplicationTables did not materialize the application image contract\" >&2; exit 1; }; \
         if [ -L \"$root/etc/$f\" ]; then echo \"root tree: /etc/$f is a symlink - application selection must be immutable image content\" >&2; exit 1; fi; \
         [ \"$(wc -l < \"$root/etc/$f\")\" -eq @APPLICATION_COUNT@ ] || { echo \"root tree: /etc/$f does not have one row per shipped application\" >&2; exit 1; }; \
     done; \
     for pair in @MUTABLE_ETC@; do \
         l=${pair%%=*}; t=${pair#*=}; \
         [ \"$(readlink \"$root/etc/$l\")\" = \"$t\" ] || { echo \"root tree: /etc/$l must be a symlink to $t - it is a reviewed MUTABLE_ETC entry, so its writes must land on the state it names and nowhere else\" >&2; exit 1; }; \
         grep -q -F \"$l  \" \"$root/etc/mutable-state\" || { echo \"root tree: /etc/mutable-state does not document /etc/$l - the shipped list of holes in the read-only /etc must name every one of them\" >&2; exit 1; }; \
     done; \
     @IMMUTABLE_ETC_WHY@; \
     for pair in @IMMUTABLE_ETC@; do \
         l=${pair%%=*}; t=${pair#*=}; \
         [ \"$(readlink \"$root/etc/$l\")\" = \"$t\" ] || { echo \"root tree: /etc/$l must be a symlink to $t - it is a reviewed IMMUTABLE_ETC entry, so it must name the store path its readers resolve through\" >&2; exit 1; }; \
         [ -e \"{root}/real-root$t\" ] || { echo \"root tree: /etc/$l points at $t, which is not packed under real-root - unlike a MUTABLE_ETC hole, an IMMUTABLE_ETC target is image content and a dangle here is a fault the running system cannot repair\" >&2; exit 1; }; \
         if grep -q -F \"$l  \" \"$root/etc/mutable-state\"; then echo \"root tree: /etc/mutable-state documents /etc/$l as per-machine state, but it is an IMMUTABLE_ETC entry pointing into the read-only store - one of the two tables is wrong\" >&2; exit 1; fi; \
     done; \
     ( cd \"$root/etc\" || exit 1; \
       for p in @ETC_GLOBS@; do \
           { [ -d \"$p\" ] && [ ! -L \"$p\" ]; } || continue; \
           case $p in .|..|*/.|*/..) continue;; esac; \
           seen=0; for d in @ETC_DIRS@; do if [ \"$d\" = \"$p\" ]; then seen=1; fi; done; \
           [ \"$seen\" = 1 ] || { echo \"root tree: /etc/$p is a directory neither etc table declares, so the symlink sweep below cannot look inside it - add the entry that needs it (or the sweep stops being a proof)\" >&2; exit 1; }; \
       done; \
       m=0; i=0; \
       for p in @ETC_GLOBS@; do \
           [ -L \"$p\" ] || continue; \
           case $p in .|..) continue;; esac; \
           seen=0; for a in @MUTABLE_ETC_NAMES@; do if [ \"$a\" = \"$p\" ]; then seen=1; fi; done; \
           if [ \"$seen\" = 1 ]; then m=$((m+1)); continue; fi; \
           for a in @IMMUTABLE_ETC_NAMES@; do if [ \"$a\" = \"$p\" ]; then seen=2; fi; done; \
           [ \"$seen\" = 2 ] || { echo \"root tree: /etc/$p is a symlink out of the immutable /etc but is in NEITHER the MUTABLE_ETC nor the IMMUTABLE_ETC table - the read-only-/etc invariant is only as strong as the list of holes in it\" >&2; exit 1; }; \
           i=$((i+1)); \
       done; \
       [ \"$m\" = @MUTABLE_ETC_COUNT@ ] || { echo \"root tree: found $m mutable symlinks under /etc but MUTABLE_ETC declares @MUTABLE_ETC_COUNT@ - the counts must agree or a hole is unaccounted for in either direction\" >&2; exit 1; }; \
       [ \"$i\" = @IMMUTABLE_ETC_COUNT@ ] || { echo \"root tree: found $i store-pointing symlinks under /etc but IMMUTABLE_ETC declares @IMMUTABLE_ETC_COUNT@ - the counts must agree or a link into the store is unaccounted for in either direction\" >&2; exit 1; }; \
     ) || exit 1; \
     case $(readlink \"$root/bin/td-netd\") in /td/store/*/bin/td-netd) : ;; *) echo 'root tree: /bin/td-netd is not a symlink into /td/store - the network daemon /bin entry regressed' >&2; exit 1;; esac; \
     tnd=\"{root}/real-root{in:td-netd}/bin/td-netd\"; { [ -f \"$tnd\" ] && [ -x \"$tnd\" ]; } || { echo 'root tree: the td-netd binary is not packed/executable at real-root{in:td-netd}/bin/td-netd - the /bin/td-netd symlink would dangle' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-boot\" 2>/dev/null)\" = \"{in:td-boot}/bin/td-boot\" ] || { echo 'root tree: /bin/td-boot is not a symlink to the staged deployment helper' >&2; exit 1; }; \
     tdb=\"{root}/real-root{in:td-boot}/bin/td-boot\"; { [ -f \"$tdb\" ] && [ -x \"$tdb\" ]; } || { echo 'root tree: td-boot is not packed/executable for root-side deployment transactions' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-util\" 2>/dev/null)\" = \"{in:td-util}/bin/td-util\" ] || { echo 'root tree: /bin/td-util is not a symlink to the staged diagnostics multicall' >&2; exit 1; }; \
     tdu=\"{root}/real-root{in:td-util}/bin/td-util\"; tdutgt=\"{in:td-util}/bin/td-util\"; { [ -f \"$tdu\" ] && [ -x \"$tdu\" ]; } || { echo 'root tree: the td-util binary is not packed/executable at real-root{in:td-util}/bin/td-util - the /bin/td-util symlink would dangle' >&2; exit 1; }; \
     tdulist=$(\"$tdu\" --list 2>/dev/null) || { echo 'td-util --list failed - cannot verify the diagnostics farm' >&2; exit 1; }; \
     for a in @TD_UTIL_APPLETS@; do \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"$tdutgt\" ] || { echo \"root tree: /bin/$a is not a symlink to the staged td-util multicall ($tdutgt) - the diagnostics /bin farm regressed\" >&2; exit 1; }; \
         printf '%s\\n' \"$tdulist\" | grep -q -x -F \"$a\" || { echo \"td-util does not serve applet '$a' - its packed /bin/$a symlink would dispatch to nothing (usage, exit 2)\" >&2; exit 1; }; \
     done; \
     [ \"$(readlink \"$root/bin/td-txt\" 2>/dev/null)\" = \"{in:td-txt}/bin/td-txt\" ] || { echo 'root tree: /bin/td-txt is not a symlink to the staged text multicall' >&2; exit 1; }; \
     tdt=\"{root}/real-root{in:td-txt}/bin/td-txt\"; tdttgt=\"{in:td-txt}/bin/td-txt\"; { [ -f \"$tdt\" ] && [ -x \"$tdt\" ]; } || { echo 'root tree: the td-txt binary is not packed/executable at real-root{in:td-txt}/bin/td-txt - the /bin/grep symlink would dangle and /etc/rootcheck would fail every boot' >&2; exit 1; }; \
     tdtlist=$(\"$tdt\" --list 2>/dev/null) || { echo 'td-txt --list failed - cannot verify the text farm' >&2; exit 1; }; \
     for a in @TD_TXT_APPLETS@; do \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"$tdttgt\" ] || { echo \"root tree: /bin/$a is not a symlink to the staged td-txt multicall ($tdttgt) - the text /bin farm regressed\" >&2; exit 1; }; \
         printf '%s\\n' \"$tdtlist\" | grep -q -x -F \"$a\" || { echo \"td-txt does not serve applet '$a' - its packed /bin/$a symlink would dispatch to nothing (usage, exit 2)\" >&2; exit 1; }; \
     done; \
     tdtro=$(printf '/dev/root / erofs ro,relatime 0 0\\n/dev/vda2 /var btrfs rw 0 0\\n' | \"$tdt\" grep -E '^[^ ]+ / erofs ro[, ]') || { echo 'td-txt: the packed grep did not select the read-only root line /etc/rootcheck depends on' >&2; exit 1; }; \
     case \"$tdtro\" in '/dev/root / erofs ro,relatime 0 0') : ;; *) echo \"td-txt: the packed grep selected the wrong /proc/mounts line: $tdtro\" >&2; exit 1;; esac; \
     printf '/dev/root / erofs rw,relatime 0 0\\n' | \"$tdt\" grep -qE '^[^ ]+ / erofs ro[, ]' && { echo 'td-txt: the packed grep selected a rw root as read-only - /etc/rootcheck would call a writable root healthy' >&2; exit 1; }; \
     [ \"$(printf 'a\\nb\\n' | \"$tdt\" sed -n '$=')\" = 2 ] || { echo 'td-txt: the packed sed miscounted a two-line stream' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-init\" 2>/dev/null)\" = \"{in:td-init}/bin/td-init\" ] || { echo 'root tree: /bin/td-init is not a symlink to the staged boot-glue multicall' >&2; exit 1; }; \
     tdi=\"{root}/real-root{in:td-init}/bin/td-init\"; tditgt=\"{in:td-init}/bin/td-init\"; { [ -f \"$tdi\" ] && [ -x \"$tdi\" ]; } || { echo 'root tree: the td-init binary is not packed/executable at real-root{in:td-init}/bin/td-init - /init would not exec and the machine would not boot' >&2; exit 1; }; \
     [ \"$(readlink \"$root/init\")\" = \"$tditgt\" ] || { echo 'root tree: /init must be a symlink to the staged td-init multicall - it is PID 1' >&2; exit 1; }; \
     tdilist=$(\"$tdi\" --list 2>/dev/null) || { echo 'td-init --list failed - cannot verify the boot-glue farm' >&2; exit 1; }; \
     for a in @TD_INIT_APPLETS@; do \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"$tditgt\" ] || { echo \"root tree: /bin/$a is not a symlink to the staged td-init multicall ($tditgt) - the boot-glue /bin farm regressed\" >&2; exit 1; }; \
         printf '%s\\n' \"$tdilist\" | grep -q -x -F \"$a\" || { echo \"td-init does not serve applet '$a' - its packed /bin/$a symlink would dispatch to nothing (usage, exit 2)\" >&2; exit 1; }; \
     done; \
     tsh=\"{root}/real-root{in:td-sh}/bin/td-sh\"; tshtgt=\"{in:td-sh}/bin/td-sh\"; { [ -f \"$tsh\" ] && [ -x \"$tsh\" ]; } || { echo 'root tree: the td-sh binary is not packed/executable at real-root{in:td-sh}/bin/td-sh - /bin/sh would dangle and NOTHING on the boot path would run, since every /init and /etc script is interpreted by it' >&2; exit 1; }; \
     for a in @TD_SH_APPLETS@; do \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"$tshtgt\" ] || { echo \"root tree: /bin/$a is not a symlink to the staged shell ($tshtgt) - the td-sh /bin farm regressed\" >&2; exit 1; }; \
     done; \
     [ \"$(\"$tsh\" -c 'echo TD-SH-OK')\" = TD-SH-OK ] || { echo 'td-sh: the packed shell did not run the simplest possible command' >&2; exit 1; }; \
     [ \"$(\"$tsh\" -c 'x=1; for i in a b c; do x=\"$x$i\"; done; echo \"$x\"')\" = 1abc ] || { echo 'td-sh: the packed shell miscomputed a loop with assignment and expansion - the shape every generated script is built out of' >&2; exit 1; }; \
     [ \"$(\"$tsh\" -c 'if [ -d / ]; then echo yes; else echo no; fi')\" = yes ] || { echo 'td-sh: the packed shell got a test/if wrong' >&2; exit 1; }; \
     [ \"$(\"$tsh\" -c 'umask 077; umask')\" = 0077 ] || { echo 'td-sh: the packed shell cannot set and report a umask - the /init line that used to spell this `busybox sh -c` depends on it' >&2; exit 1; }; \
     [ \"$(\"$tsh\" -c 'echo \"${TD_UNSET:-fallback}\"')\" = fallback ] || { echo 'td-sh: the packed shell got parameter expansion with a default wrong' >&2; exit 1; }; \
     shst=0; \"$tsh\" -c 'exit 3' || shst=$?; [ \"$shst\" = 3 ] || { echo 'td-sh: the packed shell did not report an exit status - /etc/rootcheck decides the boot is healthy from these' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-login\" 2>/dev/null)\" = \"{in:td-login}/bin/td-login\" ] || { echo 'root tree: /bin/td-login is not a symlink to the staged credential multicall' >&2; exit 1; }; \
     tdl=\"{root}/real-root{in:td-login}/bin/td-login\"; tdltgt=\"{in:td-login}/bin/td-login\"; { [ -f \"$tdl\" ] && [ -x \"$tdl\" ]; } || { echo 'root tree: the td-login binary is not packed/executable at real-root{in:td-login}/bin/td-login - getty would exec a dangling /bin/login and no session could start' >&2; exit 1; }; \
     tdllist=$(\"$tdl\" --list 2>/dev/null) || { echo 'td-login --list failed - cannot verify the credential farm' >&2; exit 1; }; \
     for a in @TD_LOGIN_APPLETS@; do \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"$tdltgt\" ] || { echo \"root tree: /bin/$a is not a symlink to the staged td-login multicall ($tdltgt) - the credential /bin farm regressed\" >&2; exit 1; }; \
         printf '%s\\n' \"$tdllist\" | grep -q -x -F \"$a\" || { echo \"td-login does not serve applet '$a' - its packed /bin/$a symlink would dispatch to nothing (usage, exit 2)\" >&2; exit 1; }; \
     done; \
     [ -e \"$root/bin/verify-credentials\" ] && { echo 'root tree: verify-credentials is a readback PROBE, not an applet; a /bin symlink for it is a name no farm list accounts for' >&2; exit 1; }; \
     [ -e \"$root/bin/exec-as\" ] && { echo 'root tree: exec-as is a SUBCOMMAND, not an applet; a /bin/exec-as symlink would be a name no farm list in system-x86-64.rs accounts for, and one a reader could mistake for a general-purpose run-as-anyone tool. It is not a privilege boundary - creds::may_switch is - so this refuses an unaccounted NAME, not a reachable capability' >&2; exit 1; }; \
     [ -e \"$root/bin/exec-service-as\" ] && { echo 'root tree: exec-service-as is a SUBCOMMAND, not an applet' >&2; exit 1; }; \
     { [ -e \"$root/bin/su\" ] || [ -L \"$root/bin/su\" ]; } && { echo 'root tree: /bin/su is packed, but td ships no su (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch): root-run probes use td-login exec-primary' >&2; exit 1; }; \
     \"$tdl\" exec-as 2>/dev/null && { echo 'td-login exec-as ACCEPTED an argv with no user and no program - its parser is what keeps a supervisor unit from starting something nobody named' >&2; exit 1; }; \
     \"$tdl\" exec-service-as 2>/dev/null && { echo 'td-login exec-service-as ACCEPTED an argv with no service account and no program' >&2; exit 1; }; \
     \"$tdl\" verify-credentials --uid 4294967294 --gid 4294967294 >/dev/null 2>&1 && { echo 'td-login verify-credentials ACCEPTED credentials this build process cannot have - the readback the TD-LOGIN-RUN-OK marker gates on proves nothing' >&2; exit 1; }; \
     set -- $(ls -l \"$tdl\"); case \"$1\" in *[sS]*) echo \"root tree: the packed td-login carries a setuid/setgid bit (mode $1). td-login is NEVER installed setuid-root (td-login/threat-model/privilege-drop.md): with one, an unprivileged caller starts with euid 0 and 'td-login exec-as root' becomes root without authenticating\" >&2; exit 1;; esac; \
     tditab=$(\"$tdi\" init --dry-run -f \"$root/etc/inittab\" 2>&1) || { echo 'td-init init --dry-run REJECTED the inittab this image ships - PID 1 would come up having understood only part of its table. Its per-line diagnostics:' >&2; printf '%s\\n' \"$tditab\" >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-svc\" 2>/dev/null)\" = \"{in:td-svc}/bin/td-svc\" ] || { echo 'root tree: /bin/td-svc is not a symlink to the staged service supervisor - PID 1s only respawn line would exec nothing and the machine would have no userland at all' >&2; exit 1; }; \
     tds=\"{root}/real-root{in:td-svc}/bin/td-svc\"; { [ -f \"$tds\" ] && [ -x \"$tds\" ]; } || { echo 'root tree: the td-svc binary is not packed/executable at real-root{in:td-svc}/bin/td-svc - no identity, no network, no sshd and no console' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-profiler\" 2>/dev/null)\" = \"{in:td-profiler}/bin/td-profiler\" ] || { echo 'root tree: /bin/td-profiler is not a symlink to the staged collector' >&2; exit 1; }; \
     tdp=\"{root}/real-root{in:td-profiler}/bin/td-profiler\"; { [ -f \"$tdp\" ] && [ -x \"$tdp\" ]; } || { echo 'root tree: td-profiler is not packed and executable' >&2; exit 1; }; \
     pindex=\"$root@PROFILER_OBJECT_INDEX@\"; [ -s \"$pindex\" ] || { echo 'root tree: deployment profiler object index is absent or empty' >&2; exit 1; }; \
     [ \"$(head -n 1 \"$pindex\")\" = td-profiler-objects-v1 ] || { echo 'root tree: deployment profiler object index has the wrong header' >&2; exit 1; }; \
     netrow=$(grep -F \"{in:td-net}/bin/td-net\" \"$pindex\") || { echo 'root tree: deployment profiler object index omits td-net' >&2; exit 1; }; \
     case \"$netrow\" in *';assembly-boundary=1'*) : ;; *) echo 'root tree: deployment profiler object index omits the td-net assembly boundary' >&2; exit 1;; esac; \
     [ \"$(readlink \"$root/bin/td-jail\" 2>/dev/null)\" = \"{in:td-jail}/bin/td-jail\" ] || { echo 'root tree: /bin/td-jail is not a symlink to the staged confinement boundary' >&2; exit 1; }; \
     tdj=\"{root}/real-root{in:td-jail}/bin/td-jail\"; { [ -f \"$tdj\" ] && [ -x \"$tdj\" ]; } || { echo 'root tree: td-jail is not packed and executable, so the running-kernel transition oracle cannot run' >&2; exit 1; }; \
     @DESKTOP{@\
     printf '%s\\n' \"$init_list\" | grep -q -x -F lib/firmware/ath11k/WCN6855/hw2.0/amss.bin || { echo 'deployment initramfs: the device firmware is missing' >&2; exit 1; }; \
     [ \"$(readlink \"$root/lib/firmware\" 2>/dev/null)\" = \"{in:device-firmware}/lib/firmware\" ] || { echo 'root tree: /lib/firmware does not name the device firmware' >&2; exit 1; }; \
     [ -f \"{root}/real-root{in:device-firmware}/lib/firmware/ath11k/WCN6855/hw2.0/amss.bin\" ] || { echo 'root tree: the device firmware is not packed' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-seatd\" 2>/dev/null)\" = \"{in:td-seatd}/bin/td-seatd\" ] || { echo 'root tree: /bin/td-seatd is not a symlink to the staged single-user seat assigner' >&2; exit 1; }; \
     seat=\"{root}/real-root{in:td-seatd}/bin/td-seatd\"; { [ -f \"$seat\" ] && [ -x \"$seat\" ]; } || { echo 'root tree: td-seatd is not packed and executable' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-audio\" 2>/dev/null)\" = \"{in:td-audio}/bin/td-audio\" ] || { echo 'root tree: /bin/td-audio is not a symlink to the staged audio daemon' >&2; exit 1; }; \
     audio=\"{root}/real-root{in:td-audio}/bin/td-audio\"; { [ -f \"$audio\" ] && [ -x \"$audio\" ]; } || { echo 'root tree: td-audio is not packed and executable' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-compositor\" 2>/dev/null)\" = \"{in:td-compositor}/bin/td-compositor\" ] || { echo 'root tree: /bin/td-compositor is not a symlink to the staged software Wayland compositor' >&2; exit 1; }; \
     compositor=\"{root}/real-root{in:td-compositor}/bin/td-compositor\"; { [ -f \"$compositor\" ] && [ -x \"$compositor\" ]; } || { echo 'root tree: td-compositor is not packed and executable' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-term\" 2>/dev/null)\" = \"{in:td-term}/bin/td-term\" ] || { echo 'root tree: /bin/td-term is not a symlink to the staged terminal' >&2; exit 1; }; \
     tdterm=\"{root}/real-root{in:td-term}/bin/td-term\"; { [ -f \"$tdterm\" ] && [ -x \"$tdterm\" ]; } || { echo 'root tree: td-term is not packed/executable at real-root{in:td-term}/bin/td-term - the /bin/td-term symlink would dangle' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-ctl\" 2>/dev/null)\" = \"{in:td-compositor}/bin/td-ctl\" ] || { echo 'root tree: /bin/td-ctl is not a symlink to the staged control client' >&2; exit 1; }; \
     tdctl=\"{root}/real-root{in:td-compositor}/bin/td-ctl\"; { [ -f \"$tdctl\" ] && [ -x \"$tdctl\" ]; } || { echo 'root tree: td-ctl is not packed/executable at real-root{in:td-compositor}/bin/td-ctl - the /bin/td-ctl symlink would dangle' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-busd\" 2>/dev/null)\" = \"{in:td-busd}/bin/td-busd\" ] || { echo 'root tree: /bin/td-busd is not a symlink to the staged session bus broker - the busd unit names it in full, so this is the only thing standing between that unit and exec-ing nothing' >&2; exit 1; }; \
     tdbusd=\"{root}/real-root{in:td-busd}/bin/td-busd\"; { [ -f \"$tdbusd\" ] && [ -x \"$tdbusd\" ]; } || { echo 'root tree: td-busd is not packed/executable at real-root{in:td-busd}/bin/td-busd - the /bin/td-busd symlink would dangle' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-fetchd\" 2>/dev/null)\" = \"{in:td-net}/bin/td-net\" ] || { echo 'root tree: /bin/td-fetchd is not a symlink to the staged td-net multicall - the fetchd unit names it in full, so this is the only thing standing between that unit and exec-ing nothing' >&2; exit 1; }; \
     @}DESKTOP@\
     [ \"$(readlink \"$root/bin/td-feed\" 2>/dev/null)\" = \"{in:td-net}/bin/td-net\" ] || { echo 'root tree: /bin/td-feed must select the shipped source consumer' >&2; exit 1; }; \
     @DESKTOP{@\
     [ \"$(readlink \"$root/bin/td-app\" 2>/dev/null)\" = \"{in:td-net}/bin/td-net\" ] || { echo 'root tree: /bin/td-app must select the Flathub cache applet td-jail runs' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-test-https\" 2>/dev/null)\" = \"{in:td-net}/bin/td-net\" ] || { echo 'root tree: /bin/td-test-https must select the Firefox HTTPS origin applet' >&2; exit 1; }; \
     @}DESKTOP@\
     [ ! -e \"$root/bin/openssl\" ] && [ ! -L \"$root/bin/openssl\" ] || { echo 'root tree: an openssl command entered the image' >&2; exit 1; }; \
     @DESKTOP{@\
     tdfetchd=\"{root}/real-root{in:td-net}/bin/td-net\"; { [ -f \"$tdfetchd\" ] && [ -x \"$tdfetchd\" ]; } || { echo 'root tree: td-net is not packed/executable at real-root{in:td-net}/bin/td-net - the /bin/td-fetchd symlink would dangle and the fetchd unit would exec nothing' >&2; exit 1; }; \
     @}DESKTOP@\
     @SERVER{@\
     tdnet=\"{root}/real-root{in:td-net}/bin/td-net\"; { [ -f \"$tdnet\" ] && [ -x \"$tdnet\" ]; } || { echo 'root tree: td-net is not packed/executable at real-root{in:td-net}/bin/td-net - /bin/td-feed and the Rust launchers would dangle' >&2; exit 1; }; \
     @SERVER_ABSENT_BIN@ \
     @}SERVER@\
     @DESKTOP{@\
     [ \"$(readlink \"$root/bin/td-portal\" 2>/dev/null)\" = \"{in:td-portal}/bin/td-portal\" ] || { echo 'root tree: /bin/td-portal is not a symlink to the staged Settings portal' >&2; exit 1; }; \
     tdportal=\"{root}/real-root{in:td-portal}/bin/td-portal\"; { [ -f \"$tdportal\" ] && [ -x \"$tdportal\" ]; } || { echo 'root tree: td-portal is not packed/executable at real-root{in:td-portal}/bin/td-portal - the portal supervisor, child, and live probe would all fail' >&2; exit 1; }; \
     for a in @UNLINKED_APPLICATIONS@; do \
         if [ -e \"$root/bin/$a\" ] || [ -L \"$root/bin/$a\" ]; then echo \"root tree: /bin/$a is packed, but td-authd starts $a by argv[0] and a shell launch would only be refused\" >&2; exit 1; fi; \
     done; \
     @}DESKTOP@\
     [ -f \"@TERMINFO_ENTRY@\" ] || { echo 'root tree: the td-term terminfo entry is not packed, so /etc/terminfo resolves to a tree without it' >&2; exit 1; }; \
     [ \"$(ls -ld \"@TERMINFO_ENTRY@\" | cut -c1-10)\" = -r--r--r-- ] || { echo 'root tree: the td-term terminfo entry is not read-only (0444), the mode td-jail admits it at, so every terminal launch would be refused' >&2; exit 1; }; \
     tdsplan=$(\"$tds\" check -f \"$root@TD_SVC_CONF@\" 2>&1) || { echo 'td-svc check REJECTED the unit table this image ships - the boot would run a table the supervisor only partly understood. Its diagnostics:' >&2; printf '%s\\n' \"$tdsplan\" >&2; exit 1; }; \
     for u in @TD_SVC_UNITS@; do \
         printf '%s\\n' \"$tdsplan\" | grep -q -E \"^[0-9]+\\. $u\\$\" || { echo \"td-svc check resolved a start order without '$u' - a unit the inittab used to run is missing from the plan\" >&2; exit 1; }; \
     done; \
     : 'Order as the SHIPPED binary resolves the SHIPPED table. This cannot see a'; \
     : 'DELETED after= edge - ties break in declaration order, so dropping one leaves'; \
     : 'the plan identical. the_declared_edges_are_exactly_these pins the edge set on'; \
     : 'the host; this pins that td-svc itself still resolves them this way.'; \
     svcpos() { printf '%s\\n' \"$tdsplan\" | grep -n -E \"^[0-9]+\\. $1\\$\" | cut -d: -f1; }; \
     @DESKTOP{@\
     hn=$(svcpos hostname); fb=$(svcpos td-firstboot); rc=$(svcpos rootcheck); pf=$(svcpos profiler); pe=$(svcpos profiler-evidence); st=$(svcpos seat); au=$(svcpos audio); nu=$(svcpos netup); wl=$(svcpos wayland); tm=$(svcpos terminal); ff=$(svcpos firefox); fe=$(svcpos firefox-evidence); bs=$(svcpos bootsuccess); sd=$(svcpos sshd); gr=$(svcpos greeter); bd=$(svcpos busd); po=$(svcpos portal); pv=$(svcpos portal-evidence); \
     @}DESKTOP@\
     @SERVER{@\
     md=$(svcpos metadata); hn=$(svcpos hostname); fb=$(svcpos td-firstboot); rc=$(svcpos rootcheck); pf=$(svcpos profiler); pe=$(svcpos profiler-evidence); nu=$(svcpos netup); cm=$(svcpos cloud-metadata); bs=$(svcpos bootsuccess); hw=$(svcpos healthwatch); sd=$(svcpos sshd); \
     [ \"$nu\" -lt \"$cm\" ] && [ \"$cm\" -lt \"$bs\" ] || { echo 'td-svc would not serialize netup -> cloud-metadata -> bootsuccess - the metadata service needs the lease, and health checks the hostname it may set' >&2; exit 1; }; \
     [ \"$md\" -lt \"$hn\" ] || { echo 'td-svc would start hostname before metadata - a seeded name must be saved before the hostname unit applies it' >&2; exit 1; }; \
     @}SERVER@\
     [ \"$hn\" -lt \"$fb\" ] || { echo 'td-svc would not serialize hostname before td-firstboot - init ran every sysinit line to completion before the next, and td-svc starts settled units in the same pass' >&2; exit 1; }; \
     [ \"$fb\" -lt \"$rc\" ] || { echo 'td-svc would start rootcheck before td-firstboot - rootcheck asserts the identity td-firstboot mints is readable' >&2; exit 1; }; \
     [ \"$rc\" -lt \"$pf\" ] && [ \"$pf\" -lt \"$pe\" ] || { echo 'td-svc would not serialize rootcheck -> profiler -> profiler evidence' >&2; exit 1; }; \
     [ \"$rc\" -lt \"$nu\" ] || { echo 'td-svc would start netup before rootcheck - networking must follow the read-only-root self-check' >&2; exit 1; }; \
     [ \"$nu\" -lt \"$sd\" ] || { echo 'td-svc would start sshd before netup - sshd binds loopback, which netup brings up' >&2; exit 1; }; \
     [ \"$fb\" -lt \"$sd\" ] || { echo 'td-svc would start sshd before td-firstboot - sshd is fail-closed on the host key td-firstboot mints, so it would refuse to start on every boot' >&2; exit 1; }; \
     @DESKTOP{@\
     [ \"$nu\" -lt \"$gr\" ] || { echo 'td-svc would start the greeter before netup' >&2; exit 1; }; \
     [ \"$rc\" -lt \"$st\" ] && [ \"$st\" -lt \"$wl\" ] && [ \"$wl\" -lt \"$tm\" ] && [ \"$wl\" -lt \"$ff\" ] && [ \"$ff\" -lt \"$fe\" ] && [ \"$tm\" -lt \"$bs\" ] && [ \"$pe\" -lt \"$bs\" ] || { echo 'td-svc would not serialize rootcheck -> seat -> wayland, wayland -> terminal + Firefox evidence, and profiler evidence -> independent bootsuccess' >&2; exit 1; }; \
     [ \"$st\" -lt \"$au\" ] && [ \"$au\" -lt \"$ff\" ] || { echo 'td-svc would not serialize seat -> audio -> Firefox' >&2; exit 1; }; \
     [ \"$st\" -lt \"$bd\" ] && [ \"$bd\" -lt \"$bs\" ] || { echo 'td-svc would not serialize seat -> busd -> bootsuccess - the broker binds in the UID-992 runtime td-firstboot publishes, and /etc/bootsuccess probes the RUNNING broker rather than a selftest' >&2; exit 1; }; \
     [ \"$bd\" -lt \"$po\" ] && [ \"$po\" -lt \"$pv\" ] && [ \"$po\" -lt \"$ff\" ] || { echo 'td-svc would not serialize busd -> portal -> live portal evidence and Firefox' >&2; exit 1; }; \
     @}DESKTOP@\
     @SERVER{@\
     [ \"$pe\" -lt \"$bs\" ] && [ \"$sd\" -lt \"$bs\" ] || { echo 'td-svc would not serialize profiler evidence and sshd before bootsuccess - a server is healthy only once its way in listens' >&2; exit 1; }; \
     [ \"$bs\" -lt \"$hw\" ] || { echo 'td-svc would start healthwatch before bootsuccess decided - a server would reboot a healthy boot' >&2; exit 1; }; \
     @}SERVER@\
     mkdir -p '{root}/pivot-probe' && cp \"$tdi\" '{root}/pivot-probe/init' || { echo 'root tree: could not build the switch_root probe NEWROOT' >&2; exit 1; }; \
     tdipiv=$(\"$tdi\" switch_root '{root}/pivot-probe' /init 2>&1) && { echo 'td-init switch_root ACCEPTED a NEWROOT that is not a mount point - the last refusal standing between a bad pivot and a panicked kernel is gone' >&2; exit 1; }; \
     case \"$tdipiv\" in *'not a mount point'*) : ;; *) echo \"td-init switch_root refused a non-mount NEWROOT for the WRONG reason, so the mount-point guard is untested: $tdipiv\" >&2; exit 1;; esac; \
     [ \"$(readlink \"$root/home\")\" = var/home ] || { echo 'root tree: /home must point to var/home' >&2; exit 1; }; \
     [ \"$(readlink \"$root/root\")\" = var/root ] || { echo 'root tree: /root must point to var/root' >&2; exit 1; }; \
     if [ -e \"$root/bin/busybox\" ] || [ -L \"$root/bin/busybox\" ]; then echo 'root tree: /bin/busybox is packed - the multicall left this image with its last applet, and a symlink is how it would come back' >&2; exit 1; fi; \
     for a in @DROPPED_APPLETS@; do \
         if [ -e \"$root/bin/$a\" ] || [ -L \"$root/bin/$a\" ]; then echo \"root tree: /bin/$a is packed, but '$a' is in DROPPED_APPLETS - the busybox retirement dropped this name rather than reimplementing it\" >&2; exit 1; fi; \
         if printf '%s\\n' \"$selector_list\" | grep -q -x -F \"bin/$a\"; then echo \"selector initramfs: bin/$a is packed, but '$a' is in DROPPED_APPLETS\" >&2; exit 1; fi; \
         if printf '%s\\n' \"$init_list\" | grep -q -x -F \"bin/$a\"; then echo \"deployment initramfs: bin/$a is packed, but '$a' is in DROPPED_APPLETS\" >&2; exit 1; fi; \
     done; \
     uu=\"{root}/real-root{in:uutils}/bin/coreutils\"; uutgt=\"{in:uutils}/bin/coreutils\"; \
     { [ -f \"$uu\" ] && [ -x \"$uu\" ]; } || { echo 'root tree: the uutils coreutils multicall is not packed at real-root{in:uutils}/bin/coreutils - the /bin coreutils symlinks would all dangle (#547)' >&2; exit 1; }; \
     folded=$(printf 'abcd\\n' | \"$uu\" fold -b -w 2) || exit 1; \
     [ \"$folded\" = \"$(printf 'ab\\ncd')\" ] || exit 1; \
     identity=$(\"$uu\" stat -c '%d %i %.9Z' \"$root/bin/sh\") || exit 1; \
     printf '%s\\n' \"$identity\" | grep -Eq '^[0-9]+ [0-9]+ [0-9]+\\.[0-9]{9}$' || exit 1; \
     for a in @UUTILS_APPLETS@; do \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"$uutgt\" ] || { echo \"root tree: /bin/$a is not a symlink to the staged uutils multicall ($uutgt) - the uutils /bin farm regressed (#547)\" >&2; exit 1; }; \
     done; \
     rg=\"{root}/real-root{in:ripgrep}/bin/rg\"; rgtgt=\"{in:ripgrep}/bin/rg\"; \
     { [ -f \"$rg\" ] && [ -x \"$rg\" ]; } || { echo 'root tree: ripgrep is not packed/executable at real-root{in:ripgrep}/bin/rg - /bin/rg would dangle and StageRuntimeClosure did not stage it' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/rg\" 2>/dev/null)\" = \"$rgtgt\" ] || { echo 'root tree: /bin/rg is not a symlink to staged ripgrep' >&2; exit 1; }; \
     fd=\"{root}/real-root{in:fd}/bin/fd\"; fdtgt=\"{in:fd}/bin/fd\"; \
     { [ -f \"$fd\" ] && [ -x \"$fd\" ]; } || { echo 'root tree: fd is not packed/executable at real-root{in:fd}/bin/fd - /bin/fd would dangle and StageRuntimeClosure did not stage it' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/fd\" 2>/dev/null)\" = \"$fdtgt\" ] || { echo 'root tree: /bin/fd is not a symlink to staged fd' >&2; exit 1; }; \
     git=\"{root}/real-root{in:git-x86-64}/bin/git\"; gittgt=\"{in:git-x86-64}/bin/git\"; \
     { [ -f \"$git\" ] && [ -x \"$git\" ]; } || { echo 'root tree: Git is not packed/executable at real-root{in:git-x86-64}/bin/git - /bin/git would dangle and StageRuntimeClosure did not stage it' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/git\" 2>/dev/null)\" = \"$gittgt\" ] || { echo 'root tree: /bin/git is not a symlink to staged Git' >&2; exit 1; }; \
     for a in git-receive-pack git-upload-archive git-upload-pack; do \
         githelper=\"{root}/real-root{in:git-x86-64}/bin/$a\"; \
         { [ -f \"$githelper\" ] && [ -x \"$githelper\" ]; } || { echo \"root tree: $a is not packed/executable at real-root{in:git-x86-64}/bin/$a - /bin/$a would dangle\" >&2; exit 1; }; \
         [ \"$(readlink \"$root/bin/$a\" 2>/dev/null)\" = \"{in:git-x86-64}/bin/$a\" ] || { echo \"root tree: /bin/$a is not a symlink to staged Git\" >&2; exit 1; }; \
     done; \
     [ -s \"{root}/real-root{in:ca-certificates}/share/ca-certificates/ca-bundle.crt\" ] || { echo 'root tree: the pinned CA bundle is missing or empty' >&2; exit 1; }; \
     [ \"$(readlink \"$root/etc/ssl/certs/ca-certificates.crt\" 2>/dev/null)\" = \"{in:ca-certificates}/share/ca-certificates/ca-bundle.crt\" ] || { echo 'root tree: the CA path does not resolve to the pinned bundle' >&2; exit 1; }; \
     for pair in ssh:td-ssh ssh-keygen:td-ssh-keygen td-ssh:td-ssh td-ssh-keygen:td-ssh-keygen td-sshd:td-sshd; do \
         name=${pair%:*}; binary=${pair#*:}; \
         [ \"$(readlink \"$root/bin/$name\" 2>/dev/null)\" = \"{in:td-ssh}/bin/$binary\" ] && [ -f \"$root{in:td-ssh}/bin/$binary\" ] && [ -x \"$root{in:td-ssh}/bin/$binary\" ] || { echo \"root tree: /bin/$name must be a symlink to the packed td-ssh $binary\" >&2; exit 1; }; \
         [ -f \"$root{in:td-ssh}/lib/debug/bin/$binary.debug\" ] || { echo \"root tree: td-ssh $binary lacks its debug companion\" >&2; exit 1; }; \
     done; \
     store=\"$root{in:td-ssh}\"; store=${store%/*}; \
     for absent in \"$root\"/bin/sshd \"$root\"/bin/scp \"$root\"/bin/sftp \"$root\"/bin/sftp-server \"$root\"/bin/ssh-add \"$root\"/bin/ssh-agent \"$root\"/bin/ssh-keyscan \"$root\"/bin/ssh-keysign \"$root\"/libexec/sshd-session \"$root\"/libexec/sshd-auth \"$root\"/libexec/sftp-server \"$root\"/libexec/ssh-keysign \"$store\"/*openssh* \"$store\"/*/bin/sshd \"$store\"/*/bin/scp \"$store\"/*/bin/sftp \"$store\"/*/bin/sftp-server \"$store\"/*/bin/ssh-add \"$store\"/*/bin/ssh-agent \"$store\"/*/bin/ssh-keyscan \"$store\"/*/bin/ssh-keysign \"$store\"/*/libexec/sftp-server \"$store\"/*/libexec/ssh-keysign \"$store\"/*/libexec/ssh-pkcs11-helper \"$store\"/*/libexec/ssh-sk-helper \"$store\"/*/libexec/sshd-session \"$store\"/*/libexec/sshd-auth; do \
         [ ! -e \"$absent\" ] && [ ! -L \"$absent\" ] || { echo \"root tree: OpenSSH leftover $absent is in the image\" >&2; exit 1; }; \
     done; \
     tdf=\"{root}/real-root{in:td-firstboot}/bin/td-firstboot\"; tdftgt=\"{in:td-firstboot}/bin/td-firstboot\"; \
     { [ -f \"$tdf\" ] && [ -x \"$tdf\" ]; } || { echo 'root tree: the td-firstboot binary is not packed/executable at real-root{in:td-firstboot}/bin/td-firstboot - the sysinit job would fail and the machine would have no identity, so td-sshd would refuse to start' >&2; exit 1; }; \
     [ \"$(readlink \"$root/bin/td-firstboot\" 2>/dev/null)\" = \"$tdftgt\" ] || { echo 'root tree: /bin/td-firstboot is not a symlink to the staged identity provisioner' >&2; exit 1; }; \
     \"$tdf\" --help >/dev/null 2>&1 || { echo 'the packed td-firstboot does not run (it is static with an empty closure, so it must)' >&2; exit 1; }; \
     \"$tdf\" --nonesuch >/dev/null 2>&1; [ $? -eq 2 ] || { echo 'td-firstboot must exit 2 on an unknown argument (usage error) rather than provisioning something unasked' >&2; exit 1; }; \
     dsz=$(wc -c < \"$disk\"); \
     [ \"$dsz\" -ge 4096 ] || { echo \"root.erofs: implausibly small ($dsz bytes)\" >&2; exit 1; }; \
     set -- $(od -An -tx1 -j 1024 -N 4 \"$disk\"); \
     [ \"$1$2$3$4\" = e2e1f5e0 ] || { echo 'root.erofs: missing EROFS superblock magic at byte 1024' >&2; exit 1; }; \
     [ \"$(wc -l < \"$manifest\")\" -eq 4 ] || { echo 'manifest: expected header plus exactly three boot payload entries' >&2; exit 1; }; \
     [ \"$(head -n 1 \"$manifest\")\" = td-deployment-v1 ] || { echo 'manifest: unsupported or missing td-deployment-v1 header' >&2; exit 1; }; \
     for a in bzImage initramfs.cpio root.erofs; do \
         grep -q -E \"^[0-9a-f]{64}  $a$\" \"$manifest\" || { echo \"manifest: missing strict SHA-256 entry for $a\" >&2; exit 1; }; \
     done")
        .replace("@ETC_FILES@", &shape_etc_files(sys).join(" "))
        .replace("@SERVER_ABSENT_BIN@", server_absent_bin)
        // Validate EVERY packed applet, not just the greeter-critical few. Names are all
        // shell-safe identifiers, so a space-joined `for` list is safe unquoted. Compare
        // symlink text without resolving it: a /bin link names its target as the booted
        // root sees it, not as this scratch tree holds it. The headless boot oracle
        // executes uutils after pivoting and remains the behavioral runtime check.
        // The dropped-name sweep tests -e AND -L because a repacked /bin entry pointing at a
        // target the build tree does not hold is DANGLING, which -e alone reads as absent.
        .replace("@DROPPED_APPLETS@", &DROPPED_APPLETS.join(" "))
        .replace("@UUTILS_APPLETS@", &UUTILS_APPLETS.join(" "))
        .replace("@TD_UTIL_APPLETS@", &TD_UTIL_APPLETS.join(" "))
        .replace("@TD_TXT_APPLETS@", &TD_TXT_APPLETS.join(" "))
        .replace("@TD_SH_APPLETS@", &TD_SH_APPLETS.join(" "))
        .replace("@TD_INIT_APPLETS@", &td_init_applets().join(" "))
        .replace("@TD_LOGIN_APPLETS@", &TD_LOGIN_APPLETS.join(" "))
        .replace(
            "@UNLINKED_APPLICATIONS@",
            &application_names(sys).join(" "),
        )
        .replace("@TD_SVC_UNITS@", &td_svc_units(sys).join(" "))
        .replace("@TD_SVC_CONF@", TD_SVC_CONF)
        .replace("@TERMINFO_ENTRY@", TERMINFO_ENTRY)
        .replace("@PROFILER_OBJECT_INDEX@", PROFILER_OBJECT_INDEX)
        .replace("@TD_SVC_CONF_NAME@", td_svc_conf_etc_name())
        .replace(
            "@TD_PORTAL_SETTINGS_NAME@",
            td_portal_settings_etc_name(),
        )
        .replace(
            "@APPLICATION_CONFIG_NAME@",
            application_etc_name(APPLICATION_CONFIG),
        )
        .replace(
            "@APPLICATION_REGISTRY_NAME@",
            application_etc_name(APPLICATION_REGISTRY),
        )
        .replace(
            "@APPLICATION_LAUNCHER_NAME@",
            application_etc_name(APPLICATION_LAUNCHER_TABLE),
        )
        .replace("@APPLICATION_COUNT@", &sys.applications.len().to_string())
        .replace("@BUS_APPLICATION_POLICY_NAME@", application_etc_name(BUS_APPLICATION_POLICY))
        .replace("@ELEVATION_TABLE_NAME@", application_etc_name(ELEVATION_TABLE))

        // `<etc path>=<target>` pairs, and the etc paths alone. Both lists are
        // space-joined and unquoted in the script, which
        // `mutable_etc_paths_are_shell_safe_and_well_formed` keeps safe.
        .replace(
            "@MUTABLE_ETC@",
            &MUTABLE_ETC
                .iter()
                .map(|entry| format!("{}={}", entry.etc, entry.target))
                .collect::<Vec<_>>()
                .join(" "),
        )
        .replace("@MUTABLE_ETC_NAMES@", &mutable_etc_names().join(" "))
        .replace(
            "@IMMUTABLE_ETC@",
            &immutable
                .iter()
                .map(|entry| format!("{}={}", entry.etc, entry.target))
                .collect::<Vec<_>>()
                .join(" "),
        )
        .replace(
            "@IMMUTABLE_ETC_NAMES@",
            &immutable
                .iter()
                .map(|entry| entry.etc)
                .collect::<Vec<_>>()
                .join(" "),
        )
        .replace("@IMMUTABLE_ETC_COUNT@", &immutable.len().to_string())
        // Each reason rides into the generated script as a `:` no-op, the form
        // this file already uses for in-script commentary. A hole in the
        // read-only /etc should say why it is there where it is checked.
        .replace(
            "@IMMUTABLE_ETC_WHY@",
            &immutable
                .iter()
                .map(|entry| format!(": '/etc/{}: {}'", entry.etc, entry.why))
                .collect::<Vec<_>>()
                .join("; "),
        )
        // One glob per directory the table uses, relative to /etc — a sweep for
        // symlinks the table does not name. Globs rather than a recursive walk
        // because the ladder guard bans the host directory-walk tools by name, and
        // because the table is what decides which directories can hold one.
        .replace("@ETC_GLOBS@", &etc_globs(sys).join(" "))
        .replace("@ETC_DIRS@", &etc_dirs(sys).join(" "))
        .replace("@MUTABLE_ETC_COUNT@", &MUTABLE_ETC.len().to_string())
}

/// The generated /etc files the shape check requires as regular files.
fn shape_etc_files(sys: &SystemDef) -> Vec<&'static str> {
    if sys.desktop() {
        vec![
            "passwd",
            "group",
            "hostname-default",
            "os-release",
            application_etc_name(BUS_APPLICATION_POLICY),
            td_portal_settings_etc_name(),
            "mutable-state",
            "inittab",
            td_svc_conf_etc_name(),
            application_etc_name(APPLICATION_CONFIG),
            "profile",
            "autologin",
            "tty-session",
            "shutdown",
            "rootcheck",
            "netup",
            "bootsuccess",
            "bootfail",
        ]
    } else {
        vec![
            "passwd",
            "group",
            "hostname-default",
            "os-release",
            "mutable-state",
            "inittab",
            td_svc_conf_etc_name(),
            application_etc_name(APPLICATION_CONFIG),
            "profile",
            "shutdown",
            "rootcheck",
            "netup",
            "bootsuccess",
            HEALTHWATCH_ETC_NAME,
        ]
    }
}

const DESKTOP_OPEN: &str = "@DESKTOP{@";
const DESKTOP_CLOSE: &str = "@}DESKTOP@";
const SERVER_OPEN: &str = "@SERVER{@";
const SERVER_CLOSE: &str = "@}SERVER@";

/// `text` with `profile`'s marked sections kept and the other profile's
/// removed, markers and all. Sections do not nest. An unmatched marker is
/// left in place, where the shell reads it as a command that does not exist,
/// so a malformed table fails the build rather than checking less.
fn profile_sections(profile: Profile, text: &str) -> String {
    let (keep, drop) = match profile {
        Profile::Desktop => ((DESKTOP_OPEN, DESKTOP_CLOSE), (SERVER_OPEN, SERVER_CLOSE)),
        Profile::Server => ((SERVER_OPEN, SERVER_CLOSE), (DESKTOP_OPEN, DESKTOP_CLOSE)),
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next_keep = rest.find(keep.0);
        let next_drop = rest.find(drop.0);
        let (at, (open, close), kept) = match (next_keep, next_drop) {
            (Some(k), Some(d)) if k < d => (k, keep, true),
            (Some(k), None) => (k, keep, true),
            (_, Some(d)) => (d, drop, false),
            (None, None) => break,
        };
        let body_start = at + open.len();
        let Some(body_len) = rest.get(body_start..).and_then(|body| body.find(close)) else {
            break;
        };
        let (Some(before), Some(body), Some(after)) = (
            rest.get(..at),
            rest.get(body_start..body_start + body_len),
            rest.get(body_start + body_len + close.len()..),
        ) else {
            break;
        };
        out.push_str(before);
        if kept {
            out.push_str(body);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The `/etc`-relative paths of the table, for the allowlist sweep.
fn mutable_etc_names() -> Vec<&'static str> {
    MUTABLE_ETC.iter().map(|entry| entry.etc).collect()
}

/// `*` plus one `<dir>/*` per subdirectory the table uses.
/// `*` and `.*` (a dot-name is not matched by `*`), plus the same pair inside every
/// directory the table declares. The dir-allowlist leg above is what makes that
/// scope a proof rather than a guess: no OTHER directory may exist under /etc.
fn etc_globs(sys: &SystemDef) -> Vec<String> {
    let mut globs = vec!["*".to_string(), ".*".to_string()];
    for dir in etc_dirs(sys) {
        globs.push(format!("{dir}/*"));
        globs.push(format!("{dir}/.*"));
    }
    globs
}

fn invalid_system_policy(sys: &SystemDef, why: &str) -> Recipe {
    let reason: String = why
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '-'
            }
        })
        .collect();
    failed_recipe(
        sys,
        format!("{{out}}/invalid-system-application-policy--{reason}"),
    )
}

fn failed_recipe(sys: &SystemDef, path: String) -> Recipe {
    Recipe::mesboot(sys.stem, "0.2").steps(vec![Step::Require {
        paths: vec![path],
        exec: false,
    }])
}

/// The root-relative directory the selector template is copied into; its
/// file name is the stock selector's own.
fn selector_template_dir() -> &'static str {
    td_boot_protocol::SELECTOR_TEMPLATE_PATH
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory)
}

pub fn recipe() -> Recipe {
    system_recipe(&allocation::Alloc::UNLIMITED, &SYSTEM)
}

/// The headless variant (`server-x86-64`), built by the same steps.
pub(super) fn server_recipe() -> Recipe {
    system_recipe(&allocation::Alloc::UNLIMITED, &SERVER)
}

/// The packages only the desktop packs: the session substrate, the td-ui
/// programs, in-guest update and installation, the development VM bridge,
/// the session authority and td-ui's faces.
const DESKTOP_INPUTS: &[&str] = &[
    "device-firmware",
    "jetbrains-mono-nerd-font",
    "noto-fonts",
    "td-taskmgr",
    "td-time",
    "td-disks",
    "td-review",
    "td-agent",
    "td-sandbox",
    "td-term",
    "td-photo",
    "td-editor",
    "td-pass",
    "td-desktop",
    "td-dua",
    "td-software",
    "td-mixer",
    "td-seatd",
    "td-vm-guest",
    "td-audio",
    "td-compositor",
    "td-busd",
    "td-portal",
];

/// `inputs` without `DESKTOP_INPUTS` unless `sys` is the desktop.
fn profile_inputs(sys: &SystemDef, inputs: &[&'static str]) -> Vec<&'static str> {
    inputs
        .iter()
        .copied()
        .filter(|input| sys.desktop() || !DESKTOP_INPUTS.contains(input))
        .collect()
}

/// The desktop's `/bin` names the server does not pack, from both profiles'
/// staging, so the server shape check's absent list cannot drift from it.
fn absent_bin_names(
    admission: &allocation::Alloc,
    server_steps: &[Step],
) -> Result<Vec<String>, RootError> {
    const BIN: &str = "{root}/real-root/bin/";
    let mut server = Vec::new();
    allocation::reserve_vec_exact(admission, &mut server, server_steps.len())?;
    for step in server_steps {
        if let Step::Symlink { link, .. } = step {
            if let Some(name) = link.strip_prefix(BIN) {
                allocation::push_in(admission, &mut server, name)?;
            }
        }
    }
    server.sort_unstable();
    let desktop = collect_root_steps(admission, Vec::new(), &SYSTEM)?;
    let mut names = Vec::new();
    for step in desktop {
        if let Step::Symlink { mut link, .. } = step {
            if link
                .strip_prefix(BIN)
                .is_some_and(|name| server.binary_search(&name).is_err())
            {
                link.drain(..BIN.len());
                allocation::push_in(admission, &mut names, link)?;
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

/// Reject a server image with a desktop-only link or an empty exclusion roster.
fn server_absent_bin_sweep(
    admission: &allocation::Alloc,
    steps: &[Step],
) -> Result<String, RootError> {
    let names = absent_bin_names(admission, steps)?;
    if names.is_empty() {
        return Ok(allocation::string_in(
            admission,
            "echo 'root tree: the desktop-only /bin roster could not be derived' >&2; exit 1;",
        )?);
    }
    const START: &str = "for a in ";
    const END: &str = "; do if [ -e \"$root/bin/$a\" ] || [ -L \"$root/bin/$a\" ]; then echo \"root tree: /bin/$a is packed, but a server packs no graphical, session, application, update or installation program\" >&2; exit 1; fi; done;";
    let size = names
        .iter()
        .try_fold(START.len() + END.len() + names.len() - 1, |size, name| {
            size.checked_add(name.len())
        })
        .ok_or(RootError::Storage)?;
    let mut sweep = String::new();
    allocation::reserve_string_in(admission, &mut sweep, size)?;
    allocation::push_str_in(admission, &mut sweep, START)?;
    for (index, name) in names.iter().enumerate() {
        if index > 0 {
            allocation::push_str_in(admission, &mut sweep, " ")?;
        }
        allocation::push_str_in(admission, &mut sweep, name)?;
    }
    allocation::push_str_in(admission, &mut sweep, END)?;
    Ok(sweep)
}

fn system_recipe(admission: &allocation::Alloc, sys: &SystemDef) -> Recipe {
    // The registry takes infallible constructors. Prepare its failure result
    // before trying any of this profile's reservations.
    let refused = failed_recipe(sys, "{out}/system-root-step-storage-refused".into());
    match try_system_recipe(admission, sys) {
        Ok(recipe) => recipe,
        Err(RootError::Storage) => refused,
        Err(RootError::Policy(reason)) => invalid_system_policy(sys, &reason),
    }
}

fn try_system_recipe(admission: &allocation::Alloc, sys: &SystemDef) -> Result<Recipe, RootError> {
    // The recipe's own shell steps run under td-sh with the post-Rust tool
    // farm; nothing the farm links is packed by that route.
    let steps = vec![
        post_rust_tool_farm(),
        Step::MkDir {
            path: "{out}".into(),
        },
    ];

    // 1) Stage the real-root tree in build scratch. WriteFile exposes a fixed
    //    mode. Every staged copy is made writable by its owner, so the td-term terminfo
    //    entry goes back to 0444, the mode td-jail's terminal grant admits
    //    the file it binds at; the packer keeps modes as staged.
    let mut steps = collect_root_steps(admission, steps, sys)?;
    let absent = if sys.desktop() {
        String::new()
    } else {
        server_absent_bin_sweep(admission, &steps)?
    };
    let mut add = |step| allocation::push_in(admission, &mut steps, step);
    // Both profiles reserve the primary session's principals; the elevation
    // and bus tables are the desktop's alone.
    let mut read_only_tables = format!(" '{{root}}/real-root{PRINCIPALS_PATH}'");
    if sys.desktop() {
        allocation::write_fmt_in(
            admission,
            &mut read_only_tables,
            format_args!(
            " '{{root}}/real-root{ELEVATION_TABLE}' '{{root}}/real-root{BUS_APPLICATION_POLICY}'"
        ),
        )
        .map_err(|_| RootError::Storage)?;
    }
    add(
        Step::run(
            "{out}",
            &[
                POST_RUST_SH,
                "-c",
                &format!(
                    "chmod 0755 '{{root}}/real-root' && chmod 0444 '{TERMINFO_ENTRY}'{read_only_tables}"
                ),
            ],
        )
        .env("PATH", "{tools}"),
    )?;

    // A desktop must declare its applications, each it ships in the image
    // with a carried ledger row (td-authd allocates a Flathub one's at
    // install); a server must declare none.
    let mut check_principals = vec![
        "{in:td-firstboot}/bin/td-firstboot",
        "check-principals",
        "{root}/real-root",
    ];
    if sys.desktop() {
        allocation::push_in(admission, &mut check_principals, "--applications")?;
    }
    add(Step::run("{root}", &check_principals))?;

    add(Step::run(
        "{root}",
        &[
            "{in:td-firstboot}/bin/td-firstboot",
            "check-primary-name",
            "{root}/real-root",
            UI_USER,
        ],
    ))?;

    // 2) Pack distinct direct-boot selector and selected-deployment initramfs
    //    artifacts. Only the selector contains td-kexec.
    add(Step::WriteFile {
        path: "{root}/selector-init".into(),
        content: build_selector_init(),
        exec: true,
    })?;
    add(Step::WriteFile {
        path: "{root}/selector.spec".into(),
        content: build_initramfs_spec("selector-init", Phase::Selector),
        exec: false,
    })?;
    add(Step::WriteFile {
        path: "{root}/deployment-init".into(),
        content: build_deployment_init(sys),
        exec: true,
    })?;
    add(Step::WriteFile {
        path: LOGIN_TIER_SOURCE.into(),
        content: LOGIN_TIER_MARKER.into(),
        exec: false,
    })?;
    add(Step::WriteFile {
        path: "{root}/deployment.spec".into(),
        content: deployment_spec(sys),
        exec: false,
    })?;
    add(
        Step::run(
            "{root}",
            &[
                POST_RUST_SH,
                "-c",
                "'{in:td-util}/bin/td-util' gen_init_cpio -t 1 '{root}/selector.spec' > '{root}/selector-initramfs.cpio' && \
                 '{in:td-util}/bin/td-util' gen_init_cpio -t 1 '{root}/deployment.spec' > '{root}/initramfs.cpio'",
            ],
        )
        .env("PATH", "{tools}"),
    )?;

    // 3) Materialise the first-class deployment bundle. PackErofs is executed
    //    by the derivation engine itself, never exposed to recipe argv/PATH.
    add(Step::MkDir {
        path: "{out}/deployment".into(),
    })?;
    add(Step::MkDir {
        path: "{out}/boot".into(),
    })?;
    add(Step::CopyFiles {
        files: vec![
            "{in:linux-x86-64}/bzImage".into(),
            "{root}/initramfs.cpio".into(),
        ],
        dest: "{out}/deployment".into(),
    })?;
    add(Step::CopyFiles {
        files: vec!["{root}/selector-initramfs.cpio".into()],
        dest: "{out}/boot".into(),
    })?;
    // The live installer's selector template, inside the image live-root
    // hashes rather than on the medium's unauthenticated ESP.
    add(Step::MkDir {
        path: format!("{{root}}/real-root/{}", selector_template_dir()),
    })?;
    add(Step::CopyFiles {
        files: vec!["{root}/selector-initramfs.cpio".into()],
        dest: format!("{{root}}/real-root/{}", selector_template_dir()),
    })?;
    add(Step::Sha256Manifest {
        output: "{out}/boot/manifest".into(),
        entries: vec![(
            "selector-initramfs.cpio".into(),
            "{out}/boot/selector-initramfs.cpio".into(),
        )],
    })?;
    add(Step::assert_debug_size(
        "{root}/real-root",
        "{out}/deployment/debug-size",
        "deployment",
        td_engine::target_profile::DEPLOYMENT_DEBUG_CEILING_BYTES,
    ))?;
    add(Step::PackErofs {
        root: "{root}/real-root".into(),
        output: "{out}/deployment/root.erofs".into(),
    })?;
    add(Step::Sha256Manifest {
        output: "{out}/deployment/manifest".into(),
        entries: vec![
            ("bzImage".into(), "{out}/deployment/bzImage".into()),
            (
                "initramfs.cpio".into(),
                "{out}/deployment/initramfs.cpio".into(),
            ),
            ("root.erofs".into(), "{out}/deployment/root.erofs".into()),
        ],
    })?;

    // 4) Require the complete contract and shape-check every payload.
    add(Step::Require {
        paths: vec![
            "{out}/deployment/bzImage".into(),
            "{out}/deployment/initramfs.cpio".into(),
            "{out}/deployment/root.erofs".into(),
            "{out}/deployment/manifest".into(),
            "{out}/deployment/debug-size".into(),
            "{out}/boot/selector-initramfs.cpio".into(),
            "{out}/boot/manifest".into(),
        ],
        exec: false,
    })?;
    add(Step::run(
        "{out}",
        &[POST_RUST_SH, "-c", &render_shape_check(sys, &absent)],
    )
    .env("PATH", "{tools}"))?;

    let recipe = Recipe::mesboot(sys.stem, "0.2")
        // This recipe's own steps run under td-sh with the post-Rust tool farm,
        //   which holds no awk (catalog's `a_farm_without_awk_runs_none`), so no
        //   ladder output is an input; `nothing_on_the_image_is_busybox` holds the image
        //   free of BusyBox.
        // linux-x86-64: the bzImage both boot phases run.
        // uutils: the dynamically-linked `coreutils` multicall packed as the /bin file/text
        //   userland (#547).
        // ripgrep/fd: dynamically linked Rust search tools exposed as /bin/rg and /bin/fd.
        // Git: the source-built client plus its executable helpers; its HTTP(S) helpers
        //   are td-net's.
        // ca-certificates: immutable Mozilla trust data at the conventional path.
        // tzdata: immutable compiled zones and geographic tables at /etc/zoneinfo.
        // jetbrains-mono-nerd-font: the pinned outline face at
        //   /etc/fonts/jetbrains-mono-nerd.
        // noto-fonts: the pinned proportional faces at /etc/fonts/noto.
        // cpu-microcode: both vendors' microcode for the deployment initramfs.
        // device-firmware: the files drivers ask the kernel's loader for, with
        //   their notices and licences, in a desktop's store and initramfs.
        // td-ssh: the static client, key tool and daemon (empty runtime closure,
        //   CopyTree'd), behind SSH_BIN_LINKS.
        // glibc-x86-64: the dynamic Rust userland's declared runtime input.
        //   StageRuntimeClosure reaches it from embedded store references and copies the whole
        //   content-addressed item.
        // td-netd: the static network bring-up daemon (empty runtime closure, CopyTree'd).
        // td-boot: static initramfs selector and root-side deployment helper (CopyTree'd).
        // td-kexec: confined selector-only kexec helper.
        // td-util: the static diagnostics multicall (empty runtime closure, CopyTree'd),
        //   serving the /bin farm those five names resolve through.
        // td-txt: the static text multicall (empty runtime closure, CopyTree'd), serving
        //   /bin/grep and /bin/sed. Unlike td-util's farm these are on the boot path —
        //   /etc/rootcheck and four other generated scripts grep /proc with them.
        // td-init: the static boot-glue multicall (empty runtime closure, CopyTree'd). Not a
        //   farm like the others: it is /init (PID 1), the deployment initramfs' pivot, and
        //   the sysinit hostname provisioner, so the image's boot path runs it on every boot.
        // td-firstboot: the static per-machine identity provisioner (empty runtime closure,
        //   CopyTree'd). One /bin entry, run once per boot as a sysinit job; it is what
        //   fills the /var targets the MUTABLE_ETC symlinks point at.
        // td-login: the static credential multicall (empty runtime closure, CopyTree'd),
        //   serving the /bin/login farm. Load-bearing like td-init rather than
        //   probe-only like td-util: `login-primary` is how the greeter is reached and
        //   `exec-primary` is how every unprivileged health leg runs. See
        //   td-login/THREAT-MODEL.md.
        // td-svc: the static service supervisor that starts every real-root job.
        // td-jail: the static application boundary; its target-kernel transition probe
        //   and the Firefox launch both run on every boot.
        // td-seatd/td-compositor: the static single-user UI substrate and terminal.
        // td-audio: the static ALSA/Pulse daemon for the service-only audio account.
        // td-busd: the static session D-Bus broker used by every Firefox launch.
        // td-portal: the static Settings service, activation supervisor, and
        //   unprivileged live client probe.
        // td-btrfs: static mkfs.btrfs for a live boot's volatile volume and a
        //   live installer's destination.
        // td-luks: static td-luks a live installer formats a
        //   device-bound volume with, and the deployment initramfs opens one.
        // post_rust_inputs adds the tool farm's providers (td-sh, td-txt,
        // td-util, uutils, all also packed), so the farm and this list cannot
        // drift apart.
        .native_inputs(&post_rust_inputs(&profile_inputs(
            sys,
            &[
                "linux-x86-64",
                "td-btrfs",
                "td-luks",
                "td-awk",
                "ripgrep",
                "fd",
                "git-x86-64",
                "ca-certificates",
                "tzdata",
                "jetbrains-mono-nerd-font",
                "noto-fonts",
                "device-firmware",
                "cpu-microcode",
                "glibc-x86-64",
                "td-ssh",
                "td-netd",
                "td-boot",
                "td-kexec",
                "td-init",
                "td-firstboot",
                "td-login",
                "td-authd",
                "td-svc",
                "td-profiler",
                "td-taskmgr",
                "td-time",
                "td-disks",
                "td-review",
                "td-agent",
                "td-sandbox",
                "td-term",
                "td-term-terminfo",
                "td-photo",
                "td-editor",
                "td-pass",
                "td-desktop",
                "td-dua",
                "td-software",
                "td-mixer",
                "td-jail",
                "td-seatd",
                "td-vm-guest",
                "td-update",
                "td-install",
                "td-setup",
                "td-audio",
                "td-compositor",
                "td-busd",
                "td-portal",
                "td-secret",
                "td-net",
                // Libraries retained for the on-demand compiler and linker.
                "gcc-runtime",
                "zlib-x86-64",
                "td-link-runtime",
            ],
        )))
        .steps(steps);
    let application_inputs = application_payload_inputs(sys);
    Ok(if application_inputs.is_empty() {
        recipe
    } else {
        recipe.payload_inputs(&application_inputs)
    })
}

#[cfg(test)]
#[path = "../../../td-firstboot/src/hostname.rs"]
mod hostname;

#[cfg(test)]
fn real_root_steps(admission: &allocation::Alloc, sys: &SystemDef) -> Result<Vec<Step>, String> {
    collect_root_steps(admission, Vec::new(), sys).map_err(|error| match error {
        RootError::Policy(reason) => reason,
        RootError::Storage => String::new(),
    })
}

#[cfg(test)]
fn desktop_only_bin(admission: &allocation::Alloc) -> Result<Vec<String>, RootError> {
    absent_bin_names(
        admission,
        &collect_root_steps(admission, Vec::new(), &SERVER)?,
    )
}

#[cfg(test)]
fn shape_check(admission: &allocation::Alloc, sys: &SystemDef) -> String {
    let sweep = if sys.desktop() {
        String::new()
    } else {
        server_absent_bin_sweep(admission, &real_root_steps(admission, sys).unwrap()).unwrap()
    };
    render_shape_check(sys, &sweep)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system secret guest probes jailed mail as its account.
    #[test]
    fn the_system_secret_guest_names_the_mail_account() {
        assert!(include_str!("../../../td-secret/src/system_vm.rs")
            .contains(&format!("const MAIL_ACCOUNT: &str = \"tda{MAIL_UID}\";")));
    }

    #[test]
    fn the_system_root_step_plan_admits_its_backing_before_returning_it() {
        let snapshot = |steps| {
            Recipe::mesboot("fixture", "1")
                .steps(steps)
                .to_json()
                .to_canonical()
        };
        for sys in [&SYSTEM, &SERVER] {
            let expected = snapshot(real_root_steps(&TEST_ALLOC, sys).unwrap());
            let first = (0..usize::BITS as usize).find(|count| {
                match real_root_steps(&allocation::Alloc::new(*count), sys) {
                    Err(reason) => {
                        assert!(reason.is_empty(), "{reason}");
                        false
                    }
                    Ok(steps) => {
                        assert_eq!(snapshot(steps), expected);
                        true
                    }
                }
            });
            assert!(first.is_some_and(|count| count > 0));
            assert_eq!(
                snapshot(real_root_steps(&TEST_ALLOC, sys).unwrap()),
                expected
            );
            let expected = try_system_recipe(&TEST_ALLOC, sys)
                .unwrap()
                .to_json()
                .to_canonical();
            let completed = (0..=128)
                .find(
                    |count| match try_system_recipe(&allocation::Alloc::new(*count), sys) {
                        Err(RootError::Storage) => false,
                        Err(RootError::Policy(reason)) => panic!("{reason}"),
                        Ok(recipe) => {
                            assert_eq!(recipe.to_json().to_canonical(), expected);
                            true
                        }
                    },
                )
                .expect("complete profile must fit its allowance");
            assert!(completed > first.unwrap());
            let refusal = system_recipe(&allocation::Alloc::new(completed - 1), sys);
            assert!(
                matches!(refusal.steps.as_deref(), Some([Step::Require { paths, .. }]) if paths == &["{out}/system-root-step-storage-refused"])
            );
            assert_eq!(
                system_recipe(&TEST_ALLOC, sys).to_json().to_canonical(),
                expected
            );
        }
    }

    /// Every unit whose leader is td-login declares `cgroup=session`, and no
    /// other unit does.
    ///
    /// td-login joins the uid-1000 session leaf before it drops privilege, so
    /// such a unit's processes leave any leaf td-svc made for it. Declaring it
    /// is what makes td-svc refuse a limit there instead of writing one into a
    /// cgroup the service does not occupy. The realistic regression is not a
    /// wrong declaration but a MISSING one on a unit added later, so this is
    /// derived from the `exec=` line rather than compared against a list — a
    /// list would have to be updated by the same person who forgot.
    #[test]
    fn a_unit_that_hands_its_process_to_td_login_says_so() {
        let handoff_leaders = [
            "/bin/td-login exec-primary ",
            "/bin/td-login exec-service-as tda",
            "/bin/td-authd application-start ",
        ];
        let mut session = Vec::new();
        let mut service = Vec::new();
        for (name, keys) in parse_td_svc_conf() {
            let exec = keys
                .iter()
                .find(|(key, _)| key == "exec")
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            let declared = keys.iter().any(|(k, v)| k == "cgroup" && v == "session");
            // Two ways a unit's LEADER becomes td-login: it is the leader, or a
            // shell leader `exec`s it and is replaced. The second is what the
            // first version of this test missed — `firefox` reaches td-login
            // through `sh -c '… exec …'`, so a prefix match called it a service
            // and would have let a limit be written into a leaf its processes
            // had already left. Without `exec` the shell STAYS, which is why
            // `firefox-evidence` and `firefox-input` — which run td-login in
            // loops and command substitutions — are not handoffs.
            let hands_off = handoff_leaders
                .iter()
                .any(|p| exec.starts_with(*p) || exec.contains(&format!("exec {p}")));
            if hands_off {
                session.push(name.clone());
                assert!(
                    declared,
                    "{name} hands off its processes, so it must declare cgroup=session; \
                     a limit would target a leaf it does not occupy"
                );
            } else {
                service.push(name.clone());
                assert!(
                    !declared,
                    "{name} declares cgroup=session but its leader does not hand off \
                     its processes, so it does own a leaf and can be bounded"
                );
            }
        }
        // Both sides are non-empty, so neither arm can be vacuous: a parse that
        // silently returned nothing would otherwise pass this test.
        assert!(!session.is_empty(), "no session units parsed");
        assert!(!service.is_empty(), "no service units parsed");
    }

    #[test]
    fn human_literal_commands_and_the_stock_console_resolve_the_primary_account() {
        let config = build_td_svc_conf(&SYSTEM);
        assert!(config.contains("exec=/bin/td-login exec-primary -- /bin/td-update init"));
        assert!(!config.contains(&format!("/bin/td-login exec-as {UI_USER} --")));
        assert!(!config.contains("/bin/su"));
        assert_eq!(
            build_autologin(&SYSTEM).as_deref(),
            Ok("#!/bin/sh\nexec /bin/td-login login-primary\n")
        );
        // The console's only login is the primary selector, which td-login
        // refuses while login keys are enrolled or unavailable
        // (td-login/THREAT-MODEL.md#authentication-policy). A forced `login -f NAME` would not
        // be refused, so a non-primary autologin account, root's included,
        // refuses the build rather than falling back to one.
        for name in SYSTEM
            .users
            .iter()
            .filter(|user| user.uid != UI_UID)
            .map(|user| user.name)
            .chain(["nobody-here"])
        {
            let tailored = SystemDef {
                autologin: name,
                ..SYSTEM
            };
            let why = build_autologin(&tailored).unwrap_err();
            assert!(why.contains("is not the primary account"), "{name}: {why}");
            assert_eq!(etc_files(&tailored).err(), Some(why.clone()), "{name}");
            assert_eq!(
                real_root_steps(&TEST_ALLOC, &tailored).err(),
                Some(why),
                "{name}"
            );
        }
        // No generated file logs anyone in by the forced front end.
        for (name, content, _) in etc_files(&SYSTEM).unwrap() {
            assert!(!content.contains("login -f"), "{name}");
        }
        let source = super::super::td_login::source("main").unwrap();
        assert!(source.contains("const EXEC_PRIMARY: &str = \"exec-primary\";"));
        assert!(source.contains("const LOGIN_PRIMARY: &str = \"login-primary\";"));
    }

    /// Parse the generated unit table into `(name, [(key, value)])`.
    ///
    /// The tests below assert on DECLARED EDGES, not on line positions. Under the
    /// inittab, order WAS position — `::sysinit:` lines ran top to bottom — so a test
    /// could only compare line numbers. Under td-svc the order is a graph, and a test
    /// still reading positions would pass for the wrong reason: it would keep passing
    /// after someone deleted an `after=` and left the stanzas in a lucky order.
    fn parse_td_svc_conf() -> Vec<(String, Vec<(String, String)>)> {
        parse_table(&build_td_svc_conf(&SYSTEM))
    }

    pub(super) fn parse_table(table: &str) -> Vec<(String, Vec<(String, String)>)> {
        let mut units: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for raw in table.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                units.push((name.to_string(), Vec::new()));
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .unwrap_or_else(|| unreachable!("table line {line:?} is not key=value"));
            match units.last_mut() {
                Some((_, keys)) => keys.push((key.to_string(), value.to_string())),
                None => unreachable!("table line {line:?} precedes any [unit]"),
            }
        }
        units
    }

    /// One unit's value for a key, or None.
    fn unit_key(name: &str, key: &str) -> Option<String> {
        parse_td_svc_conf()
            .into_iter()
            .find(|(unit, _)| unit == name)
            .and_then(|(_, keys)| {
                keys.into_iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, value)| value)
            })
    }

    /// The console transition restarts only the unit owning the serial line.
    #[test]
    fn the_revocation_hands_back_the_greeters_line_and_restarts_only_the_greeter() {
        const REVOCATION: &str = include_str!("../../../td-authd/src/revocation.rs");
        let tty = unit_key("greeter", "tty").expect("the greeter unit has a tty");
        assert_eq!(
            REVOCATION
                .matches(&format!("\nconst LINE: &str = \"/dev/{tty}\";\n"))
                .count(),
            1,
            "td-authd's revocation must hand back the greeter's line /dev/{tty}"
        );
        assert_eq!(
            REVOCATION
                .matches("\nconst UNITS: &[&str] = &[\"greeter\"];\n")
                .count(),
            1
        );
        // The guard lives in the login directory firstboot creates.
        assert!(
            REVOCATION.contains("\nconst GUARD: &str = \"/var/lib/td/login/cutover-reboot\";\n")
        );
    }

    /// td-authd starts an application's unit by name for the compositor
    /// (applications/updates.md#flathub-applications), and only the unit of a name its registry
    /// holds. No unit updates an application: the retired `0e`'s
    /// `firefox-update` is gone, and an application updates only through
    /// td-software's requests (td-software/DESIGN.md §7).
    #[test]
    fn the_supervised_requests_name_real_units() {
        const LAUNCH: &str = include_str!("../../../td-authd/src/launch.rs");
        // `0d NAME` starts the unit named after the application.
        assert!(LAUNCH.contains("let Self::Start(name) = self;\n        name"));
        assert!(!LAUNCH.contains("firefox-update"));
        assert!(unit_key("firefox-update", "exec").is_none());
        // Every shipped application, the names root's registry holds, has
        // a unit of its name that starts that application.
        for application in SYSTEM.applications {
            let name = application.name;
            assert!(
                unit_key(name, "exec").is_some_and(
                    |exec| exec.contains(&format!("application-start {UI_UID} {name} direct"))
                ),
                "{name}"
            );
        }
        // Root refuses both on a live boot by the path that gates the units.
        assert!(LAUNCH.contains(&format!("const LIVE_MEDIUM: &str = \"{LIVE_MEDIUM}\";")));
        // At boot it starts only where the oracles ask for it.
        assert_eq!(
            unit_key("firefox", "unless-exists").as_deref(),
            Some(APPLICATIONS_ON_DEMAND)
        );
        assert!(unit_key("firefox", "exec")
            .is_some_and(|exec| exec.contains("application-start 1000 firefox ")));
    }

    /// td-secret's login worker relies on td-svc to serialize it across
    /// td-authd processes (td-secret/DESIGN.md, "Login-key worker"): only
    /// one unit runs the serving authority, the pair-exec unit whose leaf
    /// td-svc kills and drains before the next generation.
    #[test]
    fn only_the_wayland_pair_runs_the_serving_authority() {
        let serving: Vec<(String, Vec<(String, String)>)> = parse_td_svc_conf()
            .into_iter()
            .filter(|(_, keys)| {
                keys.iter()
                    .any(|(_, value)| value.contains("terminal-serve"))
            })
            .collect();
        let [(name, keys)] = serving.as_slice() else {
            panic!("exactly one unit serves the authority: {serving:?}")
        };
        assert_eq!(name, "wayland");
        let values = |key: &str| -> Vec<&str> {
            keys.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, value)| value.as_str())
                .collect()
        };
        assert_eq!(values("type"), ["daemon"]);
        assert_eq!(values("cgroup"), ["service"]);
        let [exec] = values("exec")[..] else {
            panic!("one exec")
        };
        assert!(exec.starts_with("/bin/td-authd terminal-serve "));
        let [peer] = values("pair-exec")[..] else {
            panic!("one pair-exec")
        };
        assert!(!peer.contains("terminal-serve"));
        // Only the exec serves; no other key of the unit names it.
        let named = keys
            .iter()
            .filter(|(_, value)| value.contains("terminal-serve"))
            .count();
        assert_eq!(named, 1);
    }

    /// Everything a unit declares it starts after.
    fn unit_after(name: &str) -> Vec<String> {
        unit_key(name, "after")
            .map(|v| v.split(',').map(|d| d.trim().to_string()).collect())
            .unwrap_or_default()
    }

    /// Is `earlier` an ancestor of `later` through `after=` edges? The transitive
    /// question is the one that matters — `sshd after netup after rootcheck after
    /// td-firstboot` orders sshd behind the identity just as surely as naming it.
    fn ordered_before(earlier: &str, later: &str) -> bool {
        let mut frontier = unit_after(later);
        let mut seen: Vec<String> = Vec::new();
        while let Some(name) = frontier.pop() {
            if name == earlier {
                return true;
            }
            if seen.contains(&name) {
                continue;
            }
            frontier.extend(unit_after(&name));
            seen.push(name);
        }
        false
    }

    /// The passwd file this generates never trips td-login's alias refusal.
    ///
    /// `db::account_in` refuses to resolve a uid two names claim, because a
    /// class is a property of a name while the uid is what the kernel
    /// enforces. That refusal is fail-closed, so a duplicate in the generated
    /// file costs exactly the accounts that share the uid: both names stop
    /// resolving, while an account whose uid is unique still logs in. A
    /// collision on `tester` would take autologin down with it; one between
    /// two service identities would not, and would surface as a daemon that
    /// cannot start.
    ///
    /// Every collision reachable from today's inputs is already refused, and
    /// this does not pretend otherwise: `system_def_is_self_consistent` and
    /// `sshd_privilege_separation_identity_is_locked_and_prepared` both
    /// red for a declared duplicate and for a privsep collision, the latter
    /// reading `build_passwd`'s output as well. What they check is the set of
    /// DECLARED uids. This parses the generated string instead, so it also
    /// covers a line `build_passwd` appends OUTSIDE the `SYSTEM.users` loop —
    /// the `sshd` entry is one such line today, and a second would be caught
    /// here first. `SYSTEM` is the repository's only `SystemDef` and
    /// `build_passwd` its only caller; a second image definition would need
    /// this assertion too.
    #[test]
    fn the_generated_passwd_gives_each_uid_exactly_one_name() {
        let passwd = build_passwd(&SYSTEM);
        let mut seen: Vec<(u32, &str)> = Vec::new();
        for line in passwd.lines().filter(|l| !l.trim().is_empty()) {
            let mut fields = line.split(':');
            let name = fields
                .next()
                .unwrap_or_else(|| unreachable!("split yields one"));
            let uid = fields
                .nth(1)
                .unwrap_or_else(|| panic!("{line:?} has no uid field"))
                .parse::<u32>()
                .unwrap_or_else(|_| panic!("{line:?} has a non-numeric uid"));
            if let Some((_, other)) = seen.iter().find(|(u, _)| *u == uid) {
                panic!(
                    "uid {uid} is claimed by both {other:?} and {name:?}; \
                     td-login resolves neither name, so anything that must \
                     enter either account fails"
                );
            }
            seen.push((uid, name));
        }
        // Name the appended entry rather than counting past it: a length check
        // proves only that SOME extra line exists, so a build_passwd that
        // dropped the sshd entry and gained another would pass vacuously.
        assert!(
            seen.iter().any(|(_, name)| *name == SSHD_PRIVSEP_USER),
            "the appended sshd entry is missing, so this read the wrong roster"
        );
    }

    /// Root's field is the ordinary lock, which td-login refuses on every path, forced ones
    /// included, and which sshd refuses before any key; only the primary keeps an empty field.
    #[test]
    fn root_is_locked_and_only_the_primary_is_passwordless() {
        let passwd = build_passwd(&SYSTEM);
        let root: Vec<&str> = passwd
            .lines()
            .filter(|line| line.starts_with("root:"))
            .collect();
        assert_eq!(root, [ROOT_PASSWD_LINE]);
        let empty: Vec<&str> = passwd
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(_, rest)| rest.starts_with(':'))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(empty, [SYSTEM.autologin]);
    }

    #[test]
    fn sshd_privilege_separation_identity_is_locked_and_prepared() {
        // The account td-sshd's jail compiles in is the one the image declares.
        let jail = include_str!("../../../td-ssh/src/server/jail.rs");
        assert!(jail.contains(&format!(
            "pub const PRIVSEP_PATH: &str = \"{SSHD_PRIVSEP_PATH}\";"
        )));
        assert!(jail.contains(&format!("pub const PRIVSEP_UID: u32 = {SSHD_PRIVSEP_UID};")));
        assert!(jail.contains(&format!("pub const PRIVSEP_GID: u32 = {SSHD_PRIVSEP_GID};")));
        assert!(
            SYSTEM.users.iter().all(|user| {
                user.name != SSHD_PRIVSEP_USER
                    && user.uid != SSHD_PRIVSEP_UID
                    && user.gid != SSHD_PRIVSEP_GID
            }),
            "the fixed td-sshd account name, uid, and gid must not collide with an \
             interactive SystemDef user"
        );
        assert!(build_passwd(&SYSTEM).contains(&format!(
            "{SSHD_PRIVSEP_USER}:!:{SSHD_PRIVSEP_UID}:{SSHD_PRIVSEP_GID}:td-sshd privilege separation:{SSHD_PRIVSEP_PATH}:/bin/false\n"
        )));
        assert!(
            build_group(&SYSTEM).contains(&format!("{SSHD_PRIVSEP_USER}:x:{SSHD_PRIVSEP_GID}:\n"))
        );

        let rootcheck = build_rootcheck(&SYSTEM);
        for required in [
            format!("/bin/rm -rf {SSHD_PRIVSEP_PATH}"),
            format!("/bin/mkdir {SSHD_PRIVSEP_PATH} || ok=0"),
            format!("/bin/chown 0:0 {SSHD_PRIVSEP_PATH} || ok=0"),
            format!("/bin/chmod 0755 {SSHD_PRIVSEP_PATH} || ok=0"),
        ] {
            assert!(
                rootcheck.lines().any(|line| line == required),
                "rootcheck does not prepare td-sshd's privsep chroot with {required:?}"
            );
        }
        assert!(
            ordered_before("rootcheck", "sshd"),
            "td-sshd may not start before its empty root-owned privsep chroot exists"
        );
        assert!(
            ordered_before("sshd", "bootsuccess"),
            "deployment health must wait for the running td-sshd listener"
        );
    }

    #[test]
    fn audio_identity_is_locked_and_seat_prepares_its_runtime() {
        let account = SYSTEM
            .users
            .iter()
            .find(|user| user.name == AUDIO_USER)
            .unwrap_or_else(|| unreachable!("no audio account"));
        assert_eq!(
            (
                account.uid,
                account.gid,
                account.passwordless,
                account.service_only,
            ),
            (AUDIO_UID, AUDIO_GID, false, true)
        );
        assert!(build_passwd(&SYSTEM).contains(&format!(
            "{AUDIO_USER}:!td-service:{AUDIO_UID}:{AUDIO_GID}:System Audio:{AUDIO_RUNTIME}:/bin/false\n"
        )));
        assert!(build_group(&SYSTEM).contains(&format!("{AUDIO_USER}:x:{AUDIO_GID}:\n")));
        let init = build_deployment_init(&SYSTEM);
        let rootcheck = build_rootcheck(&SYSTEM);
        assert!(!init.contains("/sysroot/var/run/td-audio"));
        assert!(!rootcheck.contains(AUDIO_RUNTIME));
    }

    #[test]
    fn audio_daemon_is_packed_supervised_and_ready_before_firefox() {
        let steps = recipe().steps.unwrap_or_default();
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyTree { from, dest }
                if from == "{in:td-audio}" && dest == "{root}/real-root{in:td-audio}"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Symlink { target, link }
                if target == "{in:td-audio}/bin/td-audio"
                    && link == "{root}/real-root/bin/td-audio"
        )));
        let native_inputs = recipe().native_inputs.unwrap_or_default();
        assert!(native_inputs.iter().any(|input| input == "td-audio"));
        assert_eq!(
            unit_key("audio", "exec"),
            Some(format!(
                "/bin/td-seatd exec-audio --uid {UI_UID} --gid {UI_GID} \
                 --compositor-uid {COMPOSITOR_RESERVED_UID} --audio-uid {AUDIO_UID} --audio-gid {AUDIO_GID} -- \
                 /bin/td-login exec-service-as {AUDIO_USER} -- /bin/td-audio \
                 serve --socket {} --output-uid {COMPOSITOR_RESERVED_UID}",
                td_engine::permissions::TD_AUDIO_SOCKET_PATH
            ))
        );
        assert_eq!(
            unit_key("audio", "ready"),
            Some(format!(
                "/bin/td-login exec-service-as {AUDIO_USER} -- /bin/td-audio \
                 probe --socket {}",
                td_engine::permissions::TD_AUDIO_SOCKET_PATH
            ))
        );
        assert_eq!(unit_key("audio", "requires").as_deref(), Some("seat"));
        assert_eq!(unit_key("audio", "restart").as_deref(), Some("always"));
        assert!(ordered_before("audio", "firefox"));
    }

    #[test]
    fn profiler_is_static_indexed_persistent_and_privilege_separated() {
        let account = SYSTEM
            .users
            .iter()
            .find(|user| user.name == PROFILER_USER)
            .unwrap_or_else(|| unreachable!("no profiler account"));
        assert_eq!(
            (account.uid, account.gid, account.passwordless),
            (PROFILER_UID, PROFILER_GID, false)
        );
        assert!(
            build_group(&SYSTEM).contains(&format!("profiler-read:x:{PROFILER_READ_GID}:\n")),
            "the reader group must exist without enrolling an interactive account"
        );
        assert!(build_passwd(&SYSTEM).contains("profiler:!:"));

        let init = build_deployment_init(&SYSTEM);
        for required in [
            "/sysroot/var/lib/td-profiler/captures",
            "chown 997:996 /sysroot/var/lib/td-profiler/captures",
            "chmod 2750 /sysroot/var/lib/td-profiler/captures",
            "printf '%s\\n' 2 > /proc/sys/kernel/perf_event_paranoid",
            "cat /proc/sys/kernel/perf_event_paranoid)\" = 2",
        ] {
            assert!(
                init.contains(required),
                "missing persistent profiler setup: {required}"
            );
        }

        assert_eq!(unit_key("profiler", "after").as_deref(), Some("rootcheck"));
        assert_eq!(
            unit_key("profiler", "requires").as_deref(),
            Some("rootcheck")
        );
        let collector = unit_key("profiler", "exec").unwrap_or_default();
        for required in [
            "/bin/td-profiler collect",
            "--uid 997",
            "--gid 996",
            "--duration-secs 60",
            "--deployment {out}",
            "--profiler-build {in:td-profiler}",
        ] {
            assert!(
                collector.contains(required),
                "collector unit omitted {required}"
            );
        }
        assert_eq!(
            unit_key("profiler", "restart").as_deref(),
            Some("on-failure")
        );
        assert_eq!(
            unit_key("profiler-evidence", "after").as_deref(),
            Some("profiler")
        );
        assert!(unit_key("profiler-evidence", "exec")
            .unwrap_or_default()
            .contains(PROFILER_CAPTURE_ROOT));
        let evidence = unit_key("profiler-evidence", "exec").unwrap_or_default();
        for required in [
            "--timeout-secs 300",
            "--attribution-timeout-secs 900",
            "--uid 997",
            "--gid 996",
            "--attribution-cmdline-token td.autotest=1",
        ] {
            assert!(
                evidence.contains(required),
                "evidence unit omitted {required}"
            );
        }
        assert_eq!(
            unit_key("profiler-evidence", "log").as_deref(),
            Some("/var/log/svc/td-profiler-evidence.log")
        );
        assert_eq!(
            PROFILER_EVIDENCE_SERVICE_TIMEOUT_SECS,
            PROFILER_ATTRIBUTION_EVIDENCE_TIMEOUT_SECS + 15,
            "td-svc must not terminate the evidence process before its bounded wait ends"
        );
        assert_eq!(
            PROFILER_ATTRIBUTION_EVIDENCE_TIMEOUT_SECS,
            crate::td_profiler_contract::MAX_EVIDENCE_WAIT_SECS,
            "the generated wait must use td-profiler's accepted compiled ceiling"
        );
        assert!(
            u64::from(PROFILER_EVIDENCE_SERVICE_TIMEOUT_SECS) <= 3600,
            "the evidence backstop must remain within td-svc's duration ceiling"
        );
        assert!(
            unit_after("bootsuccess").contains(&"profiler-evidence".to_string()),
            "the process-heavy health probes must wait for the initial profiler capture"
        );
        assert_eq!(
            unit_key("bootsuccess", "requires").as_deref(),
            Some("terminal,seat-access-evidence,hostname,zram"),
            "profiler evidence is an ordering boundary, not deployment health"
        );

        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::WriteFile { path, content, exec: false }
                if path == "{root}/real-root/etc/td-profiler-application-roots.tsv"
                    && content == "td-profiler-application-roots-v1\n\
        firefox\tfirefox-stable\tforeign\truntime/org.freedesktop.Platform/x86_64/25.08\tforeign\n\
        mail\tmail-0.1\tsource\tstatic-runtime-1\tsource\n\
        news\tnews-0.1\tsource\tstatic-runtime-1\tsource\n\
        pdf\tpdf-0.1\tsource\tstatic-runtime-1\tsource\n\
        web\tweb-0.1\tsource\tstatic-runtime-1\tsource\n"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyTree { from, dest }
                if from == "{in:td-profiler}"
                    && dest == "{root}/real-root{in:td-profiler}"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Run { argv, .. }
                if argv == &[
                    "{in:td-profiler}/bin/td-profiler",
                    "index",
                    "{root}/real-root",
                    "{root}/real-root/etc/td-profiler-objects.tsv",
                    "--exclude-store-item",
                    "{in:glibc-x86-64}",
                    "--exclude-store-item",
                    "{in:gcc-runtime}",
                    "--exclude-store-item",
                    "{in:device-firmware}",
                    "--exclude-registry",
                    "{root}/real-root/etc/td-applications.tsv",
                    "{root}/real-root/etc/td-profiler-application-roots.tsv",
                ]
        )));
        assert!(recipe()
            .native_inputs
            .as_deref()
            .unwrap_or_default()
            .contains(&"td-profiler".to_string()));
    }

    /// PID 1 handles mounts and the desktop's early KVM setup.
    ///
    /// The mounts stay because td-svc reads /proc — its own group and session, every
    /// containment query, every liveness check. A td-svc started before /proc exists
    /// comes up unable to signal a process group at all. sysinit runs to completion
    /// before any respawn line. KVM is assigned after devtmpfs is mounted and
    /// before td-svc can start any login.
    #[test]
    fn the_inittab_keeps_only_what_pid_one_must_own() {
        let inittab = build_inittab(&SYSTEM);
        let lines: Vec<&str> = inittab
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .collect();
        assert_eq!(
            lines,
            vec![
                "::sysinit:/bin/mount -t devtmpfs devtmpfs /dev",
                "::sysinit:/bin/mount -t sysfs sysfs /sys",
                "::sysinit:/bin/mount -t cgroup2 -o nosuid,nodev,noexec cgroup2 /sys/fs/cgroup",
                "::sysinit:/bin/devpts",
                "::sysinit:/bin/td-seatd assign-kvm 1000",
                &format!(
                    "::respawn:/bin/td-svc run -f {TD_SVC_CONF} --ctrl-alt-del attention=wayland"
                ),
            ],
            "PID 1 sets up the pseudo-filesystems and desktop KVM access before td-svc"
        );
        // The desktop's paired compositor owns the chord (secure attention) while its
        // unit runs; the headless server keeps td-svc's ordered reboot (td-svc/DESIGN.md
        // §9). The named unit is the one that runs the compositor.
        const COMPOSITOR_UNIT: &str = "wayland";
        assert!(ctrl_alt_del_option(&SYSTEM).ends_with(&format!(" attention={COMPOSITOR_UNIT}")));
        assert!(
            unit_key(COMPOSITOR_UNIT, "pair-exec")
                .unwrap_or_default()
                .contains("/bin/td-compositor run "),
            "attention={COMPOSITOR_UNIT} must name the unit that runs the paired compositor"
        );
        assert!(
            build_inittab(&SERVER)
                .lines()
                .any(|l| l == format!("::respawn:/bin/td-svc run -f {TD_SVC_CONF}")),
            "the server's td-svc must keep the default Ctrl-Alt-Del reboot"
        );
        assert!(!build_inittab(&SERVER).contains("assign-kvm"));

        assert!(
            !lines.iter().any(|l| l.contains("proc /proc")),
            "switch_root carries /proc across, and a second mount would stack on it"
        );
        assert!(
            !build_deployment_init(&SYSTEM).contains("/bin/umount /proc"),
            "td-svc reads /proc/self/stat and fails closed without it, and switch_root \
             needs it to free the initramfs"
        );
    }

    /// Nothing may be lost in the cutover. Every command the inittab used to run is
    /// either still PID 1's or is now a unit — a job that quietly vanished is a boot
    /// that comes up missing a service with no diagnostic anywhere.
    #[test]
    fn every_job_the_inittab_used_to_run_still_runs() {
        let table = build_td_svc_conf(&SYSTEM);
        let inittab = build_inittab(&SYSTEM);
        for command in [
            "/bin/td-firstboot hostname",
            "/bin/td-firstboot provision",
            "/etc/rootcheck",
            "/bin/td-seatd assign",
            "/etc/netup",
            "/bin/td-compositor run",
            "/bin/td-term run",
            "/etc/bootsuccess",
            "/etc/bootfail",
            "/bin/td-sshd -f /run/td-sshd.conf",
            "/etc/tty-session",
        ] {
            assert!(
                table.contains(command) || inittab.contains(command),
                "{command} ran under the old inittab and is now in neither PID 1's table \
                 nor td-svc's"
            );
        }
        // ...and the roster the shape check greps for must match the table itself, or
        // the build-time check silently stops covering a unit.
        let declared: Vec<String> = parse_td_svc_conf().into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            declared,
            TD_SVC_UNITS
                .iter()
                .map(|u| u.to_string())
                .collect::<Vec<_>>(),
            "TD_SVC_UNITS is what shape_check greps `td-svc check`'s plan for; a unit \
             missing from it is a unit whose absence from the plan nothing would catch"
        );
    }

    #[test]
    fn generated_service_comments_begin_at_column_zero() {
        let services = build_td_svc_conf(&SYSTEM);
        for line in services
            .lines()
            .filter(|line| line.trim_start().starts_with('#'))
        {
            assert!(
                line.starts_with('#'),
                "generated service comment carries indentation: {line:?}"
            );
        }
    }

    /// Automated boots require terminal readiness; ordinary boots skip its unit.
    ///
    /// The two live in different files — the unit table here, the oracle in
    /// `td-recipe-eval` — and nothing but this ties them. Point the unit back
    /// at the demo and the oracle waits for a line nothing prints: a boot that
    /// runs to its timeout with no cause on the console.
    #[test]
    fn the_automated_boot_starts_the_terminal_and_waits_for_its_marker() {
        let exec = unit_key("terminal", "exec").unwrap_or_default();
        assert!(exec.contains("/bin/td-term run "), "{exec}");
        let ready = unit_key("terminal", "ready").unwrap_or_default();
        assert!(ready.contains("/bin/td-term probe "), "{ready}");
        // The SAME socket in both, which containing the right program does not
        // give: a probe dialling a path the client never publishes burns the
        // 30s ready-timeout and then settles as FAILED with td-term still
        // running — `restart=` is evaluated on EXIT, so `restart=always` does
        // not retry a unit that failed its probe — and `bootsuccess` requires
        // this unit, so the boot never reaches its success gate. An earlier
        // version of this comment said "restarts forever", which is what a
        // daemon that DIES does.
        let published = exec.split("--ready-socket ").nth(1).unwrap_or_default();
        let published = published.split(['\'', ' ']).next().unwrap_or_default();
        let dialled = ready.split("probe ").nth(1).unwrap_or_default();
        let dialled = dialled.split(['\'', ' ']).next().unwrap_or_default();
        assert!(!published.is_empty(), "the unit publishes no ready socket");
        assert_eq!(
            published, dialled,
            "the terminal publishes {published} but its probe dials {dialled}"
        );
        assert_eq!(unit_key("terminal", "requires").as_deref(), Some("wayland"));
        // The terminal is a SIBLING of the compositor, not a child of it, so
        // it inherits nothing from the compositor's exec line — and the shell
        // it starts is where a person actually types `td-ctl`. Its own unit
        // has to carry the socket, from the same constant the compositor
        // binds, or the documented no-flag invocation is documentation only.
        assert!(
            exec.starts_with(&format!(
                "/bin/td-login exec-primary -- /bin/env TD_CONTROL_SOCKET={CONTROL_SOCKET} "
            )),
            "the terminal's shell is not told where the control socket is: {exec}"
        );
        // Only automated boots start this unit. The skip satisfies boot health
        // on ordinary and live boots; a failed compositor still fails the
        // terminal's strict dependency before the skip can be considered.
        assert_eq!(
            unit_key("terminal", "unless-exists").as_deref(),
            Some(APPLICATIONS_ON_DEMAND)
        );
        assert_eq!(
            unit_key("seat-access-evidence", "requires").as_deref(),
            Some("wayland")
        );
        assert_eq!(
            unit_key("bootsuccess", "requires").as_deref(),
            Some("terminal,seat-access-evidence,hostname,zram")
        );
        assert!(unit_after("bootsuccess").contains(&"terminal".to_string()));
        assert!(!unit_after("bootsuccess").contains(&"firefox".to_string()));
        // Which marker the ORACLE selects cannot be seen from this crate's
        // lib — it is a `const` in the `td-recipe-eval` bin — so the pin for
        // that lives beside it, in `qemu_boot.rs`'s own tests.
        assert_eq!(
            unit_key("firefox-tls-setup", "exec").as_deref(),
            Some("/etc/firefox-tls-setup")
        );
        assert_eq!(
            unit_key("firefox-tls-setup", "requires").as_deref(),
            Some("seat")
        );
        assert_eq!(
            unit_key("firefox-tls-setup", "timeout").as_deref(),
            Some("120")
        );
        assert_eq!(
            unit_key("firefox-tls-origin", "exec").as_deref(),
            Some("/bin/td-login exec-primary -- /etc/firefox-tls-origin")
        );
        assert_eq!(
            unit_key("firefox-tls-origin", "requires").as_deref(),
            Some("firefox-tls-setup")
        );
        assert_eq!(
            unit_key("firefox-tls-origin", "ready").as_deref(),
            Some("/etc/firefox-tls-ready")
        );
        let tls_setup = build_firefox_tls_setup();
        let audit_branch = format!(
            "*\" {FIREFOX_AUDIT_CMDLINE_TOKEN} \"*)\n\
             case \" $(/bin/cat /proc/cmdline) \" in\n\
             *\" {FIREFOX_INPUT_CMDLINE_TOKEN} \"*) :;;\n\
             *) exit 1;;\n\
             esac\n\
             case \" $(/bin/cat /proc/cmdline) \" in\n\
             *\" {KERNEL_AUDIT_CMDLINE_TOKEN} \"*) :;;"
        );
        for required in [
            "/bin/td-netd loopback",
            "/bin/td-test-https mint \"$root\"",
            FIREFOX_TLS_POLICY.trim_end(),
            FIREFOX_HTTPS_DOCUMENT,
            FIREFOX_HTTPS_SOAK_DOCUMENT,
            FIREFOX_DOWNLOAD_FIXTURE,
            "\"$origin/content-alt.html\"",
            "\"$origin/download.txt\"",
            "/bin/td-util chmod 0444 \"$root/ca.pem\" \"$root/policies.json\"",
            "/bin/chown 1000:1000 \"$root/server.key\"",
            "/bin/td-util chmod 0555 \"$origin\"",
            FIREFOX_INPUT_CMDLINE_TOKEN,
            FIREFOX_AUDIT_CMDLINE_TOKEN,
            KERNEL_AUDIT_CMDLINE_TOKEN,
            FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN,
            FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN,
            "/proc/sys/kernel/printk_ratelimit",
            "[ \"$(/bin/cat /proc/sys/kernel/printk_ratelimit)\" = 0 ] || exit 1",
            "printf '%s\\n' 5 > /proc/sys/kernel/printk",
            "set -- $(/bin/cat /proc/sys/kernel/printk)",
            "[ \"$1\" = 5 ] || exit 1",
            "/var/lib/td-test/td-jail-seccomp-probe --audit-marker begin",
            &audit_branch,
        ] {
            assert!(
                tls_setup.contains(required),
                "TLS setup omitted {required:?}"
            );
        }
        let ratelimit_write = tls_setup
            .find("printf '%s\\n' 0 > /proc/sys/kernel/printk_ratelimit")
            .expect("audit setup omitted the printk rate-limit write");
        let ratelimit_readback = tls_setup
            .find("[ \"$(/bin/cat /proc/sys/kernel/printk_ratelimit)\" = 0 ] || exit 1")
            .expect("audit setup omitted the printk rate-limit readback");
        let console_write = tls_setup
            .find("printf '%s\\n' 5 > /proc/sys/kernel/printk")
            .expect("audit setup omitted the console-threshold write");
        let console_read = tls_setup
            .find("set -- $(/bin/cat /proc/sys/kernel/printk)")
            .expect("audit setup omitted the console-threshold read");
        let console_readback = tls_setup
            .find("[ \"$1\" = 5 ] || exit 1")
            .expect("audit setup omitted the console-threshold readback");
        let audit_begin = tls_setup
            .find("/var/lib/td-test/td-jail-seccomp-probe --audit-marker begin")
            .expect("audit setup omitted the begin barrier");
        assert_eq!(FIREFOX_AUDIT_CONSOLE_LOGLEVEL, 5);
        assert!(ratelimit_write < ratelimit_readback);
        assert!(ratelimit_readback < console_write);
        assert!(console_write < console_read);
        assert!(console_read < console_readback);
        assert!(console_readback < audit_begin);
        // The authority's key never reaches a file: the mint signs the
        // localhost identity in memory and writes three files only.
        assert_eq!(tls_setup.matches("td-test-https").count(), 1);
        assert!(!tls_setup.contains("ca.key"));
        assert!(!tls_setup.contains(".csr"));
        let tls_origin = build_firefox_tls_origin();
        // The origin listens on loopback only, which Firefox reaches by
        // `localhost` and the ready probe by address.
        assert!(tls_origin.ends_with(
            "exec /bin/td-test-https serve --listen 127.0.0.1:8443 \
             --cert /run/td-firefox-autotest/server.pem \
             --key /run/td-firefox-autotest/server.key \
             --root /run/td-firefox-autotest/origin\n"
        ));
        let tls_ready = build_firefox_tls_ready();
        assert!(tls_ready.ends_with(
            "exec /bin/td-test-https probe --connect 127.0.0.1:8443 \
             --server-name localhost --ca /run/td-firefox-autotest/ca.pem \
             --path /content.html --expect TD-FIREFOX-HTTPS-CONTENT-V1\n"
        ));
        assert!(FIREFOX_TLS_URL.starts_with("https://localhost:8443/"));
        for script in [&tls_setup, &tls_origin, &tls_ready] {
            assert!(!script.contains("openssl"), "{script}");
            assert!(!script.contains("OPENSSL"), "{script}");
        }
        for forbidden in [
            "acceptInsecureCerts",
            "security.tls.insecure_fallback_hosts",
            "--ignore-certificate-errors",
        ] {
            assert!(!tls_setup.contains(forbidden));
            assert!(!tls_origin.contains(forbidden));
            assert!(!tls_ready.contains(forbidden));
        }
        let jail_authority = include_str!("../../../td-jail/src/authority.rs");
        assert!(jail_authority.contains("FIREFOX_AUTOTEST_POLICY"));
        assert!(jail_authority.contains(r#""{\"policies\":{\"Certificates\":{\"Install\":["#));
        assert!(jail_authority.contains("\\\"/etc/firefox/policies/td-firefox-autotest-ca.pem\\\""));
        assert!(jail_authority.contains(r#""]}}}\n","#));
        let firefox_probe = include_str!("../../../td-jail/src/firefox.rs");
        assert!(firefox_probe.contains(&format!(
            "const DOWNLOAD_NAME: &str = \"{FIREFOX_DOWNLOAD_NAME}\";"
        )));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains(&format!("download={FIREFOX_DOWNLOAD_NAME}>")));
        let deadline = format!(
            "const PROBE_DEADLINE: Duration = Duration::from_secs({});",
            FIREFOX_SUPPORT_TIMEOUT_SECS
        );
        assert_eq!(firefox_probe.matches(&deadline).count(), 1);
        assert!(firefox_probe.contains(&format!(
            "const DOWNLOAD_PROBE_DEADLINE: Duration = Duration::from_secs({});",
            FIREFOX_DOWNLOAD_TIMEOUT_SECS
        )));
        assert!(firefox_probe.contains(&format!(
            "const FOCUS_PROBE_DEADLINE: Duration = Duration::from_secs({});",
            FIREFOX_FOCUS_TIMEOUT_SECS
        )));
        // The clipboard probe retries its focus inside one session; that
        // session must end within the allowance the unit gives the stage.
        let clipboard_deadline = 120;
        assert!(firefox_probe.contains(&format!(
            "const CLIPBOARD_PROBE_DEADLINE: Duration = Duration::from_secs({clipboard_deadline});"
        )));
        assert!(clipboard_deadline <= FIREFOX_INPUT_TIMEOUT_SECS * FIREFOX_INPUT_ATTEMPTS);
        assert!(firefox_probe.contains("event.isTrusted && event.target === input &&"));
        assert!(firefox_probe.contains("event.clientX >= 360 && event.clientX <= 380)"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("left:58%;top:0;width:28%;height:100vh;"));
        assert!(FIREFOX_HTTPS_DOCUMENT
            .contains("box-sizing:border-box;border:0;outline:0;opacity:0;z-index:1"));
        assert_eq!(
            firefox_probe
                .matches(&format!(
                    "const SOAK_PROBE_DEADLINE: Duration = Duration::from_secs({});",
                    FIREFOX_SOAK_TIMEOUT_SECS
                ))
                .count(),
            1
        );
        let firefox_autotest = unit_key("firefox-autotest", "exec").unwrap_or_default();
        assert!(firefox_autotest.starts_with(&format!(
            "/bin/td-login exec-service-as tda65536 -- /bin/sh -c 'case \" $(/bin/cat \
             /proc/cmdline) \" in *\" {AUTOTEST_CMDLINE_TOKEN} \"*) \
             root={FIREFOX_AUTOTEST_HOST_ROOT}; "
        )));
        for required in [
            "/bin/mkdir -p \"$root/profile\"",
            "/bin/td-util chmod 0700 \"$root\" \"$root/profile\"",
            "user_pref(\\\"browser.preonboarding.enabled\\\", false);",
            "user_pref(\\\"termsofuse.bypassNotification\\\", true);",
            "user_pref(\\\"browser.download.useDownloadDir\\\", true);",
            "user_pref(\\\"browser.download.folderList\\\", 2);",
            "user_pref(\\\"browser.download.dir\\\", \\\"/home/td/Downloads\\\");",
            "/bin/td-util chmod 0600 \"$root/.user.js.tmp\"",
            "/bin/mv \"$root/.user.js.tmp\" \"$root/profile/user.js\"",
        ] {
            assert!(
                firefox_autotest.contains(required),
                "autotest preparation omitted {required:?}"
            );
        }
        assert!(firefox_autotest.ends_with(";; *) :;; esac'"));
        assert_eq!(
            unit_key("firefox-autotest", "type").as_deref(),
            Some("oneshot")
        );
        assert_eq!(
            unit_key("firefox-autotest", "requires").as_deref(),
            Some("seat,td-firstboot")
        );
        assert_eq!(
            unit_key("firefox-autotest", "timeout").as_deref(),
            Some("30")
        );
        let firefox = unit_key("firefox", "exec").unwrap_or_default();
        assert_eq!(
            firefox,
            format!(
                "/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in \
                 *\" {AUTOTEST_CMDLINE_TOKEN} \"*) exec /bin/td-authd application-start {UI_UID} {FIREFOX_NAME} direct -- --marionette \
                 --profile {FIREFOX_AUTOTEST_PROFILE} \
                 {FIREFOX_TLS_URL};; *) exec \
                 /bin/td-authd application-start {UI_UID} {FIREFOX_NAME} direct --;; esac'")
        );
        assert!(FIREFOX_HTTPS_DOCUMENT.starts_with("<!doctype html>"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("body{display:grid"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("min-height:300vh"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("cursor:crosshair"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains(".a{background:#ff00ff}"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains(".b{background:#00ff00}"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("<div class=a></div>"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("width:100%;min-height:300vh"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("<input id=td-input"));
        assert!(FIREFOX_HTTPS_DOCUMENT.contains("<input id=td-upload type=file"));
        assert!(FIREFOX_HTTPS_DOCUMENT
            .contains("#td-upload{position:fixed;left:58%;top:104px;z-index:1}"));
        assert!(FIREFOX_HTTPS_DOCUMENT
            .contains("#td-upload::file-selector-button{width:100%;height:100%}"));
        assert!(FIREFOX_HTTPS_DOCUMENT
            .contains("<a id=td-download href=download.txt download=td-firefox-download.txt>"));
        assert!(!FIREFOX_HTTPS_DOCUMENT
            .bytes()
            .any(|byte| { matches!(byte, b'\'' | b'"' | b'$' | b'\\' | b'\n') || byte == 0x60 }));
        assert_eq!(
            FIREFOX_HTTPS_DOCUMENT
                .matches("TD-FIREFOX-HTTPS-CONTENT-V1")
                .count(),
            1
        );
        assert!(FIREFOX_HTTPS_DOCUMENT
            .contains("<span id=td-soak hidden>TD-FIREFOX-SOAK-CONTENT-A-V1</span>"));
        assert!(FIREFOX_HTTPS_SOAK_DOCUMENT.contains("<title>TD-FIREFOX-HTTPS-SOAK-ALT-V1</title>"));
        assert!(FIREFOX_HTTPS_SOAK_DOCUMENT
            .contains("<span id=td-soak hidden>TD-FIREFOX-SOAK-CONTENT-B-V1</span>"));
        assert!(!FIREFOX_HTTPS_SOAK_DOCUMENT
            .bytes()
            .any(|byte| { matches!(byte, b'\'' | b'"' | b'$' | b'\\' | b'\n') || byte == 0x60 }));
        assert_eq!(
            unit_key("firefox", "requires").as_deref(),
            Some("wayland,firefox-autotest,firefox-tls-origin,td-firstboot")
        );
        let firefox_ready = unit_key("firefox", "ready").unwrap_or_default();
        assert_eq!(
            firefox_ready,
            format!(
                "/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in \
                 *\" {AUTOTEST_CMDLINE_TOKEN} \"*) exec /bin/td-login exec-primary -- \
                 /bin/td-compositor probe-application \
                 {FIREFOX_WINDOW_READY_SOCKET} {FIREFOX_APP_ID} \
                 {FIREFOX_CONTENT_RGB_A} {FIREFOX_CONTENT_RGB_B} --quiet;; \
                 *) exit 0;; esac'"
            )
        );
        let wayland = unit_key("wayland", "pair-exec").unwrap_or_default();
        assert!(wayland.contains(&format!(
            "--application-ready-socket {FIREFOX_WINDOW_READY_SOCKET} \
             --application-app-id {FIREFOX_APP_ID} \
             --application-content-rgb-a {FIREFOX_CONTENT_RGB_A} \
             --application-content-rgb-b {FIREFOX_CONTENT_RGB_B}"
        )));
        assert_eq!(
            unit_key("firefox", "ready-timeout"),
            Some(FIREFOX_READY_TIMEOUT_SECS.to_string())
        );
        assert_eq!(
            FIREFOX_EVIDENCE_WAIT_ITERATIONS,
            FIREFOX_READY_TIMEOUT_SECS * FIREFOX_READY_ATTEMPTS + FIREFOX_RETRY_MARGIN_SECS
        );
        assert_eq!(
            u32::from(FIREFOX_FETCH_WAIT_SECS),
            svc_timeouts::APPLICATION_FETCH
                + svc_timeouts::SOFTWARE_EVIDENCE
                + svc_timeouts::GRANT_REQUEST
        );
        assert_eq!(
            FIREFOX_INPUT_PRE_SOAK_WAIT_ITERATIONS,
            FIREFOX_FETCH_WAIT_SECS
                + FIREFOX_READY_TIMEOUT_SECS
                + FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS
                + FIREFOX_INPUT_TIMEOUT_SECS
                    * FIREFOX_INPUT_ATTEMPTS
                    * FIREFOX_RETRIED_INPUT_STAGES
                + FIREFOX_FOCUS_TIMEOUT_SECS
                + FIREFOX_DOWNLOAD_TIMEOUT_SECS
                + FIREFOX_FILE_CHOOSER_TIMEOUT_SECS * FIREFOX_FILE_CHOOSER_STAGES
                + FIREFOX_INPUT_POLL_SLEEP_SECS
        );
        assert_eq!(
            FIREFOX_ORACLES_WAIT_ITERATIONS,
            FIREFOX_INPUT_PRE_SOAK_WAIT_ITERATIONS
                + FIREFOX_SOAK_TIMEOUT_SECS
                + FIREFOX_SOAK_BRACKET_MARGIN_SECS
                + FIREFOX_SECCOMP_AUDIT_WAIT_ITERATIONS
        );
        assert_eq!(
            APPLICATION_GREETER_WAIT_ITERATIONS,
            FIREFOX_ORACLES_WAIT_ITERATIONS
        );
        assert_eq!(
            FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS,
            FIREFOX_EVIDENCE_WAIT_ITERATIONS
                + FIREFOX_SUPPORT_TIMEOUT_SECS * FIREFOX_SUPPORT_ATTEMPTS
                + FIREFOX_NETWORK_TIMEOUT_SECS
        );
        assert!(
            u64::from(APPLICATION_GREETER_WAIT_ITERATIONS)
                <= crate::shared::DEFAULT_BOOT_TIMEOUT_SECS
                    .saturating_sub(crate::shared::QEMU_GUEST_WAIT_MARGIN_SECS)
                    .saturating_sub(u64::from(BOOT_SUCCESS_ITERATION_BUDGET_SECS)),
            "the default guest wait must preserve the complete Firefox evidence window"
        );
        let evidence = unit_key("firefox-evidence", "exec").unwrap_or_default();
        assert!(evidence.starts_with(&format!(
            "/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac; n=0; s=0; while [ \"$n\" -lt {FIREFOX_EVIDENCE_WAIT_ITERATIONS} ]; do if application=$(/bin/td-login exec-primary -- /bin/td-compositor probe-application {FIREFOX_WINDOW_READY_SOCKET} {FIREFOX_APP_ID} {FIREFOX_CONTENT_RGB_A} {FIREFOX_CONTENT_RGB_B} 2>/dev/null) && content=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-process-token {FIREFOX_NAME} -contentproc 2>/dev/null) && /bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-resource-caps {FIREFOX_NAME}; then if support=$(/bin/td-login exec-service-as tda65536 -- /bin/td-jail --probe-firefox-support); then "
        )));
        assert!(evidence.contains(&format!(
            "s=$((s+1)); [ \"$s\" -lt {FIREFOX_SUPPORT_ATTEMPTS} ] || exit 1"
        )));
        let network_probe = evidence
            .find(&format!(
                "*\" {NETTEST_CMDLINE_TOKEN} \"*) network=$(/bin/td-login exec-service-as \
                 tda65536 -- /bin/td-jail --probe-firefox-network) || exit 1; \
                 [ \"$network\" = {FIREFOX_NETWORK_RUNTIME_MARKER} ] || exit 1"
            ))
            .expect("Firefox public-network probe gate missing");
        assert_eq!(
            evidence.matches("--probe-firefox-network").count(),
            1,
            "the evidence program must contain one public-navigation command"
        );
        assert!(evidence.contains(&format!(
            "/bin/mv {FIREFOX_COMPLETION_TMP_PATH} {FIREFOX_COMPLETION_PATH} \
             && exit 0; exit 1; fi; s=$((s+1))"
        )));
        let firefox_probe = include_str!("../../../td-jail/src/firefox.rs");
        assert!(firefox_probe
            .contains("const NETWORK_PROBE_DEADLINE: Duration = Duration::from_secs(60);"));
        assert!(firefox_probe.contains(&format!(
            "const FIREFOX_NETWORK_TEST_URL: &str = \
             \"{}\";",
            crate::shared::FIREFOX_NETWORK_TEST_URL
        )));
        assert!(firefox_probe.contains(&format!("\"{FIREFOX_NETWORK_RUNTIME_MARKER}\"")));
        assert!(evidence.contains(&format!(
            "/bin/rm -f {FIREFOX_EVIDENCE_TMP_PATH} {FIREFOX_COMPLETION_TMP_PATH}"
        )));
        let evidence_write = evidence
            .find(&format!("{FIREFOX_EVIDENCE} > {FIREFOX_EVIDENCE_TMP_PATH}"))
            .expect("Firefox evidence temporary write missing");
        let evidence_chmod = evidence
            .find(&format!(
                "/bin/td-util chmod 0644 {FIREFOX_EVIDENCE_TMP_PATH}"
            ))
            .expect("Firefox evidence chmod missing");
        let evidence_marker = evidence
            .find(&format!("/bin/echo {TD_FIREFOX_BOOT_MARKER}"))
            .expect("Firefox evidence marker missing");
        let content_marker = evidence
            .find(&format!("/bin/echo {TD_FIREFOX_CONTENT_MARKER}"))
            .expect("Firefox content marker missing");
        let application_report = evidence
            .find("/bin/td-util printf \"%s\\n\" \"$application\"")
            .expect("Firefox compositor high-water report missing");
        let content_report = evidence
            .find("/bin/td-util printf \"%s\\n\" \"$content\"")
            .expect("Firefox content-process report missing");
        let support_report = evidence
            .find("/bin/td-util printf \"%s\\n\" \"$support\"")
            .expect("Firefox support report missing");
        let network_report = evidence
            .find("/bin/td-util printf \"%s\\n\" \"$network\"")
            .expect("Firefox network report missing");
        let support_marker = evidence
            .find(&format!("/bin/echo {TD_FIREFOX_SUPPORT_MARKER}"))
            .expect("Firefox support marker missing");
        let evidence_publish = evidence
            .find(&format!(
                "/bin/mv {FIREFOX_EVIDENCE_TMP_PATH} {FIREFOX_EVIDENCE_PATH}"
            ))
            .expect("Firefox evidence publication missing");
        let completion_write = evidence
            .find(&format!(
                "{FIREFOX_COMPLETION} > {FIREFOX_COMPLETION_TMP_PATH}"
            ))
            .expect("Firefox completion temporary write missing");
        let completion_chmod = evidence
            .find(&format!(
                "/bin/td-util chmod 0644 {FIREFOX_COMPLETION_TMP_PATH}"
            ))
            .expect("Firefox completion chmod missing");
        let completion_publish = evidence
            .find(&format!(
                "/bin/mv {FIREFOX_COMPLETION_TMP_PATH} {FIREFOX_COMPLETION_PATH}"
            ))
            .expect("Firefox completion publication missing");
        assert!(
            evidence_write < evidence_chmod
                && network_probe < evidence_write
                && evidence_chmod < evidence_publish
                && evidence_publish < application_report
                && application_report < content_report
                && content_report < support_report
                && support_report < network_report
                && network_report < evidence_marker
                && evidence_marker < content_marker
                && content_marker < support_marker
                && support_marker < completion_write
                && completion_write < completion_chmod
                && completion_chmod < completion_publish,
            "evidence, marker and completion must have one exact order"
        );
        assert!(evidence.ends_with(&format!(
            "&& /bin/mv {FIREFOX_COMPLETION_TMP_PATH} {FIREFOX_COMPLETION_PATH} && exit 0; exit 1; fi; s=$((s+1)); [ \"$s\" -lt {FIREFOX_SUPPORT_ATTEMPTS} ] || exit 1; fi; n=$((n+1)); /bin/td-util sleep 1; done; exit 1'"
        )));
        assert_eq!(
            unit_key("firefox-evidence", "type").as_deref(),
            Some("daemon")
        );
        assert_eq!(
            unit_key("firefox-evidence", "restart").as_deref(),
            Some("never")
        );
        assert!(unit_after("firefox-evidence").contains(&"firefox".to_string()));
        assert!(unit_after("firefox-evidence").contains(&"netup".to_string()));
        assert!(unit_key("firefox-evidence", "requires").is_none());

        let input = unit_key("firefox-input", "exec").unwrap_or_default();
        let give_up = firefox_input_give_up();
        assert!(input.starts_with(&format!(
            "/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" \
             {FIREFOX_INPUT_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac; \
             primary_home=$(/bin/td-login exec-primary -- /bin/printenv HOME) || {give_up}; \
             /bin/td-login exec-primary -- /bin/rm -f \
             \"$primary_home/Downloads/{FIREFOX_DOWNLOAD_NAME}\" \
             \"$primary_home/Downloads/{FIREFOX_DOWNLOAD_NAME}.part\" || {give_up}; n=0; while \
             [ \"$n\" -lt {FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS} ]; do \
             evidence=$(/bin/td-util cat {FIREFOX_COMPLETION_PATH} 2>/dev/null); \
             [ \"$evidence\" = {FIREFOX_COMPLETION} ] && break"
        )));
        assert!(input.contains(&format!(
            "[ \"$n\" -lt {FIREFOX_INPUT_EVIDENCE_WAIT_ITERATIONS} ] || {give_up}; \
             n=0; while [ \"$n\" -lt {FIREFOX_INPUT_ATTEMPTS} ]; do \
             /bin/td-login exec-service-as tda65536 -- /bin/td-jail \
             --probe-firefox-input arm && break"
        )));
        assert!(!input.contains("/home/tester") && !input.contains("/home/alice"));
        let stages = [
            "arm &&",
            "focus ||",
            "menu &&",
            "final &&",
            "clipboard-refocus-arm &&",
            "clipboard-refocus &&",
            "clipboard ||",
            "download ||",
            "file-chooser ||",
            "file-chooser-focus ||",
            "file-chooser-result ||",
        ];
        assert_eq!(
            stages.len(),
            usize::from(FIREFOX_RETRIED_INPUT_STAGES.saturating_add(5))
        );
        for stage in stages {
            assert_eq!(
                input
                    .matches(&format!("--probe-firefox-input {stage}"))
                    .count(),
                1
            );
        }
        let arm = input.find("--probe-firefox-input arm &&").unwrap();
        let focus = input.find("--probe-firefox-input focus ||").unwrap();
        let menu = input.find("--probe-firefox-input menu &&").unwrap();
        let final_stage = input.find("--probe-firefox-input final &&").unwrap();
        let clipboard_refocus_arm = input
            .find("--probe-firefox-input clipboard-refocus-arm &&")
            .unwrap();
        let clipboard_refocus = input
            .find("--probe-firefox-input clipboard-refocus &&")
            .unwrap();
        let clipboard = input.find("--probe-firefox-input clipboard ||").unwrap();
        assert_eq!(FIREFOX_INPUT_ATTEMPTS, 3);
        // Clipboard runs once: its focus retries are td-jail's, inside one
        // Marionette session, and the unit gives up loudly if it fails.
        assert_eq!(
            give_up,
            format!(
                "{{ /bin/td-util printf \"%s\\n\" {TD_FIREFOX_INPUT_FAILED_MARKER}; exit 1; }}"
            )
        );
        assert_eq!(
            input
                .matches(&format!("--probe-firefox-input clipboard || {give_up}; "))
                .count(),
            1
        );
        // Every failure says so before the unit exits: each stage's, the
        // download and file-chooser waits', the home lookup, the download
        // cleanup, the evidence wait and the completion's publication. Only
        // a boot without the token leaves quietly.
        assert_eq!(input.matches(&give_up).count(), stages.len() + 6);
        assert_eq!(
            input.matches("exit 1").count(),
            input.matches(&give_up).count()
        );
        assert!(input.ends_with(&format!("&& exit 0; {give_up}'")));
        assert!(!input.contains("FOCUS-RETRY"));
        let download = input.find("--probe-firefox-input download ||").unwrap();
        let file_probe = input.find("--probe-firefox-download").unwrap();
        let file_chooser = input.find("--probe-firefox-input file-chooser ||").unwrap();
        let file_chooser_focus = input
            .find("--probe-firefox-input file-chooser-focus ||")
            .unwrap();
        let portal_completions = input
            .match_indices(PORTAL_FILE_CHOOSER_COMPLETED)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(portal_completions.len(), 2);
        let file_chooser_result = input
            .find("--probe-firefox-input file-chooser-result ||")
            .unwrap();
        let completion = input.find(FIREFOX_INPUT_STAGES_COMPLETION).unwrap();
        assert!(
            arm < focus
                && focus < menu
                && menu < final_stage
                && final_stage < clipboard_refocus_arm
                && clipboard_refocus_arm < clipboard_refocus
                && clipboard_refocus < clipboard
                && clipboard < download
                && download < file_probe
                && file_probe < portal_completions[0]
                && portal_completions[0] < file_chooser
                && file_chooser < file_chooser_focus
                && file_chooser_focus < portal_completions[1]
                && portal_completions[1] < file_chooser_result
                && file_chooser_result < completion,
            "input evidence and completion must retain their exact stage order"
        );
        assert!(input.contains("/bin/td-util printf \"%s\\n\" \"$download\""));
        assert!(input.contains(&format!(
            "while [ \"$n\" -lt {FIREFOX_DOWNLOAD_OBSERVE_ATTEMPTS} ]; do if download="
        )));
        assert!(input.contains(&format!(
            "while [ \"$n\" -lt {FIREFOX_FILE_CHOOSER_TIMEOUT_SECS} ]; do portal_now=$(/bin/rg -c \
             \"^{PORTAL_FILE_CHOOSER_COMPLETED} .* response=0$\" {PORTAL_SERVICE_LOG}"
        )));
        assert!(input.contains("[ \"$portal_now\" -gt \"$portal_done\" ] && break"));
        assert!(input.contains(&format!(
            "{FIREFOX_INPUT_STAGES_COMPLETION} > {FIREFOX_INPUT_COMPLETION_TMP_PATH}"
        )));
        assert!(input.contains(&format!(
            "/bin/mv {FIREFOX_INPUT_COMPLETION_TMP_PATH} {FIREFOX_INPUT_COMPLETION_PATH}"
        )));
        assert_eq!(
            unit_after("firefox-input"),
            vec!["terminal-authority-evidence"]
        );
        assert_eq!(unit_key("firefox-input", "type").as_deref(), Some("daemon"));
        assert_eq!(
            unit_key("firefox-input", "restart").as_deref(),
            Some("never")
        );
        assert_eq!(
            unit_key("firefox-input", "requires").as_deref(),
            Some("terminal-authority-evidence")
        );

        let soak = unit_key("firefox-soak", "exec").unwrap_or_default();
        let audit_case = format!(
            "case \" $(/bin/cat /proc/cmdline) \" in *\" \
             {FIREFOX_AUDIT_CMDLINE_TOKEN} \"*)"
        );
        for exact in [
            format!("[ \"$n\" -lt {FIREFOX_INPUT_PRE_SOAK_WAIT_ITERATIONS} ]"),
            format!("[ \"$input\" = {FIREFOX_INPUT_STAGES_COMPLETION} ]"),
            format!("/bin/td-jail --probe-process-token {FIREFOX_NAME} --marionette"),
            "set -- $process_before; [ \"$#\" = 5 ]".to_string(),
            "case \"$4\" in pid=*) firefox_pid=${4#pid=};;".to_string(),
            "case \"$firefox_pid\" in \"\"|*[!0-9]*|0) exit 1;;".to_string(),
            format!("/bin/td-busd application {SESSION_BUS_SOCKET} {FIREFOX_NAME}"),
            "/bin/td-jail --probe-firefox-soak".to_string(),
            format!("[ \"$soak\" = \"{TD_FIREFOX_SOAK_MARKER}\" ]"),
            audit_case.clone(),
            format!("{FIREFOX_SECCOMP_PROBE_PATH} --audit-marker end"),
            format!("[ \"$n\" -lt {FIREFOX_SECCOMP_AUDIT_WAIT_ITERATIONS} ]"),
            "/bin/dmesg | /bin/td-jail --probe-firefox-seccomp-audit \
             \"$firefox_pid\""
                .to_string(),
            format!("2>{FIREFOX_SECCOMP_AUDIT_ERROR_PATH}"),
            format!("/bin/td-util cat {FIREFOX_SECCOMP_AUDIT_ERROR_PATH} >&2"),
            format!("[ \"$seccomp\" = \"{TD_FIREFOX_SECCOMP_AUDIT_MARKER}\" ]"),
            "[ -z \"$seccomp\" ] || /bin/td-util printf \"%s\\n\" \"$seccomp\"".to_string(),
            format!(
                "/bin/td-compositor probe-application {FIREFOX_WINDOW_READY_SOCKET} \
                 {FIREFOX_APP_ID} {FIREFOX_CONTENT_RGB_A} {FIREFOX_CONTENT_RGB_B}"
            ),
            format!("{FIREFOX_INPUT_COMPLETION} > {FIREFOX_INPUT_COMPLETION_TMP_PATH}"),
        ] {
            assert!(soak.contains(&exact), "Firefox soak omitted {exact:?}");
        }
        assert_eq!(soak.matches("--probe-process-token").count(), 2);
        assert_eq!(soak.matches("/bin/td-busd application").count(), 2);
        assert_eq!(
            soak.matches("/bin/td-compositor probe-application").count(),
            2
        );
        assert_eq!(soak.matches("--probe-firefox-soak").count(), 1);
        assert_eq!(
            soak.matches(&format!(
                "/bin/td-util cat {FIREFOX_SECCOMP_AUDIT_ERROR_PATH} >&2"
            ))
            .count(),
            1,
            "the terminal audit failure must preserve its parser diagnostic"
        );
        let before_process = soak.find("process_before=").unwrap();
        let process_pid = soak.find("set -- $process_before").unwrap();
        let before_bus = soak.find("bus_before=").unwrap();
        let before_wayland = soak.find("wayland_before=").unwrap();
        let navigation = soak.find("soak=$(").unwrap();
        let after_process = soak.find("process_after=").unwrap();
        let same_process = soak
            .find("[ \"$process_after\" = \"$process_before\" ]")
            .unwrap();
        let after_bus = soak.find("bus_after=").unwrap();
        let same_bus = soak.find("[ \"$bus_after\" = \"$bus_before\" ]").unwrap();
        let after_wayland = soak.find("wayland_after=").unwrap();
        let same_wayland = soak
            .find("[ \"$wayland_after\" = \"$wayland_before\" ]")
            .unwrap();
        let audit_case = soak.find(&audit_case).unwrap();
        let audit_end = soak.find("--audit-marker end").unwrap();
        let seccomp = soak.find("seccomp=$(/bin/dmesg |").unwrap();
        let marker = soak
            .find("/bin/td-util printf \"%s\\n\" \"$soak\"")
            .unwrap();
        let seccomp_marker = soak
            .find("/bin/td-util printf \"%s\\n\" \"$seccomp\"")
            .unwrap();
        let published = soak.find(FIREFOX_INPUT_COMPLETION).unwrap();
        assert!(
            before_process < process_pid
                && process_pid < before_bus
                && before_bus < before_wayland
                && before_wayland < navigation
                && navigation < after_process
                && after_process < same_process
                && same_process < after_bus
                && after_bus < same_bus
                && same_bus < after_wayland
                && after_wayland < same_wayland
                && same_wayland < audit_case
                && audit_case < audit_end
                && audit_end < seccomp
                && seccomp < marker
                && marker < seccomp_marker
                && seccomp_marker < published,
            "Firefox continuity evidence or publication is out of order"
        );
        assert_eq!(unit_after("firefox-soak"), vec!["firefox-input"]);
        assert_eq!(unit_key("firefox-soak", "type").as_deref(), Some("daemon"));
        assert_eq!(
            unit_key("firefox-soak", "restart").as_deref(),
            Some("never")
        );
        assert!(unit_key("firefox-soak", "requires").is_none());

        assert!(
            !build_td_svc_conf(&SYSTEM).contains("/bin/td-ui-demo"),
            "the synthetic client must not remain on the system boot path"
        );
    }

    /// Each source-built application is one td-ui window of its own,
    /// launched direct as Firefox is: probed through the compositor's
    /// layout report naming its toplevel by app id, handed to the session
    /// cgroup like every handed-off unit, ordered behind the broker every
    /// jail registers with, and never restarted by td-svc. Its evidence oneshot requires the
    /// window, runs under the autotest token alone, and prints the marker
    /// only after td-jail finds the client itself, by the program its entry
    /// runs as, still in the instance. Placement is the compositor's own map
    /// rule: the applications' workspace is made active before any starts,
    /// the view returns to the first once all are decided, and Firefox maps
    /// only after the placement evidence has read the compositor's report
    /// with the shell alone on the first workspace.
    #[test]
    fn the_source_built_applications_are_td_ui_windows_launched_direct() {
        assert_eq!(entry_program(TD_MAIL_ENTRY), "td-mail");
        assert_eq!(entry_program(TD_NEWS_ENTRY), "td-news");
        assert_eq!(entry_program("td-news"), "td-news");
        assert!(
            (2..=9).contains(&TERMINAL_APPLICATION_WORKSPACE),
            "the control channel's vocabulary is the keyboard's nine workspaces, and the \
             first is the shell's and Firefox's, whose tiles the physical-input oracle binds"
        );
        for (unit, workspace, after) in [
            (
                "applications-workspace",
                TERMINAL_APPLICATION_WORKSPACE,
                vec!["terminal"],
            ),
            ("shell-workspace", 1, vec!["mail", "news", "web", "pdf"]),
        ] {
            let switch = format!(
                "/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} \
                 workspace {workspace}"
            );
            assert_eq!(
                unit_key(unit, "exec").as_deref(),
                Some(switch.as_str()),
                "{unit}"
            );
            assert_eq!(unit_key(unit, "type").as_deref(), Some("oneshot"), "{unit}");
            assert_eq!(
                unit_key(unit, "cgroup").as_deref(),
                Some("session"),
                "{unit}"
            );
            assert_eq!(
                unit_key(unit, "requires").as_deref(),
                Some("wayland"),
                "{unit}"
            );
            assert_eq!(
                unit_key(unit, "timeout").as_deref(),
                Some(svc_timeouts::APPLICATION_PLACE.to_string().as_str()),
                "{unit}"
            );
            assert_eq!(unit_after(unit), after, "{unit}");
        }
        for (unit, name, entry, marker) in [
            ("mail", TD_MAIL_NAME, TD_MAIL_ENTRY, TD_MAIL_BOOT_MARKER),
            ("news", TD_NEWS_NAME, TD_NEWS_ENTRY, TD_NEWS_BOOT_MARKER),
        ] {
            assert_eq!(unit, name, "the unit is named by the launcher");
            let program = entry_program(entry);
            let exec = unit_key(unit, "exec").unwrap_or_default();
            let ready = unit_key(unit, "ready").unwrap_or_default();
            // A td-ui window of its own, launched direct as Firefox is;
            // ready is the compositor's report naming its toplevel by
            // the app id the client sets, which is the program's name.
            assert_eq!(
                exec,
                format!("/bin/td-authd application-start {UI_UID} {name} direct --")
            );
            assert_eq!(
                ready,
                format!(
                    "/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{WINDOW_RECORD}{program} title=\"'"
                )
            );
            assert_eq!(unit_key("fetchd", "exec"), Some(format!("/bin/td-login exec-primary -- /bin/td-fetchd run --socket /run/user/{UI_UID}/td-fetch/socket")));
            assert_eq!(unit_key(unit, "type").as_deref(), Some("daemon"), "{unit}");
            assert_eq!(
                unit_key(unit, "restart").as_deref(),
                Some("never"),
                "{unit}"
            );
            assert_eq!(
                unit_key(unit, "cgroup").as_deref(),
                Some("session"),
                "{unit}"
            );
            assert_eq!(
                unit_key(unit, "requires").as_deref(),
                Some(if name == "mail" {
                    "wayland,busd,mail-fetch,td-firstboot"
                } else {
                    "wayland,busd,news-fetch,td-firstboot"
                }),
                "{unit}"
            );
            // The switch is an ordering, not a requirement: a channel that
            // failed loses the placement, not the applications. The fetch
            // service is a requirement: the jail proves its socket accepting
            // before it launches (applications/updates.md#td-mail-and-td-news).
            assert_eq!(
                unit_after(unit),
                if unit == "mail" {
                    vec![
                        "busd",
                        "portal",
                        "mail-fetch",
                        "applications-workspace",
                        "firefox-tls-setup",
                    ]
                } else {
                    vec!["busd", "news-fetch", "applications-workspace"]
                },
                "{unit}"
            );
            let uid = if name == "mail" { MAIL_UID } else { NEWS_UID };
            let evidence = format!("{unit}-evidence");
            let exec = unit_key(&evidence, "exec").unwrap_or_default();
            assert!(exec.contains(AUTOTEST_CMDLINE_TOKEN), "{exec}");
            assert!(
                exec.contains(&format!(
                    "/bin/td-jail --probe-process-token {name} {program} && /bin/td-login exec-service-as tda{uid} -- /bin/td-jail --probe-application-filter {name} {name} && /bin/echo {marker}'"
                )),
                "{exec}"
            );
            assert_eq!(
                unit_key(&evidence, "requires").as_deref(),
                Some(unit),
                "{evidence}"
            );
            assert!(
                exec.contains(&format!("/bin/td-util sleep {APPLICATION_SETTLE_SECS};")),
                "{exec}"
            );
            assert_eq!(
                unit_key(&evidence, "type").as_deref(),
                Some("oneshot"),
                "{evidence}"
            );
            assert_eq!(
                unit_key(&evidence, "timeout").as_deref(),
                Some(svc_timeouts::APPLICATION_EVIDENCE.to_string().as_str()),
                "{evidence}"
            );
            // The marker is one exact console line, so the probe waits for
            // TLS setup's decision: its failure-path text cannot prefix it.
            assert_eq!(
                unit_after(&evidence),
                vec![unit, "firefox-tls-setup"],
                "{evidence}"
            );
        }
        // td-web's window is started as news's is, but as its own service
        // account with a fetch service of its own (td-web/DESIGN.md §3),
        // which it requires: the jail proves that socket accepting before
        // it launches. On an ordinary boot the launcher card starts it.
        assert_eq!(entry_program(TD_WEB_ENTRY), "td-web");
        assert_eq!(
            unit_key(TD_WEB_NAME, "exec"),
            Some(format!(
                "/bin/td-authd application-start {UI_UID} {TD_WEB_NAME} direct --"
            ))
        );
        assert_eq!(
            unit_key(TD_WEB_NAME, "ready"),
            Some(format!(
                "/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{WINDOW_RECORD}td-web title=\"'"
            ))
        );
        for (key, value) in [
            ("type", "daemon"),
            ("restart", "never"),
            ("cgroup", "session"),
            ("unless-exists", APPLICATIONS_ON_DEMAND),
            ("requires", "wayland,busd,web-fetch,td-firstboot"),
        ] {
            assert_eq!(unit_key(TD_WEB_NAME, key).as_deref(), Some(value), "{key}");
        }
        assert_eq!(
            unit_after(TD_WEB_NAME),
            vec!["busd", "web-fetch", "applications-workspace"]
        );
        let web = SHIPPED_APPLICATIONS
            .iter()
            .find(|application| application.name == TD_WEB_NAME)
            .unwrap();
        assert_eq!(web.class, Class::Service);
        assert_eq!(
            td_engine::workload_accounts::Ledger::default()
                .seed([])
                .unwrap()
                .uid_of(td_engine::workload_accounts::Kind::Application, TD_WEB_NAME),
            Some(WEB_UID)
        );
        // Its link evidence: news's td-open asks the portal for td-web, and
        // the window and the portal's log must show the link opened there.
        let exec = unit_key("web-link-evidence", "exec").unwrap_or_default();
        for part in [
            AUTOTEST_CMDLINE_TOKEN.to_string(),
            format!("--with web {TD_WEB_LINK_TARGET} "),
            format!("/bin/grep -q \"{WINDOW_RECORD}td-web title={TD_WEB_LINK_TARGET} - td-web\""),
            "handler=web response=0 outcome=opened".to_string(),
            format!("/bin/echo {TD_WEB_LINK_MARKER}'"),
        ] {
            assert!(exec.contains(&part), "{part}: {exec}");
        }
        assert_eq!(
            unit_key("web-link-evidence", "requires").as_deref(),
            Some("web,portal")
        );
        assert_eq!(
            unit_key("web-link-evidence", "timeout").as_deref(),
            Some(svc_timeouts::WEB_LINK_EVIDENCE.to_string().as_str())
        );
        // td-open's own deadline for one portal answer (td-open/src/main.rs).
        let td_open_deadline_secs = 30;
        // td-open's attempts each within td-open's deadline, then the
        // layout's and the log's polls, a second apart, with headroom.
        assert!(
            WEB_LINK_OPEN_ATTEMPTS * (td_open_deadline_secs + 1) + WEB_LINK_ATTEMPTS * 3 + 10
                <= svc_timeouts::WEB_LINK_EVIDENCE
        );
        // Its evidence is news's, but td-jail is asked as the account whose
        // delegated cgroup holds the jail, not as the login user.
        let exec = unit_key("web-evidence", "exec").unwrap_or_default();
        assert!(exec.contains(AUTOTEST_CMDLINE_TOKEN), "{exec}");
        assert!(
            exec.contains(&format!(
                "/bin/td-util sleep {APPLICATION_SETTLE_SECS}; /bin/td-login exec-service-as tda{WEB_UID} -- /bin/td-jail --probe-process-token {TD_WEB_NAME} td-web && /bin/td-login exec-service-as tda{WEB_UID} -- /bin/td-jail --probe-application-filter {TD_WEB_NAME} {TD_WEB_NAME} && /bin/echo {TD_WEB_BOOT_MARKER}'"
            )),
            "{exec}"
        );
        assert!(!exec.contains("exec-primary"), "{exec}");
        for (key, value) in [
            ("type", "oneshot".to_string()),
            ("requires", TD_WEB_NAME.into()),
            ("unless-exists", LIVE_MEDIUM.into()),
            ("timeout", svc_timeouts::APPLICATION_EVIDENCE.to_string()),
        ] {
            assert_eq!(
                unit_key("web-evidence", key).as_deref(),
                Some(value.as_str()),
                "{key}"
            );
        }
        // An exact console line, so it waits for TLS setup's decision too.
        assert_eq!(
            unit_after("web-evidence"),
            vec![TD_WEB_NAME, "firefox-tls-setup"]
        );
        // web's serves its navigations and their subresources, eight out at
        // once (td-web/DESIGN.md §10, "Slots").
        for (name, uid, workers) in [
            ("mail", MAIL_UID, ""),
            ("news", NEWS_UID, ""),
            ("web", WEB_UID, " --workers 12"),
        ] {
            let fetch = format!("{name}-fetch");
            for (key, value) in [
            (
                "exec",
                format!(
                    "/bin/td-login exec-service-as tda{uid} -- /bin/td-fetchd run --socket /run/user/{uid}/td-fetch/socket{workers}"
                ),
            ),
            (
                "ready",
                format!(
                    "/bin/td-login exec-service-as tda{uid} -- /bin/td-fetchd probe /run/user/{uid}/td-fetch/socket"
                ),
            ),
            ("type", "daemon".into()),
            ("restart", "always".into()),
            ("cgroup", "session".into()),
            ("requires", "td-firstboot".into()),
        ] {
            assert_eq!(
                unit_key(&fetch, key).as_deref(),
                Some(value.as_str()),
                "{key}"
            );
        }
            // Not on demand: a skipped service would satisfy [web]'s requires=
            // with no socket behind it.
            assert_eq!(unit_key(&fetch, "unless-exists"), None);
        }
        // The unit's twelve are td-web's and td-launch's on a host.
        let bound = |text: &str, prefix: &str| {
            text.lines()
                .find_map(|line| line.trim_start().strip_prefix(prefix))
                .map(|rest| rest.trim_end_matches(';').trim().to_string())
        };
        assert_eq!(
            bound(
                include_str!("../../../td-web/src/subresource.rs"),
                "pub const SERVICE_WORKERS: usize ="
            )
            .as_deref(),
            Some("12")
        );
        assert_eq!(
            bound(
                include_str!("../../../net/src/launch.rs"),
                "const WEB_FETCH_WORKERS: &str ="
            )
            .as_deref(),
            Some("\"12\"")
        );
        let exec = unit_key("placement-evidence", "exec").unwrap_or_default();
        assert!(exec.contains(AUTOTEST_CMDLINE_TOKEN), "{exec}");
        assert!(
            exec.contains(&format!(
                "/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} layout"
            )),
            "{exec}"
        );
        // The occupied set is matched as a whole line: `1,2,3` would mean a
        // keystroke inside the bracket put a window elsewhere.
        assert!(
            exec.contains(&format!(
                "/bin/grep -qxF \"workspace active=1 occupied=1,{TERMINAL_APPLICATION_WORKSPACE}\" &&"
            )),
            "{exec}"
        );
        // The count is anchored to the record's own fields: a title, which is
        // last on the line and the client's, cannot inflate it.
        assert!(
            exec.contains("/bin/grep -c \"^window id=[^ ]* object=[^ ]* workspace=1 \")\" -eq 1"),
            "{exec}"
        );
        assert!(
            exec.ends_with(&format!("&& /bin/echo {TD_APPLICATIONS_PLACED_MARKER}'")),
            "{exec}"
        );
        assert_eq!(
            unit_key("placement-evidence", "type").as_deref(),
            Some("oneshot")
        );
        assert_eq!(
            unit_key("placement-evidence", "requires").as_deref(),
            Some("shell-workspace")
        );
        assert_eq!(
            unit_key("placement-evidence", "timeout").as_deref(),
            Some(svc_timeouts::APPLICATION_PLACE.to_string().as_str())
        );
        assert_eq!(
            unit_after("placement-evidence"),
            vec!["shell-workspace", "firefox-tls-setup"],
            "its marker is an exact line too"
        );
        assert!(
            unit_after("firefox").contains(&"placement-evidence".to_string()),
            "Firefox's window maps only once the first workspace is the shell's alone again"
        );
    }

    /// The placement evidence parses the compositor's own report, so the
    /// syntax it matches is pinned to the source that writes it, and the
    /// range the workspace constant is pinned to is the layout's.
    #[test]
    fn the_placement_evidence_reads_the_report_the_compositor_writes() {
        let control = include_str!("../../../td-compositor/src/control.rs");
        assert!(control.contains(
            "\"workspace active={} occupied={}\\nopen-with shown={shown} rows={} settled={settled}\\n\","
        ));
        assert!(control.contains("occupied.join(\",\")"));
        assert!(control.contains("\"window id={} object={}:{} workspace={} x={} y={} width={} \\"));
        let layout = include_str!("../../../td-compositor/src/layout.rs");
        assert!(layout.contains("pub(crate) const INITIAL_WORKSPACE: u8 = 1;"));
        assert!(layout.contains("pub(crate) const FINAL_WORKSPACE: u8 = 9;"));
    }

    // A renamed package or a new runtime version would leave its application
    // on the wider standard program, and nothing else would notice.
    #[test]
    fn the_allowlisted_applications_are_the_packages_td_jail_names() {
        const AUTHORITY: &str = include_str!("../../../td-jail/src/authority.rs");
        let runtime = super::super::static_runtime::recipe();
        for declaration in [
            format!(
                "const STATIC_RUNTIME: &str = \"{}-{}\";",
                runtime.name, runtime.version
            ),
            format!("const MAIL_NAME: &str = \"{TD_MAIL_NAME}\";"),
            format!("const NEWS_NAME: &str = \"{TD_NEWS_NAME}\";"),
            format!("const WEB_NAME: &str = \"{TD_WEB_NAME}\";"),
        ] {
            assert_eq!(AUTHORITY.matches(&declaration).count(), 1, "{declaration}");
        }
        // And another static application is a decision, not a silent
        // default: mail, news and web each have a list derived from their
        // realized binary (applications/jail.md#per-application-allowlists),
        // and td-jail's selection names each. pdf, td-pdf-view, keeps the
        // standard program until its list is derived, which its evidence
        // unit asks td-jail for by name.
        let mut on_the_runtime: Vec<&str> = SHIPPED_APPLICATIONS
            .iter()
            .filter(|application| application.runtime == runtime.name)
            .map(|application| application.name)
            .collect();
        on_the_runtime.sort_unstable();
        assert_eq!(
            on_the_runtime,
            [TD_MAIL_NAME, TD_NEWS_NAME, TD_PDF_NAME, TD_WEB_NAME]
        );
        let selection = AUTHORITY
            .split("fn application_filter(")
            .nth(1)
            .and_then(|rest| rest.split("\nfn ").next())
            .unwrap();
        for arm in [
            "MAIL_NAME => ApplicationFilter::Mail",
            "NEWS_NAME => ApplicationFilter::News",
            "WEB_NAME => ApplicationFilter::Web",
        ] {
            assert!(selection.contains(arm), "{arm}");
        }
        assert!(!selection.contains("PDF") && !selection.contains("\"pdf\""));
    }

    #[test]
    fn seccomp_audit_wire_markers_are_bound_across_components() {
        const TD_UTIL_DMESG: &str = include_str!("../../../td-util/src/dmesg.rs");
        const TD_JAIL_SECCOMP: &str = include_str!("../../../td-jail/src/seccomp.rs");
        const TD_JAIL_AUTHORITY: &str = include_str!("../../../td-jail/src/authority.rs");
        assert_eq!(
            TD_UTIL_DMESG
                .matches("pub const INCOMPLETE_MARKER: &str = \"TD-DMESG-INCOMPLETE\";")
                .count(),
            1
        );
        assert_eq!(
            TD_JAIL_SECCOMP
                .matches("const DMESG_INCOMPLETE_MARKER: &str = \"TD-DMESG-INCOMPLETE\";")
                .count(),
            1
        );
        assert_eq!(
            TD_FIREFOX_SECCOMP_AUDIT_MARKER,
            "TD-FIREFOX-SECCOMP-OK probes=19"
        );
        assert_eq!(FIREFOX_AUDIT_CMDLINE_TOKEN, "td.firefox-seccomp-audit=1");
        for declaration in [
            "const AUTOTEST_CMDLINE_TOKEN: &str = \"td.autotest=1\";",
            "const FIREFOX_INPUT_CMDLINE_TOKEN: &str = \"td.firefox-input=1\";",
            "const FIREFOX_AUDIT_CMDLINE_TOKEN: &str = \
             \"td.firefox-seccomp-audit=1\";",
            "const KERNEL_AUDIT_CMDLINE_TOKEN: &str = \"audit=1\";",
            "const FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN: &str = \
             \"audit_backlog_limit=8192\";",
            "const FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN: &str = \
             \"log_buf_len=8M\";",
        ] {
            assert_eq!(TD_JAIL_AUTHORITY.matches(declaration).count(), 1);
        }
        assert_eq!(
            TD_JAIL_SECCOMP
                .matches(
                    "pub(crate) const FIREFOX_AUDIT_MARKER: &str = \
                     \"TD-FIREFOX-SECCOMP-OK probes=19\";"
                )
                .count(),
            1
        );
    }

    /// The human's directories reach an application through the grant
    /// table alone: no application declares one in its policy, no unit
    /// prepares one, the launch publishes them, and shutdown releases them
    /// all before /var goes.
    #[test]
    fn human_grants_are_published_per_launch_and_released_at_shutdown() {
        let firefox = crate::catalog::lookup("firefox").unwrap();
        let permissions = firefox.application_permissions.as_ref().unwrap();
        let keyfile = permissions.to_keyfile();
        assert!(
            keyfile.lines().all(|line| !line.starts_with("xdg-")),
            "{keyfile}"
        );
        assert!(keyfile.lines().any(|line| line == "~/Opened=ro"));
        let launch = include_str!("../../../td-authd/src/application.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let admitted = launch
            .find("let uid = admit(admission, &LAUNCH, request.owner, request.name)?;")
            .unwrap();
        let published = launch
            .find("crate::grant_views::publish(admission, Kind::Application, request.name, uid)?;")
            .unwrap();
        let exec = launch.find(".exec();").unwrap();
        assert!(admitted < published && published < exec);
        let seed = include_str!("../../../engine/src/workload_grants.rs");
        assert!(seed.contains("name: \"firefox\".into(),"));
        assert!(seed.contains(
            "access: Access::ReadWrite,\n                    path: \"Downloads\".into(),"
        ));
        let conf = build_td_svc_conf(&SYSTEM);
        assert!(!conf.contains("application-files"));
        assert!(!conf.contains("[firefox-files]"));
        let shutdown = build_shutdown(&SYSTEM);
        assert!(!shutdown.contains("application-files"));
        let release = "/bin/td-authd release-grant-views || {";
        assert_eq!(shutdown.matches(release).count(), 1);
        assert!(shutdown.find(release) < shutdown.find("/bin/umount /var || {"));
        // td-jail binds what the manifest lists, with no application named.
        let jail = include_str!("../../../td-jail/src/authority.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(
            jail.contains("views: granted_views(\n                admission,\n                state.view_policy,\n                mountinfo,\n                &state.real_home,\n                &reserved_mounts,\n            )?,")
        );
        assert!(!jail.contains("Some(\"firefox\") => \"Downloads\""));
    }

    /// The stock compositor uses only the fixed root terminal authority.
    /// Both sides of that launch must resolve into the staged image.
    #[test]
    fn stock_session_identities_paths_and_programs_agree() {
        let authority = include_str!("../../../td-authd/src/launch.rs");
        assert!(authority.contains(r#"format!("/run/td-compositor/{uid}/wayland-0")"#));
        assert!(authority.contains(r#"format!("/run/td-compositor/{uid}/td-control")"#));
        assert_eq!(
            WAYLAND_SOCKET,
            format!("/run/td-compositor/{UI_UID}/wayland-0")
        );
        assert_eq!(
            CONTROL_SOCKET,
            format!("/run/td-compositor/{UI_UID}/td-control")
        );
        let jail = include_str!("../../../td-jail/src/authority.rs");
        assert!(jail.contains(&format!("if policy.owner() == {UI_UID}")));
        assert!(jail.contains(".for_name(name).is_some_and(|rule| rule.uid == uid)"));
        let account = crate::primary_account::parse(&build_passwd(&SYSTEM)).unwrap();
        assert_eq!(crate::primary_account::UID, UI_UID);
        assert_eq!(account.name(), UI_USER);
        assert_eq!(
            account.persistent_home().to_str(),
            Some(format!("/var{UI_HOME}").as_str())
        );
        assert!(jail.contains("crate::primary_account::load()?"));
        assert!(jail.contains("fn human_source_identity("));
        assert!(jail.contains("&account.persistent_home(),"));
        let application_grants = include_str!("../../../td-authd/src/grant_views.rs");
        assert!(application_grants.contains("const HUMAN: u32 = primary_account::UID;"));
        assert!(application_grants
            .contains("portal_files::child(&homes, account.name(), HUMAN, true)?"));
        assert!(jail.contains(r#"PathBuf::from(format!("/run/user/{owner}"))"#));
        let probe = include_str!("../../../td-compositor/src/session.rs");
        assert!(probe.contains(&format!(
            "const HUMAN_RUNTIME: &str = \"/run/user/{UI_UID}\";"
        )));
        assert_eq!(unit_key("terminal-authority-evidence", "log"), None);
        assert_eq!(unit_key("terminal-authority-evidence", "console"), None);

        assert!(probe.contains(&format!("const CONTROL: &str = \"{CONTROL_SOCKET}\";")));
        assert!(probe.contains(&format!(
            "const INPUT_TOKEN: &str = \"{FIREFOX_INPUT_CMDLINE_TOKEN}\";"
        )));
        assert_eq!(
            unit_key("terminal-authority-evidence", "exec").as_deref(),
            Some("/bin/td-login exec-primary -- /bin/td-compositor probe-terminal-authority")
        );
        assert_eq!(
            unit_key("terminal-authority-evidence", "timeout").as_deref(),
            Some("90")
        );
        assert_eq!(
            unit_key("terminal-authority-evidence", "cgroup").as_deref(),
            Some("session")
        );

        let portal = include_str!("../../../td-portal/src/main.rs");
        assert!(portal.contains(&format!(
            "const FILE_CHOOSER_SOCKET: &str = \"{PORTAL_WAYLAND_SOCKET}\";"
        )));
        assert!(portal.contains(&format!(
            "const FILE_CHOOSER_RUNTIME: &str = \"{PORTAL_RUNTIME}\";"
        )));
        let provisioner = include_str!("../../../td-firstboot/src/principal_store.rs");
        assert!(provisioner.contains(r#"Directory::open(Path::new("/run"), 0, 0)?"#));
        assert!(provisioner.contains(r#"runtime_child(&run, "td-portal", (0, 0))?"#));
        assert!(provisioner.contains("&session.owner.to_string(),"));
        assert!(provisioner.contains("(session.portal, session.portal),"));
        assert_eq!(PORTAL_RUNTIME, format!("/run/td-portal/{UI_UID}"));
        let session = include_str!("../../../td-compositor/src/session.rs");
        assert!(session.contains(&format!("pub(crate) const HUMAN_UID: u32 = {UI_UID};")));
        let server = include_str!("../../../td-compositor/src/server.rs");
        assert!(include_str!("../../../td-compositor/src/vm_wire.rs")
            .contains(&format!("\"/run/td-compositor/{UI_UID}/vm-feed\"")));
        assert!(include_str!("../../../td-compositor/src/vm_bridge.rs")
            .contains(&format!("\"/run/td-compositor/{UI_UID}/vm-port\"")));
        assert!(server.contains(&format!("const PORTAL_UID: u32 = {PORTAL_RESERVED_UID};")));
        assert!(portal.contains(&format!("const PORTAL_UID: u32 = {PORTAL_RESERVED_UID};")));
        assert!(portal.contains(&format!("const PORTAL_USER: &str = \"{PORTAL_USER}\";")));
        let policy = include_str!("../../../td-busd/src/app_policy.rs");
        assert!(policy.contains(&format!(
            "pub const PORTAL_UID: u32 = {PORTAL_RESERVED_UID};"
        )));
        let grants = include_str!("../../../td-authd/src/portal_files.rs");
        assert!(grants.contains(&format!("const HUMAN: u32 = {UI_UID};")));
        assert!(grants.contains(&format!("const PORTAL: u32 = {PORTAL_RESERVED_UID};")));
        assert_eq!(UI_HOME, format!("/home/{UI_USER}"));
        assert!(grants.contains("let human = child(&home, account.name(), HUMAN, true)?;"));
        assert_eq!(
            unit_key("portal-files", "exec").as_deref(),
            Some("/bin/td-authd prepare-portal-files")
        );
        assert_eq!(
            unit_key("portal-files", "requires").as_deref(),
            Some("td-firstboot")
        );
        // Firefox's handoff view: the portal writes, Firefox reads ~/Opened.
        assert!(grants.contains(r#"("firefox", "Opened", "/var/td-portal-files/1000/Opened"),"#));
        assert_eq!(
            unit_key("firefox-handoff", "exec").as_deref(),
            Some("/bin/td-authd prepare-portal-handoff")
        );
        assert_eq!(
            unit_key("firefox-handoff", "requires").as_deref(),
            Some("td-firstboot")
        );
        let seat = include_str!("../../../td-seatd/src/main.rs");
        assert!(seat.contains(r#"const COMPOSITOR_RUNTIME_NAME: &str = "td-compositor";"#));
        assert!(seat.contains("shared_runtime(human_runtime, COMPOSITOR_RUNTIME_NAME)"));
        assert!(seat.contains("Ok(run.join(name).join(owner))"));
        assert_eq!(
            td_engine::permissions::TD_COMPOSITOR_RUNTIME_PATH,
            format!("/run/td-compositor/{UI_UID}")
        );
        assert!(seat.contains(&format!(
            "\"--compositor-uid\".into(),\n                \"{COMPOSITOR_RESERVED_UID}\".into(),"
        )));

        assert!(seat.contains(&format!(
            "const PRIVATE_DEVICES_MARKER: &str = \"{}\";",
            crate::shared::TD_COMPOSITOR_DEVICES_PRIVATE_MARKER
        )));
        assert_eq!(unit_key("seat-access-evidence", "log"), None);
        assert_eq!(unit_key("seat-access-evidence", "console"), None);
        assert_eq!(
            unit_after("seat-access-evidence"),
            vec!["wayland", "firefox-tls-setup"]
        );
        let service_accounts: Vec<_> = SYSTEM
            .users
            .iter()
            .filter(|user| user.service_only)
            .map(|user| user.name)
            .collect();
        assert_eq!(
            service_accounts,
            [
                "td-admin-build",
                "td-netd",
                td_engine::flathub_app::RUNTIME_ACCOUNT,
                NOTEBOOK_USER,
                PORTAL_USER,
                BROKER_USER,
                COMPOSITOR_USER,
                AUDIO_USER,
                INSTALLER_USER
            ]
        );
        assert_eq!(
            unit_key("wayland", "exec"),
            Some(format!(
                "/bin/td-authd terminal-serve --primary --peer-uid {COMPOSITOR_RESERVED_UID}"
            ))
        );
        let peer = unit_key("wayland", "pair-exec").unwrap_or_default();
        assert!(peer.starts_with(&format!(
            "/bin/td-login exec-service-as {COMPOSITOR_USER} -- /bin/td-compositor run "
        )));
        assert!(peer.contains("--terminal-authority stdin "));
        assert!(!peer.contains("--terminal-client"));
        let client_flags: Vec<_> = peer
            .split_ascii_whitespace()
            .filter(|word| word.starts_with("--") && word.ends_with("-client"))
            .collect();
        assert!(
            client_flags.is_empty(),
            "unstaged direct client flags: {client_flags:?}"
        );
        assert_eq!(unit_key("wayland", "cgroup").as_deref(), Some("service"));
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        for (name, package) in [
            ("td-authd", "td-authd"),
            ("td-term", "td-term"),
            ("td-taskmgr", "td-taskmgr"),
            ("td-review", "td-review"),
            ("td-agent", "td-agent"),
            ("td-sandbox", "td-sandbox"),
            ("td-photo", "td-photo"),
            ("td-editor", "td-editor"),
            ("td-pass", "td-pass"),
            ("td-desktop", "td-desktop"),
            ("td-dua", "td-dua"),
            ("td-software", "td-software"),
            ("td-mixer", "td-mixer"),
        ] {
            assert!(steps.iter().any(|step| matches!(step,
                Step::Symlink { link, target }
                if link == &format!("{{root}}/real-root/bin/{name}")
                    && target == &format!("{{in:{package}}}/bin/{name}")
            )));
        }
    }

    /// The card is the launcher table's, with no update row: an application
    /// updates only from td-software (td-software/DESIGN.md §7).
    #[test]
    fn wayland_service_uses_the_launcher_table_and_a_native_terminal() {
        // The peer uses a literal service credential switch and fixed socket
        // paths, with no shell interpreting authority arguments.
        let expected = format!(
            "/bin/td-login exec-service-as {COMPOSITOR_USER} -- /bin/td-compositor run \
             --card /run/td-seat-card --framebuffer /dev/fb0 --input /dev/input \
             --socket {WAYLAND_SOCKET} \
             --portal-socket {PORTAL_WAYLAND_SOCKET} \
             --control-socket {CONTROL_SOCKET} \
             --terminal-authority stdin \
             --application-ready-socket {FIREFOX_WINDOW_READY_SOCKET} \
             --application-app-id {FIREFOX_APP_ID} \
             --application-content-rgb-a {FIREFOX_CONTENT_RGB_A} \
             --application-content-rgb-b {FIREFOX_CONTENT_RGB_B}"
        );
        assert_eq!(
            unit_key("wayland", "pair-exec").as_deref(),
            Some(expected.as_str())
        );
    }

    /// sshd's output is captured AND copied to the console.
    ///
    /// Both halves matter and neither is implied by the other. Without `log=`,
    /// the one shipped service that talks to the network writes to a console
    /// that scrolls and is never kept. Without `console=yes`, capture takes
    /// sshd's failures OUT of the serial output the qemu boot oracle prints
    /// when sshd is the reason the boot failed — which is exactly when they
    /// are needed.
    #[test]
    fn the_sshd_unit_is_captured_and_still_reaches_the_console() {
        let table = build_td_svc_conf(&SYSTEM);
        let sshd = table
            .split("[sshd]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .unwrap_or_default()
            .to_string();
        assert!(
            sshd.contains("log=/var/log/svc/sshd.log"),
            "sshd's output is not captured: {sshd}"
        );
        assert!(
            sshd.contains("console=yes"),
            "sshd is captured but no longer reaches the console; the boot oracle's \
             'Last serial output' would stop carrying the reason sshd failed: {sshd}"
        );
    }

    /// The `[wayland]` pair, td-authd and the compositor, is captured where
    /// the desktop's owner can read it (td-svc/DESIGN.md §8) and still
    /// reaches the console, where the boot oracles read the compositor's
    /// markers behind the unit's name.
    #[test]
    fn the_wayland_pair_is_captured_and_still_reaches_the_console() {
        assert_eq!(
            unit_key("wayland", "log").as_deref(),
            Some("/var/log/svc/wayland.log")
        );
        assert_eq!(unit_key("wayland", "console").as_deref(), Some("yes"));
    }

    /// sshd stops its whole service leaf, so a stop, restart or shutdown ends
    /// td-sshd's sessions that left its process group
    /// (td-login/TOKEN-LOGIN.md, increment 5's A1). The key needs the leaf
    /// sshd already owns: the default `cgroup=service` and no terminal.
    #[test]
    fn the_sshd_unit_stops_its_whole_leaf() {
        assert_eq!(unit_key("sshd", "stop").as_deref(), Some("leaf"));
        assert_eq!(unit_key("sshd", "cgroup"), None);
        assert_eq!(unit_key("sshd", "tty"), None);
        assert_eq!(unit_key("sshd", "pair-exec"), None);
        let leaf_units: Vec<String> = parse_td_svc_conf()
            .into_iter()
            .filter(|(_, keys)| keys.iter().any(|(k, _)| k == "stop"))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            leaf_units,
            ["td-admin", "sshd"],
            "another unit declares stop="
        );
        assert_eq!(
            unit_key("td-admin", "exec").as_deref(),
            Some("/bin/td-admin serve")
        );
    }

    /// Every oneshot carries an explicit `timeout=`.
    ///
    /// td-svc defaults one, but its default is sized for a small job and these are not
    /// — netup runs DHCP with retries, bootsuccess has a cmdline-configurable wait. A
    /// oneshot killed early is a service that silently did not happen, so the values are
    /// backstops against a hang, well above what the job can take. Daemons get none:
    /// td-svc rejects `timeout=` on a daemon, which uses `ready-timeout=` instead.
    #[test]
    fn every_oneshot_bounds_itself_and_no_daemon_does() {
        for (name, keys) in parse_td_svc_conf() {
            let kind = keys
                .iter()
                .find(|(k, _)| k == "type")
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| unreachable!("unit {name} declares no type="));
            let timeout = keys.iter().find(|(k, _)| k == "timeout").map(|(_, v)| v);
            match kind.as_str() {
                "oneshot" => {
                    let secs: u32 = timeout
                        .unwrap_or_else(|| unreachable!("oneshot {name} has no timeout="))
                        .parse()
                        .unwrap_or_else(|_| unreachable!("{name}: timeout= is not a number"));
                    assert!(
                        secs >= svc_timeouts::HOSTNAME,
                        "{name}: a {secs}s bound is below even the trivial jobs' — a \
                         timeout that fires early makes a service silently not happen"
                    );
                }
                "daemon" => assert!(
                    timeout.is_none(),
                    "{name}: td-svc REJECTS timeout= on a daemon, so this table would \
                     fail `td-svc check` and the image build with it"
                ),
                other => unreachable!("unit {name} has unknown type '{other}'"),
            }
        }
    }

    /// The timeout VALUES, pinned against the worst case each one covers.
    ///
    /// `every_oneshot_bounds_itself_and_no_daemon_does` asserts only that a bound exists
    /// and clears a 30s floor, so `NETUP` could go from 300 to 31 with every host test
    /// green — and 31 is below what the job takes: td-netd is 3 tries x 2s DISCOVER plus
    /// the same REQUEST (12s), then under the nettest token a 3s-timeout resolve and a 5s
    /// connect. A oneshot that outruns its bound is TERMed and marked failed, so netup
    /// would silently not configure the link and sshd would start against a half-open
    /// network — visible only to the qemu oracle. Under the inittab these jobs had NO
    /// bound, so a too-tight value is a failure mode this landing introduces, and the
    /// values are therefore reviewed constants rather than free parameters.
    /// The td-svc backstop is not the only clock over this loop: the HOST kills the
    /// VM at `DEFAULT_BOOT_TIMEOUT_SECS`. If it gives up first, an unhealthy boot
    /// stops being diagnosable — the guest never reaches the branch that prints WHICH
    /// probe failed, and the oracle reports a bare timeout instead. So the ceiling
    /// must outlast the profiler-evidence ordering boundary plus the guest's own
    /// patience, which is the clamped iteration count times what an iteration may
    /// cost.
    ///
    /// Review found this the other way round: the rollback pass raised the guest's
    /// per-iteration budget past the host's whole ceiling, which no test noticed
    /// because nothing related the two.
    #[test]
    fn the_host_ceiling_outlasts_the_guest_loop_it_waits_for() {
        let guest = u64::from(BOOT_SUCCESS_RETRY_MAX_SECS)
            .saturating_mul(u64::from(BOOT_SUCCESS_ITERATION_BUDGET_SECS));
        let serial = u64::from(svc_timeouts::HOSTNAME)
            .saturating_add(u64::from(svc_timeouts::FIRSTBOOT))
            .saturating_add(u64::from(svc_timeouts::ROOTCHECK));
        let predecessor =
            u64::from(PROFILER_EVIDENCE_SERVICE_TIMEOUT_SECS).max(u64::from(svc_timeouts::NETUP));
        let required = serial
            .saturating_add(guest)
            .saturating_add(predecessor)
            .saturating_add(crate::shared::QEMU_GUEST_WAIT_MARGIN_SECS);
        assert!(
            crate::shared::DEFAULT_BOOT_TIMEOUT_SECS >= required,
            "the host gives up after {}s while the guest's boot-success loop may run \
             {}s ({BOOT_SUCCESS_RETRY_MAX_SECS} iterations x \
             {BOOT_SUCCESS_ITERATION_BUDGET_SECS}s), after {}s of serial identity/root \
             checks and the slower of the profiler evidence and network services' \
             {}s ceilings; the VM would be killed mid-loop or before its {}s diagnostic \
             margin elapsed, and the failure would be reported with no guest-side \
             reason in it",
            crate::shared::DEFAULT_BOOT_TIMEOUT_SECS,
            guest,
            serial,
            predecessor,
            crate::shared::QEMU_GUEST_WAIT_MARGIN_SECS
        );
    }

    #[test]
    fn each_timeout_stays_above_the_worst_case_its_comment_claims() {
        // A backstop must clear its worst case with room, not by a hair: these run on a
        // TCG-emulated VM with a cold page cache, and the numbers below are computed from
        // read timeouts and spawn counts, not measured. So the rule is 2x the worst case.
        // Verified red at NETUP=31 — which cleared the old raw 26s and still failed here.
        const HEADROOM: u32 = 2;
        // (value, worst case in seconds, what that worst case is)
        let floors: [(u32, u32, &str); 9] = [
            (
                svc_timeouts::HOSTNAME,
                1,
                "one file read plus sethostname(2)",
            ),
            (
                svc_timeouts::FIRSTBOOT,
                60,
                "ed25519 keygen, writes to /var, then sync",
            ),
            (
                svc_timeouts::ROOTCHECK,
                50,
                "~50 process spawns incl. two exec-primary runs, plus a sync",
            ),
            (
                svc_timeouts::SEAT,
                1,
                "one sysfs/devtmpfs scan plus ownership and mode verification",
            ),
            (
                svc_timeouts::NETUP,
                306,
                "DHCP and td-netd resolve/reach, then two requests' 30s resolve, 60s connect \
                 and two 10s low-speed bounds in git-remote-https, then td-curl's 60s -m",
            ),
            (
                svc_timeouts::BOOTSUCCESS,
                // The loop is clamped to this many iterations; budget a slow one each.
                (BOOT_SUCCESS_RETRY_MAX_SECS as u32)
                    .saturating_mul(BOOT_SUCCESS_ITERATION_BUDGET_SECS),
                "clamped iterations of nine exec-primary probe blocks, three td-boot updates and \
                 a rollback",
            ),
            (
                svc_timeouts::BOOTFAIL,
                BOOT_FAIL_PARK_WAIT_SECS as u32,
                "clamped iterations of a grep and a 1s sleep",
            ),
            (
                svc_timeouts::APPLICATION_PLACE,
                5,
                "one control-channel request, a line in and a report out",
            ),
            (
                svc_timeouts::APPLICATION_EVIDENCE,
                APPLICATION_SETTLE_SECS.saturating_add(5),
                "the settle sleep, then one cgroup read through td-jail's probe",
            ),
        ];
        for (value, worst, why) in floors {
            let floor = worst.saturating_mul(HEADROOM);
            assert!(
                value >= floor,
                "a {value}s bound leaves no headroom over the {worst}s this job can take \
                 ({why}); a backstop must clear its worst case {HEADROOM}x, or it TERMs a \
                 healthy job on a slow boot and marks the service failed"
            );
            // td-svc's parser rejects anything above MAX_DURATION_SECS, so a value that
            // large never reaches the boot — it reds `td-svc check` and the image build.
            assert!(
                value <= 3600,
                "a {value}s bound exceeds td-svc's MAX_DURATION_SECS and would be \
                 REJECTED by `td-svc check`, failing the image build"
            );
        }
    }

    #[test]
    fn release_source_initialization_is_unprivileged_and_optional() {
        assert_eq!(
            unit_key("release-source", "exec").as_deref(),
            Some("/bin/td-login exec-primary -- /bin/td-update init")
        );
        assert_eq!(
            unit_key("release-source", "type").as_deref(),
            Some("oneshot")
        );
        assert_eq!(
            unit_key("release-source", "cgroup").as_deref(),
            Some("session")
        );
        assert_eq!(
            unit_key("release-source", "requires").as_deref(),
            Some("td-firstboot")
        );
        assert_eq!(
            unit_key("release-source", "after").as_deref(),
            Some("td-firstboot")
        );
        for unit in TD_SVC_UNITS {
            assert!(!unit_key(unit, "requires")
                .unwrap_or_default()
                .split(',')
                .any(|dependency| dependency == "release-source"));
        }
        let steps = recipe().steps.unwrap();
        assert!(steps.iter().any(|step| matches!(step, Step::Symlink { target, link }
            if target == "{in:td-update}/bin/td-update" && link == "{root}/real-root/bin/td-update")));
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::CopyTree { from, dest }
            if from == "{in:td-update}" && dest == "{root}/real-root{in:td-update}")));
    }

    #[test]
    fn the_live_installer_formats_with_the_root_images_own_mkfs() {
        let steps = recipe().steps.unwrap();
        let copied = steps
            .iter()
            .position(|step| {
                matches!(step, Step::CopyTree { from, dest }
                if from == "{in:td-btrfs}/bin"
                    && dest == "{root}/real-root{in:td-btrfs}/bin")
            })
            .unwrap();
        let linked = steps
            .iter()
            .position(|step| {
                matches!(step, Step::Symlink { target, link }
                if target == "{in:td-btrfs}/bin/td-btrfs"
                    && link == "{root}/real-root/bin/mkfs.btrfs")
            })
            .unwrap();
        let packed = steps
            .iter()
            .position(
                |step| matches!(step, Step::PackErofs { root, .. } if root == "{root}/real-root"),
            )
            .unwrap();
        assert!(copied < linked, "the link names a binary not yet copied");
        assert!(linked < packed, "the link must be in the packed root");
        assert_eq!(td_boot_protocol::MKFS_BTRFS, "mkfs.btrfs");
    }

    #[test]
    fn the_live_installer_formats_device_bound_volumes_with_the_root_images_td_luks() {
        let recipe = recipe();
        assert!(recipe
            .native_inputs
            .as_ref()
            .unwrap()
            .iter()
            .any(|input| input == "td-luks"));
        let steps = recipe.steps.unwrap();
        let position = |wanted: &dyn Fn(&Step) -> bool| steps.iter().position(wanted).unwrap();
        let copied = position(&|step| {
            matches!(step, Step::CopyTree { from, dest }
            if from == "{in:td-luks}/bin"
                && dest == "{root}/real-root{in:td-luks}/bin")
        });
        let companion = position(&|step| {
            matches!(step, Step::CopyTree { from, dest }
            if from == "{in:td-luks}/lib/debug"
                && dest == "{root}/real-root{in:td-luks}/lib/debug")
        });
        let linked = position(&|step| {
            matches!(step, Step::Symlink { target, link }
            if target == "{in:td-luks}/bin/td-luks"
                && link == "{root}/real-root/bin/td-luks")
        });
        let packed = position(
            &|step| matches!(step, Step::PackErofs { root, .. } if root == "{root}/real-root"),
        );
        assert!(copied < linked && companion < packed && linked < packed);
        assert_eq!(td_boot_protocol::TD_LUKS, "td-luks");
        // The shape check names the binary, its companion, and both
        // initramfs's copies and links; nothing refuses td-luks in
        // either any longer.
        let check = shape_check(&TEST_ALLOC, &SYSTEM);
        for needle in [
            "\"$root/bin/td-luks\"",
            "{in:td-luks}/bin/td-luks",
            "{in:td-luks}/lib/debug/bin/td-luks.debug",
            "printf '%s\\n' \"$selector_list\" | grep -q -x -F bin/td-luks || { echo 'selector initramfs: bin/td-luks missing",
            "printf '%s\\n' \"$selector_list\" | grep -qE '^td/store/[^/]+/bin/td-luks$' || { echo 'selector initramfs: td-luks store member missing",
            "printf '%s\\n' \"$init_list\" | grep -q -x -F bin/td-luks || { echo 'deployment initramfs: bin/td-luks missing",
            "printf '%s\\n' \"$init_list\" | grep -qE '^td/store/[^/]+/bin/td-luks$' || { echo 'deployment initramfs: td-luks store member missing",
            // The link's target in both, as the root tree's readlink check
            // pins its own.
            "for a in \"$selector\" \"$init\"; do \"$tu\" cpio -tv < \"$a\" 2>/dev/null \
             | grep -q -x -F 'bin/td-luks -> {in:td-luks}/bin/td-luks' \
             || { echo \"initramfs $a: /bin/td-luks must link the static td-luks",
            "root tree: td-luks lacks its debug companion",
        ] {
            assert!(check.contains(needle), "{needle}");
        }
        assert!(!check.contains("must stay out"));
        // D6: both initramfs pack the static binary at /bin, bound at build
        // time as D7 binds mkfs.btrfs; only the binary, its debug companion
        // staying in the real root.
        for (name, phase) in [
            ("selector-init", Phase::Selector),
            ("init", Phase::Deployment),
        ] {
            let spec = build_initramfs_spec(name, phase);
            for entry in [
                "dir {in:td-luks} 0755 0 0",
                "dir {in:td-luks}/bin 0755 0 0",
                "file {in:td-luks}/bin/td-luks \
                 {in:td-luks}/bin/td-luks 0755 0 0",
                "slink /bin/td-luks {in:td-luks}/bin/td-luks 0777 0 0",
            ] {
                assert!(spec.lines().any(|line| line == entry), "{name}: {entry}");
            }
            assert!(!spec.contains("td-luks}/lib/debug"), "{name}");
            assert!(initramfs_bin_names(phase)
                .iter()
                .any(|bin| bin == td_boot_protocol::TD_LUKS));
        }
    }

    #[test]
    fn the_live_installer_and_its_selector_template_are_in_the_root_image() {
        let recipe = recipe();
        assert!(recipe
            .native_inputs
            .as_ref()
            .unwrap()
            .iter()
            .any(|input| input == "td-install"));
        let steps = recipe.steps.unwrap();
        assert!(steps.iter().any(|step| matches!(step, Step::Symlink { target, link }
            if target == "{in:td-install}/bin/td-install" && link == "{root}/real-root/bin/td-install")));
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::CopyTree { from, dest }
            if from == "{in:td-install}" && dest == "{root}/real-root{in:td-install}")));
        // The template is the stock selector, copied into the real root before
        // it is packed, at the path the protocol names.
        let dir = format!("{{root}}/real-root/{}", selector_template_dir());
        assert_eq!(
            format!("{dir}/selector-initramfs.cpio"),
            format!(
                "{{root}}/real-root/{}",
                td_boot_protocol::SELECTOR_TEMPLATE_PATH
            )
        );
        let copied = steps
            .iter()
            .position(|step| {
                matches!(step, Step::CopyFiles { files, dest }
                if files == &["{root}/selector-initramfs.cpio"] && dest == &dir)
            })
            .unwrap();
        let packed = steps
            .iter()
            .position(
                |step| matches!(step, Step::PackErofs { root, .. } if root == "{root}/real-root"),
            )
            .unwrap();
        assert!(copied < packed);
        let made = steps
            .iter()
            .position(|step| matches!(step, Step::MkDir { path } if path == &dir))
            .unwrap();
        assert!(made < copied);
        // Before the profiler indexes the real root, so td-install's ELF and
        // debug companion are covered as td-update's are.
        let indexed = steps
            .iter()
            .position(|step| {
                matches!(step, Step::Run { argv, .. }
                    if argv.iter().any(|arg| arg == "{root}/real-root/etc/td-profiler-objects.tsv"))
            })
            .unwrap();
        for installed in [
            steps
                .iter()
                .position(|step| matches!(step, Step::CopyTree { from, .. } if from == "{in:td-install}")),
            steps.iter().position(
                |step| matches!(step, Step::Symlink { link, .. } if link == "{root}/real-root/bin/td-install"),
            ),
        ] {
            assert!(installed.unwrap() < indexed && indexed < packed);
        }
    }

    /// A live session opens the wizard alone (td-install/INSTALLER.md "Live
    /// startup"): exactly the stock session's window units and their
    /// evidence name the live medium, or for the applications the on-demand
    /// path a live boot also has, in unless-exists=, which td-svc settles
    /// ready unstarted, so what requires the terminal still runs. The path
    /// is where the live initramfs moves the medium and td-authd serves it.
    #[test]
    fn a_live_session_skips_every_window_but_the_wizards() {
        let mut skipped: Vec<String> = parse_td_svc_conf()
            .into_iter()
            .filter_map(|(name, keys)| {
                let paths: Vec<&String> = keys
                    .iter()
                    .filter(|(key, _)| key == "unless-exists")
                    .map(|(_, value)| value)
                    .collect();
                match paths.as_slice() {
                    [] => None,
                    // Started at boot only where the oracles ask; the init
                    // creates this path on a live boot too.
                    [path]
                        if path.as_str() == APPLICATIONS_ON_DEMAND
                            && matches!(
                                name.as_str(),
                                "terminal"
                                    | "firefox"
                                    | "firefox-fetch"
                                    | "software-evidence"
                                    | "grant-request"
                                    | "grant-evidence"
                                    | "sandbox-evidence"
                                    | "agent-workspace-evidence"
                                    | "applications-workspace"
                                    | "mail"
                                    | "news"
                                    | "web"
                                    | "web-link-evidence"
                                    | "pdf"
                                    | "pdf-open-evidence"
                                    | "shell-workspace"
                            ) =>
                    {
                        Some(name)
                    }
                    [path] => {
                        assert_eq!(path.as_str(), LIVE_MEDIUM, "{name}");
                        Some(name)
                    }
                    _ => panic!("{name}: more than one unless-exists="),
                }
            })
            .collect();
        skipped.sort();
        let mut expected = vec![
            "applications-workspace",
            "firefox",
            "firefox-fetch",
            "firefox-evidence",
            "mail",
            "mail-evidence",
            // The installer's own medium is USB: a live boot mounts no media.
            "media",
            "media-watch",
            "news",
            "news-evidence",
            "placement-evidence",
            "shell-workspace",
            "software-evidence",
            "grant-request",
            "grant-evidence",
            "sandbox-evidence",
            "agent-workspace-evidence",
            "terminal",
            "web",
            "web-evidence",
            "web-link-evidence",
            "pdf",
            "pdf-evidence",
            "pdf-open-evidence",
        ];
        expected.sort();
        assert_eq!(skipped, expected);
        // The firefox unit's readiness no longer special-cases a live boot.
        assert!(!unit_key("firefox", "ready")
            .unwrap()
            .contains(td_boot_protocol::LIVE_CMDLINE_TOKEN));
        let init = build_deployment_init(&SYSTEM);
        assert!(init.contains(&format!(
            "/bin/mount -o move /media /sysroot{LIVE_MEDIUM}\n"
        )));
        assert!(include_str!("../../../td-authd/src/disk_install.rs")
            .contains(&format!("\"{LIVE_MEDIUM}\",")));
    }

    /// The wizard is in the image and starts only on a live boot, under its
    /// own identity on the compositor's socket, as the session's one window;
    /// its evidence needs both tokens and names its window alone on the
    /// first workspace, focused, and td-authd's intake bound.
    #[test]
    fn the_installer_wizard_starts_only_on_a_live_boot() {
        let recipe = recipe();
        assert!(recipe
            .native_inputs
            .as_ref()
            .unwrap()
            .iter()
            .any(|input| input == "td-setup"));
        let steps = recipe.steps.unwrap();
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::Symlink { target, link }
            if target == "{in:td-setup}/bin/td-setup" && link == "{root}/real-root/bin/td-setup")));
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::CopyTree { from, dest }
            if from == "{in:td-setup}" && dest == "{root}/real-root{in:td-setup}")));
        let gate =
            |token: &str| format!("case \" $(/bin/cat /proc/cmdline) \" in *\" {token} \"*)");
        let live = gate(td_boot_protocol::LIVE_CMDLINE_TOKEN);
        // Nothing else opens a window on a live boot (the next test), so the
        // wizard starts once the compositor serves, on the first workspace.
        assert_eq!(
            unit_key("setup", "exec").unwrap(),
            format!(
                "/bin/sh -c '{live} exec /bin/td-login exec-service-as {INSTALLER_USER} -- \
                 /bin/env -u HOME WAYLAND_DISPLAY={WAYLAND_SOCKET} /bin/td-setup;; \
                 *) exit 0;; esac'"
            )
        );
        assert!(!unit_key("setup", "exec").unwrap().contains("workspace"));
        // The wizard's identity is the one the compositor admits to the
        // display beside the human and the one td-authd's setup intake admits
        // alone; td-login gives it no session cgroup.
        let installer = SYSTEM
            .users
            .iter()
            .find(|user| user.name == INSTALLER_USER)
            .unwrap();
        assert_eq!(
            (installer.uid, installer.gid),
            (INSTALLER_UID, INSTALLER_UID)
        );
        assert!(installer.service_only && !installer.passwordless);
        assert_eq!(installer.shell, "/bin/false");
        assert!(installer.groups.is_empty());
        assert!(SYSTEM
            .users
            .iter()
            .all(|user| user.name == INSTALLER_USER || user.uid != INSTALLER_UID));
        assert!(
            include_str!("../../../td-compositor/src/session.rs").contains(&format!(
                "pub(crate) const INSTALLER_UID: u32 = {INSTALLER_UID};"
            ))
        );
        assert!(include_str!("../../../td-authd/src/disk_install.rs")
            .contains(&format!("const INSTALLER_UID: u32 = {INSTALLER_UID};")));
        assert_eq!(
            unit_key("setup", "ready-timeout").as_deref(),
            Some(SETUP_READY_TIMEOUT_SECS.to_string().as_str())
        );
        let ready = unit_key("setup", "ready").unwrap();
        assert!(ready.starts_with(&format!("/bin/sh -c '{live} :;; *) exit 0;; esac; ")));
        assert!(ready.contains(&format!("{WINDOW_RECORD}{SETUP_APP_ID} title=")));
        for (key, value) in [
            ("type", "daemon"),
            ("cgroup", "service"),
            ("restart", "never"),
            ("after", "wayland,firefox-tls-setup"),
            ("requires", "wayland"),
        ] {
            assert_eq!(unit_key("setup", key).as_deref(), Some(value), "{key}");
        }
        let evidence = unit_key("setup-evidence", "exec").unwrap();
        assert!(evidence.starts_with(&format!(
            "/bin/sh -c '{} :;; *) exit 0;; esac; {live} :;; *) exit 0;; esac; ",
            gate(AUTOTEST_CMDLINE_TOKEN)
        )));
        for part in [
            "/bin/echo \"$layout\" | /bin/grep -qxF \"workspace active=1 occupied=1\" \
             || exit 1; /bin/td-util test \"$(/bin/echo \"$layout\" | /bin/grep -c \
             \"^window \")\" -eq 1 || exit 1; "
                .to_string(),
            format!(
                "/bin/td-util test \"$(/bin/echo \"$layout\" | /bin/grep -c \
                 \"{WINDOW_RECORD}{SETUP_APP_ID} title=\")\" -eq 1 || exit 1; "
            ),
            format!(
                "window=$(/bin/echo \"$layout\" | /bin/grep \
                 \"{FOCUSED_WINDOW_RECORD}{SETUP_APP_ID} title=\") || exit 1; "
            ),
            format!(
                "width=${{window#* width=}}; width=${{width%% *}}; \
                 height=${{window#* height=}}; height=${{height%% *}}; \
                 /bin/td-util test \"$width\" -ge {SETUP_MIN_WIDTH} && \
                 /bin/td-util test \"$height\" -ge {SETUP_MIN_HEIGHT} && "
            ),
            format!("/bin/td-util test -e {SETUP_INTAKE_SOCKET}"),
            format!("/bin/echo {TD_SETUP_LIVE_MARKER}'"),
        ] {
            assert!(evidence.contains(&part), "{part}");
        }
        assert_eq!(
            unit_key("setup-evidence", "requires").as_deref(),
            Some("setup")
        );
        // Exact console lines: after TLS setup's unframed failure text.
        assert_eq!(unit_after("setup-evidence"), ["setup", "firefox-tls-setup"]);
        // The names are the ones their owners use.
        assert!(include_str!("../../../td-authd/src/disk_install.rs")
            .contains(&format!("const SOCKET: &str = \"{SETUP_INTAKE_SOCKET}\";")));
        assert!(include_str!("../../../td-setup/src/window.rs")
            .contains(&format!("set_app_id(\"{SETUP_APP_ID}\")")));
        assert!(
            include_str!("../../../td-setup/src/service.rs").contains(&format!(
                "pub const SOCKET: &str = \"{SETUP_INTAKE_SOCKET}\";"
            ))
        );
        // Its boot evidence answers the oracle's token on the console: the
        // unit keeps no log of its own.
        let evidence = include_str!("../../../td-setup/src/evidence.rs");
        assert!(evidence.contains(&format!(
            "pub const PROOF_CMDLINE_TOKEN: &str = \"{}\";",
            crate::shared::SETUP_INPUT_CMDLINE_TOKEN
        )));
        assert!(evidence.contains(&format!(
            "pub const SHOWN_PREFIX: &str = \"{}\";",
            crate::shared::TD_SETUP_SHOWN_PREFIX
        )));
        assert_eq!(unit_key("setup", "log"), None);
        // Nor does the autotest greeter reboot the live session under it.
        let profile = build_profile(&SYSTEM);
        let park = format!(
            "case \" $(/bin/td-util cat /proc/cmdline) \" in *\" {} \"*) \
             while :; do /bin/td-util sleep 300; done;; esac\n",
            crate::shared::SETUP_INPUT_CMDLINE_TOKEN
        );
        let parked = profile.find(&park).unwrap();
        assert!(parked > profile.find(GREETER_MARKER).unwrap());
        assert!(parked < profile.find(AUTOTEST_CMDLINE_TOKEN).unwrap());
        let pages = include_str!("../../../td-setup/src/lib.rs");
        assert!(pages.contains(&format!(
            "pub(crate) const MIN_PAGE_WIDTH: usize = {SETUP_MIN_WIDTH};"
        )));
        assert!(pages.contains(&format!(
            "pub(crate) const MIN_PAGE_HEIGHT: usize = {SETUP_MIN_HEIGHT};"
        )));
    }

    #[test]
    fn default_sandbox_is_seeded_as_primary_on_live_and_installed_boots() {
        assert_eq!(
            unit_key("sandbox-default", "exec").as_deref(),
            Some("/bin/td-login exec-primary -- /bin/td-sandbox init-default")
        );
        assert_eq!(
            unit_key("sandbox-default", "type").as_deref(),
            Some("oneshot")
        );
        assert_eq!(
            unit_key("sandbox-default", "cgroup").as_deref(),
            Some("session")
        );
        assert_eq!(
            unit_key("sandbox-default", "requires").as_deref(),
            Some("td-firstboot")
        );
        assert_eq!(unit_key("sandbox-default", "unless-exists"), None);
        assert!(ordered_before("td-firstboot", "sandbox-default"));
        // It creates the default sandbox through root's workspace intake.
        assert!(ordered_before("workspace-intake", "sandbox-default"));
        assert_eq!(
            unit_key("sandbox-default", "timeout"),
            Some(svc_timeouts::SANDBOX_DEFAULT.to_string())
        );
        // Its wait for the intake, one imported profile's allocation and
        // grant, the default's allocation and grant.
        assert!(10 + (30 + 3) + (30 + 3) + 5 <= svc_timeouts::SANDBOX_DEFAULT);
        assert!(ordered_before("sandbox-default", "wayland"));
        assert_eq!(unit_key("wayland", "requires").as_deref(), Some("seat"));
    }

    /// The sandbox account oracle: as the human, td-sandbox creates a
    /// sandbox through root's intake, grants it a directory writable with
    /// its network off and runs a command in it as the sandbox's account;
    /// root then checks the view's owner on disk and the grant table's
    /// rows, and after the delete that no row is left while the ledger row
    /// stays. It runs on an oracle's boot only, off the Firefox path.
    #[test]
    fn the_sandbox_oracle_runs_as_the_sandboxs_account_through_the_intake() {
        let exec = unit_key("sandbox-evidence", "exec").unwrap_or_default();
        assert!(exec.starts_with(&format!(
            "/bin/sh -c 'case \" $(/bin/cat /proc/cmdline) \" in *\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac;"
        )));
        assert!(!exec.contains("/dev/null"));
        let human = "/bin/td-login exec-primary -- /bin/td-sandbox";
        for step in [
            "delete oracle 2>&1);",
            "create oracle 2>&1) ||",
            r#"share oracle "$real" --write 2>&1) ||"#,
            "network oracle off 2>&1) ||",
            r#"run oracle -- /bin/sh -c ""#,
            "create oracle 2>&1); then",
            "adopt oracle 2>&1) ||",
            r#"home oracle "$canon" ||"#,
            "home oracle private ||",
            r#"run oracle -- /bin/cat "/var/lib/td/workloads/$uid/.td-sandbox-oracle-private""#,
            "network oracle host 2>&1) ||",
            r#"run default -- /bin/sh -c ""#,
        ] {
            assert!(exec.contains(&format!("{human} {step}")), "{step}");
        }
        // Every td-sandbox step runs as the human; root itself only reads.
        assert_eq!(
            exec.matches("/bin/td-sandbox ").count(),
            exec.matches(&format!("{human} ")).count()
        );
        // Inside: a sandbox account's uid, a script written and run in the
        // granted directory, a world-readable file of the home it was not
        // granted unread, no external interface or route, and its own home filled,
        // a directory of it mode 000.
        for inside in [
            r#"done </proc/self/status; [ \"\$u\" -ge 98304 ] && [ \"\$u\" -le 131071 ] ||"#,
            r#"> \"$real/probe\" && /bin/chmod 0755 \"$real/probe\" && r=\$(\"$real/probe\")"#,
            r#"/bin/chmod 0644 "$home/sandbox-oracle-public" || exit 1;"#,
            r#"if /bin/cat \"$public\"; then"#,
            // The proof: the human's home, 0700 and the human's on disk,
            // lists exactly the grant, which only the jail's view of it
            // can; bare, it would refuse the sandbox's uid.
            r#"canon=$(/bin/td-login exec-primary -- /bin/readlink -f "$home") || exit 1;"#,
            r#"l=\$(/bin/ls -A \"$canon\") && [ \"\$l\" = sandbox-oracle ] ||"#,
            r#"[ \"\$TMPDIR\" = /tmp ] && /bin/td-util printf first > /tmp/td-scratch-probe"#,
            r#"/bin/td-util printf second > /var/tmp/td-scratch-probe || exit 1"#,
            r#"[ \"\$(/bin/cat /tmp/td-scratch-probe)\" = first ] && [ \"\$(/bin/cat /var/tmp/td-scratch-probe)\" = second ] || exit 1"#,
            r#"/bin/td-agent workspace-probe offline-network || exit 1"#,
            r#"/bin/mkdir -p \"\$HOME/a/b\" && /bin/td-util printf x > \"\$HOME/a/b/f\" && /bin/chmod 000 \"\$HOME/a\""#,
            r#"echo sandbox-inside-ok" 2>&1)"#,
            // Host mode needs an external link; the inert SIT placeholder cannot prove it.
            r#"/bin/td-agent workspace-probe host-network || exit 1"#,
            r#"echo sandbox-host-ok" 2>&1)"#,
            // The seeded default writes and runs in ~/sandbox.
            r#"> \"$seeded/sandbox-oracle-probe\" && /bin/chmod 0755 \"$seeded/sandbox-oracle-probe\""#,
            r#"echo sandbox-default-ok" 2>&1)"#,
        ] {
            assert!(exec.contains(inside), "{inside}");
        }
        // A lost record: the create over the held sandbox is refused, its
        // home kept, and adopt records it.
        let lost = exec
            .find(r#"/bin/rm -rf "$home/.local/share/td-sandbox/.profiles/oracle""#)
            .unwrap_or(usize::MAX);
        let refused = exec.find("create oracle 2>&1); then").unwrap_or_default();
        assert!(lost < refused);
        assert!(exec.contains(r#"case "$said" in *"td-sandbox adopt oracle"*) :;;"#));
        assert!(exec.contains(r#"[ -e "/var/lib/td/workloads/$uid/a" ] ||"#));
        assert!(exec.contains(r#"case "$ran" in *sandbox-inside-ok*) :;;"#));
        assert!(exec.contains(r#"case "$owner" in *" 1000 1000 "*) :;;"#));
        assert!(exec.contains(
            r#"/bin/rg -q "^sandbox\toracle\tdirectory\trw\tsandbox-oracle$" /var/lib/td/grants.tsv && /bin/rg -q "^sandbox\toracle\tnetwork\thost$" /var/lib/td/grants.tsv ||"#
        ));
        // After the last delete: no row of the sandbox, its ledger row kept.
        let deleted = exec
            .rfind(&format!("{human} delete oracle 2>&1) ||"))
            .unwrap_or_default();
        assert!(deleted > exec.find("network oracle host").unwrap_or(usize::MAX));
        let after = exec.get(deleted..).unwrap_or_default();
        assert!(after.contains(
            r#"if left=$(/bin/rg "^sandbox\toracle\t" /var/lib/td/grants.tsv 2>&1); then"#
        ));
        assert!(
            after.contains(r#"/bin/rg -q "^sandbox\toracle\t$uid$" /var/lib/td/accounts.tsv ||"#)
        );
        // The deleted home holds root's mark alone.
        assert!(after.contains(r#"left=$(/bin/ls -A "/var/lib/td/workloads/$uid" 2>&1);"#));
        assert!(after.contains(r#"[ "$left" = .td-deleted ] ||"#));
        assert!(exec.ends_with(&format!(
            "/bin/echo {TD_SANDBOX_ACCOUNT_MARKER} && /bin/touch {SANDBOX_COMPLETION_PATH}'"
        )));
        assert_eq!(exec.matches("/bin/echo ").count(), 1);
        assert!(td_engine::workload_grants::validate_path(b"sandbox-oracle").is_ok());
        // An oracle's boot only, as the grant oracle's units, and off the
        // Firefox path: nothing waits for it.
        assert_eq!(
            unit_key("sandbox-evidence", "unless-exists").as_deref(),
            Some(APPLICATIONS_ON_DEMAND)
        );
        assert_eq!(unit_after("sandbox-evidence"), ["agent-workspace-evidence"]);
        for unit in TD_SVC_UNITS {
            assert!(
                !unit_after(unit).contains(&"sandbox-evidence".to_string()),
                "{unit}"
            );
        }
        assert_eq!(
            unit_key("sandbox-evidence", "timeout"),
            Some(svc_timeouts::SANDBOX_EVIDENCE.to_string())
        );
        // Six account preparations or allocations at 30 seconds (the first
        // delete's, the create's, the three runs', the last delete's), five
        // grant-table changes at 3 (two clears, the share and two network
        // changes), three jails started and run, and two homes emptied as
        // the account.
        assert!(30 * 6 + 3 * 5 + 60 * 3 + 20 * 2 <= svc_timeouts::SANDBOX_EVIDENCE);
        assert!(TD_SVC_UNITS.contains(&"sandbox-evidence"));
    }

    #[test]
    fn the_agent_workspace_oracle_uses_the_real_human_launch_and_no_model() {
        assert_eq!(
            unit_key("agent-workspace-evidence", "exec").as_deref(),
            Some("/bin/td-login exec-primary -- /bin/td-agent workspace-oracle")
        );
        assert_eq!(
            unit_key("agent-workspace-evidence", "cgroup").as_deref(),
            Some("session")
        );
        assert_eq!(
            unit_after("agent-workspace-evidence"),
            ["sandbox-default", "grant-evidence"]
        );
        assert_eq!(
            unit_key("agent-workspace-evidence", "unless-exists").as_deref(),
            Some(APPLICATIONS_ON_DEMAND)
        );
        assert!(TD_SVC_UNITS.contains(&"agent-workspace-evidence"));
    }

    /// Root's workspace intake runs as root after firstboot seeds the
    /// ledger, on every boot, and launches through td-login, so its leader
    /// keeps its own leaf and declares no limits.
    #[test]
    fn the_workspace_intake_is_roots_daemon_after_firstboot() {
        assert_eq!(
            unit_key("workspace-intake", "exec").as_deref(),
            Some("/bin/td-authd workspace-serve")
        );
        assert_eq!(
            unit_key("workspace-intake", "type").as_deref(),
            Some("daemon")
        );
        assert_eq!(
            unit_key("workspace-intake", "requires").as_deref(),
            Some("td-firstboot")
        );
        assert_eq!(unit_key("workspace-intake", "cgroup"), None);
        assert_eq!(unit_key("workspace-intake", "memory-max"), None);
        assert_eq!(unit_key("workspace-intake", "pids-max"), None);
        assert_eq!(unit_key("workspace-intake", "unless-exists"), None);
        assert_eq!(
            unit_key("workspace-intake", "restart").as_deref(),
            Some("on-failure")
        );
        assert!(ordered_before("td-firstboot", "workspace-intake"));
        assert!(!unit_after("bootsuccess").contains(&"workspace-intake".to_owned()));
    }

    #[test]
    fn vm_guest_helper_runs_without_root_in_the_standard_image() {
        assert_eq!(
            unit_key("vm-guest", "exec").as_deref(),
            Some("/bin/td-login exec-primary -- /bin/td-vm-guest serve")
        );
        assert_eq!(
            unit_key("vm-power", "exec").as_deref(),
            Some("/bin/td-vm-guest power-serve")
        );
        assert_eq!(unit_key("vm-power", "requires").as_deref(), Some("seat"));
        assert_eq!(unit_key("vm-power", "restart").as_deref(), Some("always"));
        assert!(ordered_before("seat", "vm-power"));
        assert_eq!(unit_key("vm-guest", "cgroup").as_deref(), Some("session"));
        assert_eq!(
            unit_key("vm-guest", "requires").as_deref(),
            Some("seat,td-firstboot")
        );
        assert_eq!(unit_key("vm-guest", "restart").as_deref(), Some("always"));
        assert!(ordered_before("seat", "vm-guest"));
        assert!(ordered_before("netup", "vm-guest"));
        let steps = recipe().steps.unwrap();
        assert!(steps.iter().any(|step| matches!(step, Step::Symlink { target, link }
            if target == "{in:td-vm-guest}/bin/td-vm-guest" && link == "{root}/real-root/bin/td-vm-guest")));
        assert!(steps.iter().any(|step| matches!(step, Step::Symlink { target, link }
            if target == "{in:td-vm-guest}/bin/td-vm-ssh" && link == "{root}/real-root/bin/td-vm-ssh")));
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::CopyTree { from, dest }
            if from == "{in:td-vm-guest}" && dest == "{root}/real-root{in:td-vm-guest}")));
    }

    /// The COMPLETE `after=` edge set, pinned.
    ///
    /// This is the guard that actually protects the boot order, and it exists because
    /// the obvious check does not work: td-svc breaks ties in DECLARATION order, so
    /// deleting `after=td-firstboot` from rootcheck leaves the resolved plan
    /// byte-identical. Verified by doing exactly that — `td-svc check` still printed
    /// the same eight lines and exited 0. Only the declared edges distinguish an
    /// ordering that is guaranteed from one that is currently lucky, so they are
    /// pinned exactly: a deletion reds here, and so does an addition nobody reviewed.
    ///
    /// `hostname -> td-firstboot` is here for a second reason: td-svc starts every unit
    /// whose edges are settled in one pass, so an edge omitted because "nothing reads
    /// across them" buys CONCURRENCY that init's serial sysinit never had.
    #[test]
    fn ethernet_watch_survives_boot_dhcp_failure_without_gating_the_desktop() {
        assert_eq!(
            unit_key("network", "exec").as_deref(),
            Some(format!("/bin/td-netd watch --wifi-owner {UI_UID}").as_str())
        );
        assert_eq!(unit_key("network", "type").as_deref(), Some("daemon"));
        assert_eq!(unit_key("network", "after").as_deref(), Some("netup"));
        assert_eq!(unit_key("network", "requires"), None);
        assert_eq!(unit_key("network", "ready"), None);
        assert_eq!(unit_key("network", "restart").as_deref(), Some("always"));
        assert_eq!(
            unit_key("network", "log").as_deref(),
            Some("/var/log/svc/network.log")
        );
        assert!(!unit_after("bootsuccess").contains(&"network".to_owned()));
    }

    #[test]
    fn the_declared_edges_are_exactly_these() {
        let sysinit = ["hostname", "td-firstboot", "rootcheck", "netup"];
        let expected: Vec<(&str, Vec<&str>)> = vec![
            ("hostname", vec![]),
            ("td-firstboot", vec!["hostname"]),
            ("rootcheck", vec!["td-firstboot"]),
            ("seat", vec!["rootcheck"]),
            ("seat-watch", vec!["seat"]),
            ("vm-guest", vec!["seat", "netup"]),
            ("vm-power", vec!["seat"]),
            ("audio", vec!["seat"]),
            ("netup", vec!["rootcheck"]),
            ("network", vec!["netup"]),
            ("busd", vec!["seat"]),
            ("fetchd", vec!["seat", "netup"]),
            ("egressd", vec!["seat", "netup"]),
            ("fetch-evidence", vec!["fetchd", "firefox-tls-setup"]),
            ("portal-files", vec!["td-firstboot"]),
            ("firefox-handoff", vec!["td-firstboot"]),
            ("portal", vec!["busd", "portal-files", "firefox-handoff"]),
            ("portal-evidence", vec!["portal", "firefox-tls-setup"]),
            ("wayland", vec!["seat", "sandbox-default"]),
            ("sandbox-default", vec!["td-firstboot", "workspace-intake"]),
            ("workspace-intake", vec!["td-firstboot"]),
            (
                "agent-workspace-evidence",
                vec!["sandbox-default", "grant-evidence"],
            ),
            ("sandbox-evidence", vec!["agent-workspace-evidence"]),
            ("terminal", vec!["wayland"]),
            ("media", vec!["td-firstboot"]),
            ("media-watch", vec!["wayland", "media"]),
            ("applications-workspace", vec!["terminal"]),
            (
                "mail",
                vec![
                    "busd",
                    "portal",
                    "mail-fetch",
                    "applications-workspace",
                    "firefox-tls-setup",
                ],
            ),
            ("mail-evidence", vec!["mail", "firefox-tls-setup"]),
            ("news", vec!["busd", "news-fetch", "applications-workspace"]),
            ("news-evidence", vec!["news", "firefox-tls-setup"]),
            ("mail-fetch", vec!["td-firstboot", "netup"]),
            ("news-fetch", vec!["td-firstboot", "netup"]),
            ("web-fetch", vec!["td-firstboot", "netup"]),
            ("web", vec!["busd", "web-fetch", "applications-workspace"]),
            ("web-evidence", vec!["web", "firefox-tls-setup"]),
            (
                "web-link-evidence",
                vec!["web-evidence", "portal", "firefox-tls-setup"],
            ),
            (
                "pdf",
                vec!["busd", "firefox-handoff", "applications-workspace"],
            ),
            ("pdf-evidence", vec!["pdf", "firefox-tls-setup"]),
            (
                "pdf-open-evidence",
                vec!["pdf-evidence", "portal", "firefox-tls-setup"],
            ),
            ("shell-workspace", vec!["mail", "news", "web", "pdf"]),
            (
                "placement-evidence",
                vec!["shell-workspace", "firefox-tls-setup"],
            ),
            ("firefox-tls-setup", vec!["seat"]),
            ("firefox-tls-origin", vec!["firefox-tls-setup"]),
            ("firefox-autotest", vec!["seat", "td-firstboot"]),
            (
                "firefox",
                vec![
                    "audio",
                    "busd",
                    "portal",
                    "wayland",
                    "firefox-handoff",
                    "firefox-autotest",
                    "firefox-tls-origin",
                    "placement-evidence",
                    "firefox-fetch",
                    "software-evidence",
                    "grant-request",
                ],
            ),
            ("firefox-fetch", vec!["td-firstboot", "netup"]),
            (
                "software-evidence",
                vec!["firefox-fetch", "wayland", "firefox-tls-setup"],
            ),
            ("grant-request", vec!["software-evidence", "wayland"]),
            ("grant-evidence", vec!["firefox"]),
            ("firefox-evidence", vec!["firefox", "netup"]),
            (
                "terminal-authority-evidence",
                vec!["firefox-evidence", "placement-evidence"],
            ),
            ("firefox-input", vec!["terminal-authority-evidence"]),
            ("firefox-soak", vec!["firefox-input"]),
            (
                "bootsuccess",
                sysinit
                    .iter()
                    .copied()
                    .chain([
                        "busd",
                        "wayland",
                        "terminal",
                        "seat-access-evidence",
                        "profiler-evidence",
                        "sshd",
                        "zram",
                    ])
                    .collect(),
            ),
            ("bootfail", sysinit.to_vec()),
            ("td-admin", sysinit.to_vec()),
            ("sshd", sysinit.to_vec()),
            ("greeter", sysinit.to_vec()),
        ];
        for (unit, after) in expected {
            assert_eq!(
                unit_after(unit),
                after.iter().map(|d| d.to_string()).collect::<Vec<_>>(),
                "{unit}'s after= is not what the boot order was reviewed against"
            );
        }
    }

    /// The image ships exactly THREE applications that hold a bus name, Firefox,
    /// web and pdf, each with its oracle. This is a review tripwire on a fourth
    /// packaged bus-policy surface, not a proof that the bus has three peers.
    ///
    /// td-jail binds `/run/td-bus/1000/bus` into every jail because the broker is
    /// the policy boundary. Well-known names, match rules, per-caller filtering
    /// and per-instance admission have landed, a jailed caller is told no
    /// host pid, and the descriptor budget is charged per admission key. web's
    /// link intake lifted the count to two and brought web-link-evidence, the
    /// portal's call to the second holder beside Firefox's; td-pdf-view's
    /// document intake lifted it to three and brought pdf-open-evidence, the
    /// portal's call to the third once the open-with card is picked; a message one
    /// application's peer routes to another's without the portal is still no
    /// oracle's, so the entry that lifts this count again brings its own. mail
    /// and news ship with no bus policy at all: their one D-Bus client is
    /// td-open's or td-secret's portal call, which the broker admits as a peer
    /// that sees and addresses only the portal and itself, and the two surfaces
    /// it could once reach are now the closed gaps applications/bus.md names.
    ///
    /// Which is NOT what this counts, and the gap is stated here rather than
    /// left for a reader to assume away. A package count does not bound peers:
    /// `td-portal` speaks D-Bus and is not a `ShippedApplication`, and a
    /// second launch under Firefox's own account, which nothing locks out,
    /// can add another peer without changing the package count. The
    /// compositor card itself is activation-only.
    ///
    /// So this is a tripwire on the likeliest next step, put where adding the
    /// entry breaks the build rather than promised in prose a future change
    /// would not have to read. applications/bus.md carries the rest of the
    /// sentence, including what the tripwire does not cover.
    #[test]
    fn the_image_ships_bus_holding_applications_only_with_their_oracles() {
        let bus_holders: Vec<&str> = SHIPPED_APPLICATIONS
            .iter()
            .filter(|application| {
                (application.package_recipe)()
                    .application_permissions
                    .as_ref()
                    .is_some_and(|permissions| permissions.session_bus().next().is_some())
            })
            .map(|application| application.name)
            .collect();
        assert_eq!(
            bus_holders,
            vec![FIREFOX_NAME, TD_WEB_NAME, TD_PDF_NAME],
            "a fourth application holding a bus name would be traffic no boot \
             oracle drives: web's is driven by web-link-evidence, a portal \
             call to the second holder beside Firefox's, and pdf's by \
             pdf-open-evidence, the portal's call to the third once the \
             open-with card is picked. The entry that lifts this count brings \
             its oracle. See applications/bus.md for the limits of this \
             tripwire"
        );
        // Every other shipped application holds no bus name but web's link
        // intake's and pdf's document intake's; the broker would admit it as a
        // peer that sees and addresses only the portal and itself. mail, news,
        // web and pdf are td-owned source builds on the data-only static
        // runtime, each in a td-ui window of its own.
        for application in SHIPPED_APPLICATIONS
            .iter()
            .filter(|application| application.name != FIREFOX_NAME)
        {
            let recipe = (application.package_recipe)();
            let permissions = recipe
                .application_permissions
                .as_ref()
                .expect("a shipped application declares its permissions");
            let names = permissions
                .session_bus()
                .map(|(name, access)| format!("{name}={access:?}"))
                .collect::<Vec<_>>();
            let expected: &[&str] = match application.name {
                TD_WEB_NAME => &["org.td.web.*=Own"],
                TD_PDF_NAME => &["org.td.pdf.*=Own"],
                _ => &[],
            };
            assert_eq!(names, expected, "{}", application.name);
            // They draw in td-ui windows of their own and hold no terminal.
            assert!(
                !permissions.terminal(),
                "{} terminal grant",
                application.name
            );
            assert_eq!(
                application.runtime, "static-runtime",
                "{} is not a source-built static-runtime app",
                application.name
            );
        }
    }

    /// td-pdf-view is started as web is, as its own service account, with no
    /// fetch service: an oracle's boot starts it empty, its evidence asks
    /// td-jail as that account for the standard program, and the open
    /// evidence drives a PDF through the portal and the open-with card.
    #[test]
    fn the_pdf_viewer_is_started_proven_and_handed_a_document() {
        assert_eq!(entry_program(TD_PDF_ENTRY), "td-pdf-view");
        assert_eq!(
            unit_key(TD_PDF_NAME, "exec"),
            Some(format!(
                "/bin/td-authd application-start {UI_UID} {TD_PDF_NAME} direct --"
            ))
        );
        assert_eq!(
            unit_key(TD_PDF_NAME, "ready"),
            Some(format!(
                "/bin/sh -c 'layout=$(/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} layout) && /bin/echo \"$layout\" | /bin/grep -q \"{WINDOW_RECORD}td-pdf-view title=\"'"
            ))
        );
        for (key, value) in [
            ("type", "daemon"),
            ("restart", "never"),
            ("cgroup", "session"),
            ("unless-exists", APPLICATIONS_ON_DEMAND),
            ("requires", "wayland,busd,td-firstboot"),
        ] {
            assert_eq!(unit_key(TD_PDF_NAME, key).as_deref(), Some(value), "{key}");
        }
        // Its handoff view is root's before it launches: the jail refuses a
        // read-only grant whose source is missing.
        assert_eq!(
            unit_after(TD_PDF_NAME),
            vec!["busd", "firefox-handoff", "applications-workspace"]
        );
        let pdf = SHIPPED_APPLICATIONS
            .iter()
            .find(|application| application.name == TD_PDF_NAME)
            .unwrap();
        assert_eq!(pdf.class, Class::Service);
        assert_eq!(
            td_engine::workload_accounts::Ledger::default()
                .seed([])
                .unwrap()
                .uid_of(td_engine::workload_accounts::Kind::Application, TD_PDF_NAME),
            Some(PDF_UID)
        );
        let exec = unit_key("pdf-evidence", "exec").unwrap_or_default();
        assert!(
            exec.contains(&format!(
                "/bin/td-util sleep {APPLICATION_SETTLE_SECS}; /bin/td-login exec-service-as tda{PDF_UID} -- /bin/td-jail --probe-process-token {TD_PDF_NAME} td-pdf-view && /bin/td-login exec-service-as tda{PDF_UID} -- /bin/td-jail --probe-application-filter {TD_PDF_NAME} standard && /bin/echo {TD_PDF_BOOT_MARKER}'"
            )),
            "{exec}"
        );
        assert_eq!(
            unit_after("pdf-evidence"),
            vec![TD_PDF_NAME, "firefox-tls-setup"]
        );
        // The open evidence: only under both tokens; the card read from the
        // compositor's report, settled, td-pdf-view first; the host's line;
        // the window, td-open's answer and the portal's record.
        let exec = unit_key("pdf-open-evidence", "exec").unwrap_or_default();
        for part in [
            format!("*\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac;"),
            format!("*\" {PDF_OPEN_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac;"),
            format!("/bin/td-util printf \"%s\\n\" \"%PDF-1.7\" "),
            format!("\"%%EOF\" > {PDF_OPEN_FILE} "),
            format!("\"$package/files/bin/td-open\" {PDF_OPEN_FILE} > "),
            "/bin/grep -qx \"open-with shown=yes rows=pdf[a-z,]* settled=yes\"".to_string(),
            format!("/bin/echo {TD_PDF_CARD_READY_MARKER};"),
            format!("/bin/grep -q \"{WINDOW_RECORD}td-pdf-view title=td-pdf-open-evidence.pdf \""),
            "wait \"$opener\" ||".to_string(),
            "handler=pdf response=0 outcome=opened".to_string(),
            format!("/bin/echo {TD_PDF_OPENED_MARKER}'"),
        ] {
            assert!(exec.contains(&part), "{part}: {exec}");
        }
        assert!(PDF_OPEN_FILE.ends_with("/td-pdf-open-evidence.pdf"));
        assert_eq!(
            unit_key("pdf-open-evidence", "requires").as_deref(),
            Some("pdf,portal")
        );
        assert_eq!(
            unit_after("pdf-open-evidence"),
            vec!["pdf-evidence", "portal", "firefox-tls-setup"]
        );
        // The card's reads, the window's and the log's, a second apart, with
        // the per-read work's headroom.
        assert!((PDF_CARD_ATTEMPTS + PDF_OPEN_ATTEMPTS * 2) * 2 <= svc_timeouts::PDF_OPEN_EVIDENCE);
    }

    /// The dmabuf probe runs only under both tokens, as root, from the test
    /// volume's path, told the human's identity and the compositor's two
    /// sockets; and the token is the compositor's own word.
    #[test]
    fn dmabuf_evidence_runs_the_probe_only_under_both_tokens() {
        let exec = unit_key("dmabuf-evidence", "exec").unwrap_or_default();
        assert_eq!(
            exec,
            format!(
                "/bin/sh -c 'line=\" $(/bin/cat /proc/cmdline) \"; \
                 case \"$line\" in *\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac; \
                 case \"$line\" in *\" {VGEM_DMABUF_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac; \
                 exec {DMABUF_PROBE_PATH} {UI_UID} {UI_GID} {WAYLAND_SOCKET} {CONTROL_SOCKET}'"
            )
        );
        assert_eq!(DMABUF_PROBE_PATH, "/var/lib/td-test/td-dmabuf-probe");
        assert_eq!(
            unit_key("dmabuf-evidence", "type").as_deref(),
            Some("oneshot")
        );
        assert_eq!(
            unit_key("dmabuf-evidence", "requires").as_deref(),
            Some("wayland")
        );
        assert_eq!(unit_after("dmabuf-evidence"), vec!["wayland"]);
        // Root runs it: no unit key names another account or a cgroup.
        assert_eq!(unit_key("dmabuf-evidence", "cgroup"), None);
        assert!(!exec.contains("td-login"));
        // The compositor reads the same word (its test mode).
        const DMABUF: &str = include_str!("../../../td-compositor/src/dmabuf.rs");
        assert!(DMABUF.contains(&format!(
            "const VGEM_TOKEN: &str = \"{VGEM_DMABUF_CMDLINE_TOKEN}\";"
        )));
        assert!(DMABUF.contains(&format!(
            "const AUTOTEST_TOKEN: &str = \"{AUTOTEST_CMDLINE_TOKEN}\";"
        )));
    }

    /// The document pdf-open-evidence writes is a PDF td-pdf-view opens
    /// without repair: each cross-reference offset names its object, and
    /// `startxref` names the table, counting the newline the unit prints
    /// after each line. No line carries a character the unit's quoting
    /// would expand or end.
    #[test]
    fn the_open_evidence_document_is_a_well_formed_pdf() {
        let text: String = PDF_OPEN_DOCUMENT
            .iter()
            .map(|line| format!("{line}\n"))
            .collect();
        for line in PDF_OPEN_DOCUMENT {
            assert!(!line.contains(['"', '\\', '$', '`', '\'']), "{line}");
        }
        let offset_of = |needle: &str| text.find(needle).unwrap();
        for (number, entry) in ["0000000009", "0000000058", "0000000115", "0000000202"]
            .iter()
            .enumerate()
        {
            let at: usize = entry.parse().unwrap();
            assert!(
                text[at..].starts_with(&format!("{} 0 obj\n", number + 1)),
                "object {}",
                number + 1
            );
            assert!(text.contains(&format!("{entry} 00000 n \n")));
        }
        let table = offset_of("xref\n");
        assert!(text.contains(&format!("startxref\n{table}\n%%EOF\n")));
        let stream = "0 0 1 rg 20 20 160 160 re f";
        assert!(text.contains(&format!(
            "<< /Length {} >>\nstream\n{stream}\n",
            stream.len()
        )));
    }

    /// Every shipped application has a boot oracle unit of its own, named
    /// `<name>-evidence`, and the roster's length is pinned so that adding
    /// an entry is a reviewed change here rather than a silent one.
    #[test]
    fn every_shipped_application_has_a_boot_oracle_unit() {
        assert_eq!(
            SHIPPED_APPLICATIONS.len(),
            5,
            "the roster changed: another application brings its own boot \
             oracle unit, named below, and applications/bus.md says what a \
             package count cannot cover"
        );
        for application in SHIPPED_APPLICATIONS {
            let unit = format!("{}-evidence", application.name);
            assert!(
                TD_SVC_UNITS.contains(&unit.as_str()),
                "{} ships without a boot oracle unit {unit}",
                application.name
            );
            // The unit is a real td-svc entry that runs once per boot: the
            // source-built mail/news/web oracles are oneshots that require
            // their app, the foreign Firefox oracle is a daemon that never
            // restarts. Either way it is a defined unit, not just a name.
            assert!(
                matches!(
                    unit_key(&unit, "type").as_deref(),
                    Some("oneshot") | Some("daemon")
                ),
                "{unit} is not a defined oracle unit"
            );
        }
    }

    /// The broker runs as a service identity in its protected runtime. Its
    /// readiness probe is an actual human-UID EXTERNAL client.
    #[test]
    fn the_session_bus_uses_its_reserved_identity_and_protected_runtime() {
        assert_eq!(SESSION_BUS_SOCKET, format!("{BROKER_RUNTIME}/bus"));
        assert_eq!(
            unit_key("busd", "exec"),
            Some(format!(
                "/bin/td-login exec-service-as {BROKER_USER} -- /bin/td-busd run-session"
            )),
            "the broker must be started by literal argv as its service identity"
        );
        assert_eq!(
            unit_key("busd", "ready"),
            Some(format!(
                "/bin/td-login exec-primary -- /bin/td-busd probe \
                 {SESSION_BUS_SOCKET}"
            )),
            "readiness must be a real client completing the handshake"
        );
        assert_eq!(unit_key("busd", "cgroup").as_deref(), Some("service"));
        let profile = include_str!("../../../td-busd/src/session.rs");
        assert!(profile.contains(&format!(
            "pub(crate) const UID: u32 = {BROKER_RESERVED_UID};"
        )));
        assert!(profile.contains(&format!(
            "pub(crate) const SOCKET: &str = \"{SESSION_BUS_SOCKET}\";"
        )));
        assert!(profile.contains(&format!("pub(crate) const HUMAN_UID: u32 = {UI_UID};")));
        let provisioner = include_str!("../../../td-firstboot/src/principal_store.rs");
        assert!(provisioner.contains(r#"const RUNTIME_NAME: &str = "td-bus";"#));
        assert!(provisioner.contains(r#"Directory::open(Path::new("/run"), 0, 0)?"#));
        assert!(provisioner.contains("runtime_child(&run, RUNTIME_NAME, (0, 0))?"));
        assert!(provisioner.contains("&session.owner.to_string(),"));
        assert!(provisioner.contains("(session.broker, session.broker),"));
        assert_eq!(BROKER_RUNTIME, format!("/run/td-bus/{UI_UID}"));
        assert!(ordered_before("td-firstboot", "busd"));
        assert_eq!(unit_key("busd", "type").as_deref(), Some("daemon"));
        assert_eq!(unit_key("busd", "restart").as_deref(), Some("always"));
        assert_eq!(
            unit_key("busd", "requires").as_deref(),
            Some("seat,td-firstboot"),
            "runtime publication must follow successful identity enrollment"
        );
        assert!(
            ordered_before("busd", "bootsuccess"),
            "/etc/bootsuccess probes the RUNNING broker, so it must be ordered \
             after the unit that starts it"
        );
    }

    #[test]
    fn settings_portal_activation_and_live_probe_are_exact() {
        let probe = format!(
            "/bin/td-login exec-primary -- /bin/td-portal probe \
             --bus {SESSION_BUS_SOCKET} --settings {TD_PORTAL_SETTINGS_PATH}"
        );
        assert_eq!(
            unit_key("portal", "exec"),
            Some(format!(
                "/bin/td-portal supervise --bus {SESSION_BUS_SOCKET} \
                 --settings {TD_PORTAL_SETTINGS_PATH}"
            )),
            "root must retain the broker capability while supervising its direct child"
        );
        assert_eq!(unit_key("portal", "ready"), Some(probe.clone()));
        assert_eq!(
            unit_key("portal", "after").as_deref(),
            Some("busd,portal-files,firefox-handoff")
        );
        assert_eq!(unit_key("portal", "requires").as_deref(), Some("busd"));
        assert_eq!(unit_key("portal", "restart").as_deref(), Some("always"));
        assert_eq!(unit_key("portal", "ready-timeout").as_deref(), Some("30"));
        assert_eq!(
            unit_key("portal", "log").as_deref(),
            Some(PORTAL_SERVICE_LOG)
        );
        assert_eq!(unit_key("portal", "console").as_deref(), Some("yes"));

        assert_eq!(unit_key("portal-evidence", "exec"), Some(probe));
        assert_eq!(
            unit_key("portal-evidence", "after").as_deref(),
            Some("portal,firefox-tls-setup")
        );
        assert_eq!(
            unit_key("portal-evidence", "requires").as_deref(),
            Some("portal")
        );
        assert_eq!(
            unit_key("portal-evidence", "type").as_deref(),
            Some("oneshot")
        );
        assert_eq!(
            unit_key("portal-evidence", "timeout").as_deref(),
            Some("30")
        );
        assert_eq!(
            unit_key("portal-evidence", "log").as_deref(),
            Some("/var/log/svc/td-portal-evidence.log")
        );
        assert_eq!(
            unit_key("portal-evidence", "console").as_deref(),
            Some("yes")
        );
        assert!(ordered_before("portal", "firefox"));
        assert!(
            !unit_key("firefox", "requires")
                .unwrap_or_default()
                .split(',')
                .any(|dependency| dependency == "portal"),
            "Settings availability is application evidence, not deployment health"
        );
    }

    #[test]
    fn missing_application_permissions_refuse_staging_with_a_named_reason() {
        fn without_permissions() -> Recipe {
            Recipe::mesboot("fixture", "1")
        }
        const MISSING: &[ShippedApplication] = &[ShippedApplication {
            name: "fixture",
            package: "fixture",
            package_recipe: without_permissions,
            class: Class::Service,
            runtime: "empty-runtime",
            runtime_recipe: Some(super::super::empty_runtime::recipe),
        }];
        let system = SystemDef {
            applications: MISSING,
            ..SYSTEM
        };
        let why = real_root_steps(&TEST_ALLOC, &system).err().unwrap();
        assert!(why.contains("fixture has no application permissions"));
        let recipe = invalid_system_policy(&system, &why);
        assert!(
            matches!(recipe.steps.as_deref(), Some([Step::Require { paths, exec: false }])
            if paths == &["{out}/invalid-system-application-policy--fixture-has-no-application-permissions"])
        );
    }

    /// Two declarations of one name: the ledger keys an application's
    /// account by its name alone.
    #[test]
    fn invalid_application_identity_prevents_root_staging() {
        const DUPLICATE: &[ShippedApplication] = &[
            ShippedApplication {
                name: "one",
                package: "td-jail-fixture",
                package_recipe: super::super::td_jail_fixture::recipe,
                class: Class::Service,
                runtime: "empty-runtime",
                runtime_recipe: Some(super::super::empty_runtime::recipe),
            },
            ShippedApplication {
                name: "one",
                package: "td-jail-fixture",
                package_recipe: super::super::td_jail_fixture::recipe,
                class: Class::Service,
                runtime: "empty-runtime",
                runtime_recipe: Some(super::super::empty_runtime::recipe),
            },
        ];
        let system = SystemDef {
            applications: DUPLICATE,
            ..SYSTEM
        };
        assert!(build_bus_application_policy(&system).is_err());
        assert!(real_root_steps(&TEST_ALLOC, &system).is_err());
    }

    /// The engine's permission parser and the broker's deployment grammar
    /// are separate copies of applications/packages.md#what-a-package-is's own-grant rule, and the
    /// policy this image derives passes through both.
    #[test]
    fn engine_and_broker_grade_own_grants_alike() {
        use td_engine::permissions::{BusAccess, PermissionPolicy};
        for grant in [
            "org.mozilla.firefox",
            "org.mozilla.firefox.*",
            "org.mpris.MediaPlayer2.firefox.*",
            "org.mozilla.*",
            "org.*",
            "org.freedesktop.*",
            "org.freedesktop.DBus",
            "org.freedesktop.DBus.*",
            "org.freedesktop.DBus.Debug.*",
            "org.freedesktop.portal",
            "org.freedesktop.portal.*",
            "org.freedesktop.portal.Desktop",
            "org.freedesktop.impl.*",
            "org.freedesktop.impl.portal.Access.*",
            "org.mozilla.firefox.**",
            "org.mozilla.*.firefox",
            "org.mozilla.firefox*",
            "org.7zip.App.*",
        ] {
            assert_eq!(
                PermissionPolicy::new()
                    .with_session_bus(grant, BusAccess::Own)
                    .is_ok(),
                bus_application_policy::owned_grant(grant),
                "{grant}"
            );
        }
    }

    /// The image declares each application and its grants and no uid; joined
    /// with the ledger firstboot seeds (the carried rows), each runs as the
    /// human or as its own carried account. No table of the image names an
    /// application account.
    #[test]
    fn broker_policy_is_derived_from_the_deployments_declarations_and_grants() {
        use td_engine::workload_accounts::Ledger;
        let text = build_bus_application_policy(&SYSTEM).unwrap();
        assert!(text.starts_with(&format!("td-bus-applications-v2\t{UI_UID}\n")));
        let declarations = bus_application_policy::Declarations::parse(&text).unwrap();
        let carried = Ledger::default().seed(std::iter::empty()).unwrap();
        let policy = bus_application_policy::Policy::join(declarations, carried);
        assert_eq!(policy.owner(), UI_UID);
        let principals = build_principals(&SYSTEM);
        assert!(!principals.contains("application\t"));
        for table in [build_passwd(&SYSTEM), build_group(&SYSTEM)] {
            for form in ["tda", "tdw"] {
                assert!(!table.contains(form), "{form}: {table}");
            }
        }
        for application in SYSTEM.applications {
            let rule = policy.for_name(application.name).unwrap();
            let account = policy.account(application.name).unwrap();
            assert_eq!(rule.uid, account);
            assert_ne!(rule.uid, UI_UID);
            assert_eq!(rule.application, application.name);
            let permissions = (application.package_recipe)()
                .application_permissions
                .unwrap();
            let owned: Vec<String> = permissions
                .session_bus()
                .filter(|(_, access)| *access == td_engine::permissions::BusAccess::Own)
                .map(|(name, _)| name.into())
                .collect();
            assert_eq!(rule.owned, owned);
        }
        assert_eq!(
            policy.for_name("firefox").unwrap().owned,
            ["org.mozilla.firefox", "org.mozilla.firefox.*"]
        );
        let file = etc_files(&SYSTEM)
            .unwrap()
            .into_iter()
            .find(|(name, _, _)| *name == application_etc_name(BUS_APPLICATION_POLICY))
            .unwrap();
        assert_eq!(file.1, text);
        assert!(!file.2);
        assert!(shape_check(&TEST_ALLOC, &SYSTEM)
            .contains(application_etc_name(BUS_APPLICATION_POLICY)));
        assert!(shape_check(&TEST_ALLOC, &SYSTEM).contains(&format!(
            "$(ls -ld \"$root{BUS_APPLICATION_POLICY}\" | cut -c1-10)\" = -r--r--r--"
        )));
        let mode_step = format!("'{{root}}/real-root{BUS_APPLICATION_POLICY}'");
        assert!(recipe().steps.unwrap().iter().any(|step| match step {
            Step::Run { argv, .. } => argv
                .iter()
                .any(|argument| argument.contains("chmod 0444") && argument.contains(&mode_step)),
            _ => false,
        }));
        let staged = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(staged.iter().any(
            |step| matches!(step, Step::WriteFile { path, content, exec: false }
            if path == &format!("{{root}}/real-root{BUS_APPLICATION_POLICY}") && content == &text)
        ));
    }

    /// The elevation principal table ships as regular immutable `/etc`
    /// content, mode 0444, with exactly the v1 row td-authd's own tests
    /// parse (`elevation::tests::V1`).
    #[test]
    fn the_elevation_table_grants_the_session_owner_the_v1_operations() {
        assert_eq!(ELEVATION_TABLE, "/etc/td-elevation.tsv");
        assert_eq!(
            build_elevation_table(),
            "td-elevation-v1\n1000\tdeploy-rollback\tset-hostname\tdeploy-publish\tmanage-time\tenroll-admin-key\tmanage-volumes\treplace-publisher\tadmin-update\tsignal-processes\n"
        );
        assert!(etc_files(&SYSTEM)
            .unwrap()
            .iter()
            .any(|(name, contents, exec)| *name == "td-elevation.tsv"
                && *contents == build_elevation_table()
                && !exec));
        assert!(shape_check(&TEST_ALLOC, &SYSTEM).contains(
            "[ \"$(ls -ld \"$root/etc/td-elevation.tsv\" | cut -c1-10)\" = -r--r--r-- ]"
        ));
        let mode_step = format!("'{{root}}/real-root{ELEVATION_TABLE}'");
        assert!(recipe().steps.unwrap().iter().any(|step| match step {
            Step::Run { argv, .. } => argv
                .iter()
                .any(|argument| argument.contains("chmod 0444") && argument.contains(&mode_step)),
            _ => false,
        }));
        assert!(real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap().iter().any(
            |step| matches!(step, Step::WriteFile { path, content, exec: false }
            if path == &format!("{{root}}/real-root{ELEVATION_TABLE}")
                && content == &build_elevation_table())
        ));
    }

    /// td has no `/usr`, which td-builder's guard relies on
    /// (builder/src/stage0.rs, `HostFacts`): on td it takes one for a
    /// Flathub runtime's and refuses. No root step stages one, the composed
    /// tree's shape check refuses one, and every boot's rootcheck does.
    #[test]
    fn the_root_has_no_usr() {
        let usr = "{root}/real-root/usr";
        for sys in [&SYSTEM, &SERVER] {
            for step in real_root_steps(&TEST_ALLOC, sys).unwrap() {
                let made = match &step {
                    Step::MkDir { path } | Step::WriteFile { path, .. } => Some(path),
                    Step::Symlink { link, .. } => Some(link),
                    Step::CopyTree { dest, .. }
                    | Step::CopyFiles { dest, .. }
                    | Step::Unpack { dest, .. }
                    | Step::StageRuntimeClosure { dest, .. } => Some(dest),
                    Step::CopyFile { to, .. } => Some(to),
                    _ => None,
                };
                assert!(
                    !made.is_some_and(|path| path == usr || path.starts_with(&format!("{usr}/"))),
                    "{}: {made:?}",
                    sys.stem
                );
            }
            assert!(shape_check(&TEST_ALLOC, sys)
                .contains("[ ! -e \"$root/usr\" ] && [ ! -L \"$root/usr\" ] || { echo 'root tree: /usr present"));
            assert!(build_rootcheck(sys).contains(
                "if [ -e /usr ] || [ -L /usr ]; then \
                 echo 'rootcheck: /usr exists"
            ));
        }
    }

    #[test]
    fn immutable_portal_settings_have_one_canonical_source() {
        assert_eq!(td_portal_settings_etc_name(), "td-portal-settings");
        let generated = etc_files(&SYSTEM)
            .unwrap()
            .into_iter()
            .find(|(name, _, _)| *name == td_portal_settings_etc_name());
        assert_eq!(
            generated,
            Some(("td-portal-settings", TD_PORTAL_SETTINGS.to_string(), false)),
            "the tested policy must be regular immutable /etc content"
        );
    }

    /// init ran `::sysinit:` lines ONE AT A TIME, each to completion. td-svc has no such
    /// rule — it starts everything whose edges are settled in the same pass — so the
    /// serialization has to be spelled out as a total chain. Without it two sysinit jobs
    /// overlap, which is a behaviour change no part of a cutover should be making.
    #[test]
    fn the_sysinit_chain_is_total_so_no_two_of_them_ever_overlap() {
        let sysinit = ["hostname", "td-firstboot", "rootcheck", "netup"];
        for pair in sysinit.windows(2) {
            let (Some(prev), Some(next)) = (pair.first(), pair.get(1)) else {
                continue;
            };
            assert!(
                unit_after(next).contains(&(*prev).to_string()),
                "{next} does not declare after={prev}, so td-svc would start them \
                 CONCURRENTLY — init ran every sysinit line to completion before the \
                 next, and this chain is the only thing that still says so"
            );
        }
    }

    /// Everything that was `::once:` or `::respawn:` started only after init had run
    /// EVERY `::sysinit:` job to completion. That is the edge set those units must
    /// declare — naming only the last member would silently weaken if the chain is
    /// ever reordered.
    #[test]
    fn the_post_sysinit_units_wait_for_the_whole_sysinit_set() {
        let sysinit = ["hostname", "td-firstboot", "rootcheck", "netup"];
        for unit in ["bootsuccess", "bootfail", "sshd", "greeter"] {
            let after = unit_after(unit);
            for job in sysinit {
                assert!(
                    after.contains(&job.to_string()),
                    "{unit} does not declare after={job}; under the inittab it could not \
                     start until every sysinit job had finished, and this is that edge"
                );
            }
        }
        assert!(
            unit_after("bootsuccess").contains(&"wayland".to_string()),
            "bootsuccess must be ordered after the graphical readiness decision"
        );
        assert!(
            unit_after("bootsuccess").contains(&"terminal".to_string()),
            "bootsuccess must wait for the oracle terminal readiness or ordinary boot skip"
        );
        assert_eq!(
            unit_key("bootsuccess", "requires").as_deref(),
            Some("terminal,seat-access-evidence,hostname,zram"),
            "deployment health must be skipped when the terminal failed, while the \
             mutable Firefox launch remains independent QEMU evidence"
        );
    }

    /// The console keeps td-svc's I5 protection: ordering only, never a strict
    /// dependency. `requires=` is what makes a unit skippable, and td-svc's table
    /// parser refuses it on a `tty=` unit — so a table that grew one would red the
    /// image build, but this says why before it gets there.
    #[test]
    fn the_greeter_is_ordered_but_never_made_skippable() {
        assert!(
            unit_key("greeter", "requires").is_none(),
            "a tty= unit may not declare requires=: the console is never skippable, and \
             td-svc check would reject this table"
        );
        assert!(
            !unit_after("greeter").is_empty(),
            "the greeter should still PREFER to start after the system is up"
        );
        assert_eq!(
            unit_key("greeter", "restart").as_deref(),
            Some("always"),
            "the greeter replaced a `respawn` line and must restart like one"
        );
        assert_eq!(
            unit_key("sshd", "restart").as_deref(),
            Some("always"),
            "sshd replaced a `respawn` line and must restart like one"
        );
        assert_eq!(
            unit_key("wayland", "requires").as_deref(),
            Some("seat"),
            "the unprivileged compositor must not start when seat assignment failed"
        );
        assert_eq!(
            unit_key("wayland", "restart").as_deref(),
            Some("always"),
            "the graphical session is supervised and restartable"
        );
        assert_eq!(
            unit_key("terminal", "requires").as_deref(),
            Some("wayland"),
            "the terminal must not start without its compositor"
        );
        assert_eq!(
            unit_key("terminal", "restart").as_deref(),
            Some("always"),
            "the graphical client is supervised and restartable"
        );
        // ORDERED after the bus, and STRICT on the compositor plus the two
        // finite QEMU setup authorities, and the asymmetry is the point.
        // td-jail RESOLVES /run/td-bus/1000/bus before
        // it unshares and fails the launch if it is not a socket owned by the
        // broker UID, so Firefox needs that socket to EXIST. `busd` and
        // `wayland` are siblings in the graphical chain, so without an
        // ordering edge td-svc may release Firefox the moment the
        // compositor is ready, onto a bus that has not bound.
        //
        // Firefox DOES need a working broker: since applications/bus.md's registration
        // landed in td-jail, stage 0 opens a connection and refuses the launch
        // if `Register` or `Complete` fails, because an application the broker
        // has no record of resolves `Unconfined`. The edge is still ORDERING
        // rather than `requires`, and the reason it is has not changed — only
        // the size of what it covers. A draft made the edge `requires=busd` on
        // the grounds that a FAILED broker settles for ordering too. The
        // grounds are right and the remedy was wrong. td-svc sets
        // `phase = Failed` with `retry_at` on a `restart=always` daemon that
        // is merely in its restart BACKOFF, `requires_failed` reads that phase
        // and cannot tell it from a permanent failure, and the dependent is
        // then set `Failed` with `retry_at = None`. So one busd crash inside
        // the boot window would permanently kill the application tier of a
        // machine whose broker recovers a second later.
        //
        // Ordering alone recovers instead. Firefox's own `restart=on-failure`
        // retries the launch until the broker is answering, which is
        // self-healing where the strict edge was terminal — and it covers the
        // broker that is up but not yet serving as well as the one that never
        // bound, since a registration that fails is a failed launch and a
        // failed launch is a restart. The diagnostic that made the strict edge
        // tempting is no longer the argument for it either: `resolved_socket`
        // labels its errors, so Firefox dying on an absent bus says "session
        // bus /run/td-bus/1000/bus" rather than a bare ENOENT, and one dying on
        // a wedged broker names the instance it could not register.
        assert_eq!(
            unit_key("firefox", "requires").as_deref(),
            Some("wayland,firefox-autotest,firefox-tls-origin,td-firstboot"),
            "Firefox must not start without its compositor — and \
             its finite autotest preparation and verified origin — and must \
             not be made strictly dependent on a broker whose restart backoff \
             td-svc cannot tell from a permanent failure"
        );
        // A failed launch restarts; a window the human closed stays
        // closed, since Firefox starts on demand (applications/updates.md#flathub-applications).
        assert_eq!(
            unit_key("firefox", "restart").as_deref(),
            Some("on-failure"),
            "Firefox is supervised and restartable"
        );
    }

    #[test]
    fn deployment_contract_is_recipe_owned() {
        let steps = recipe().steps.expect("system recipe steps");
        let closures: Vec<(&Vec<String>, &String)> = steps
            .iter()
            .filter_map(|step| match step {
                Step::StageRuntimeClosure { roots, dest } => Some((roots, dest)),
                _ => None,
            })
            .collect();
        assert_eq!(
            closures.len(),
            1,
            "the image needs one runtime-closure step"
        );
        let (roots, dest) = closures.first().expect("one runtime closure");
        // td-jail compiles in this libgcc_s.so.1 for a native-glibc sandbox's
        // /lib; td's glibc arrives as every dynamic root's interpreter.
        let libgcc = super::super::td_jail::NATIVE_LIBGCC;
        assert!(
            roots
                .iter()
                .any(|root| libgcc.starts_with(&format!("{root}/"))),
            "td-jail's native-glibc libgcc {libgcc} must be in the image's runtime closure"
        );
        let expected_roots = vec![
            "{in:uutils}".to_string(),
            "{in:ripgrep}".to_string(),
            "{in:fd}".to_string(),
            "{in:git-x86-64}".to_string(),
            "{in:gcc-runtime}".to_string(),
            "{in:zlib-x86-64}".to_string(),
            "{in:td-link-runtime}".to_string(),
            format!("{{payload:{FIREFOX_NAME}}}"),
            format!("{{payload:{TD_MAIL_NAME}}}"),
            format!("{{payload:{TD_NEWS_NAME}}}"),
            format!("{{payload:{TD_PDF_NAME}}}"),
            "{payload:static-runtime}".to_string(),
            format!("{{payload:{TD_WEB_NAME}}}"),
        ];
        assert_eq!(
            roots.as_slice(),
            expected_roots.as_slice(),
            "the shipped programs and application packages are explicit runtime roots"
        );
        assert_eq!(dest.as_str(), "{root}/real-root");
        assert!(
            steps.iter().all(|step| !matches!(
                step,
                Step::CopyTree { from, .. }
                    if from.contains("uutils")
                        || from.contains("ripgrep")
                        || from.starts_with("{in:fd}")
                        || from.contains("git-x86-64")
                        || from.contains("glibc-x86-64")
            )),
            "runtime store items must not bypass StageRuntimeClosure"
        );
        // No C toolchain ships: /bin/cc is td-link, and no GCC, binutils or
        // compiler launcher reaches /bin.
        for name in [
            "gcc", "c++", "g++", "td-cc", "ar", "as", "ld", "nm", "ranlib", "objcopy", "objdump",
            "readelf", "strip",
        ] {
            let link = format!("{{root}}/real-root/bin/{name}");
            assert!(
                !steps
                    .iter()
                    .any(|step| matches!(step, Step::Symlink { link: l, .. } if l == &link)),
                "/bin/{name} names a C tool the image no longer ships"
            );
        }
        // TLS is td-net's rustls; no `openssl` command ships.
        assert!(
            !steps.iter().any(|step| matches!(
                step,
                Step::Symlink { link, .. } if link.ends_with("/bin/openssl")
            )),
            "an openssl command entered the image"
        );
        for (name, target) in [
            ("rg", "{in:ripgrep}/bin/rg"),
            ("fd", "{in:fd}/bin/fd"),
            ("git", "{in:git-x86-64}/bin/git"),
            ("git-remote-http", "{in:td-net}/bin/td-net"),
            ("git-remote-https", "{in:td-net}/bin/td-net"),
            ("td-curl", "{in:td-net}/bin/td-net"),
            ("curl", "{in:td-net}/bin/td-net"),
            ("git-receive-pack", "{in:git-x86-64}/bin/git-receive-pack"),
            (
                "git-upload-archive",
                "{in:git-x86-64}/bin/git-upload-archive",
            ),
            ("git-upload-pack", "{in:git-x86-64}/bin/git-upload-pack"),
            ("td-test-https", "{in:td-net}/bin/td-net"),
            ("td-release", "{in:td-net}/bin/td-net"),
            ("rustc", "{in:td-net}/bin/td-net"),
            ("rustdoc", "{in:td-net}/bin/td-net"),
            ("cargo", "{in:td-net}/bin/td-net"),
            ("cargo-clippy", "{in:td-net}/bin/td-net"),
            ("clippy-driver", "{in:td-net}/bin/td-net"),
            ("rustfmt", "{in:td-net}/bin/td-net"),
            ("cargo-fmt", "{in:td-net}/bin/td-net"),
            ("td-link", "{in:td-link-runtime}/bin/td-link"),
            ("cc", "{in:td-link-runtime}/bin/td-link"),
        ] {
            let link = format!("{{root}}/real-root/bin/{name}");
            let targets: Vec<&str> = steps
                .iter()
                .filter_map(|step| match step {
                    Step::Symlink {
                        target,
                        link: candidate,
                    } if candidate == &link => Some(target.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                targets,
                [target],
                "/bin/{name} must have one claimant resolving to its staged package"
            );
        }

        let rust_config = steps
            .iter()
            .find_map(|step| match step {
                Step::WriteFile { path, content, .. }
                    if path == "{root}/real-root/etc/td-rust.tsv" =>
                {
                    Some(content)
                }
                _ => None,
            })
            .expect("Rust fetch configuration");
        assert!(rust_config.starts_with(&format!(
            "td-rust-v1\n{}\n",
            super::super::rust_toolchain::recipe().version
        )));
        for key in [
            "rust-rustc-dist",
            "rust-std-dist",
            "rust-cargo-dist",
            "rust-clippy-dist",
            "rust-rustfmt-dist",
        ] {
            let pin = crate::source_pins::by_key(key).unwrap();
            assert!(rust_config.contains(&format!("\t{}\t{}\n", pin.url, pin.sha256)));
        }
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        for required in ["gcc-runtime", "zlib-x86-64", "td-link-runtime"] {
            assert!(
                native_inputs.iter().any(|input| input == required),
                "shipped input {required} must be declared"
            );
        }
        for forbidden in ["gcc-runtime-stage1", "rust-toolchain", "td-link"] {
            assert!(
                !native_inputs.iter().any(|input| input == forbidden),
                "build-only input {forbidden} must not be a direct system input"
            );
        }

        let pack = steps.iter().filter_map(|step| match step {
            Step::PackErofs { root, output } => Some((root.as_str(), output.as_str())),
            _ => None,
        });
        assert_eq!(
            pack.collect::<Vec<_>>(),
            vec![("{root}/real-root", "{out}/deployment/root.erofs")],
            "the recipe must pack its scratch root into the deployment output exactly once"
        );

        let manifests: Vec<&Vec<(String, String)>> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Sha256Manifest { output, entries }
                    if output == "{out}/deployment/manifest" =>
                {
                    Some(entries)
                }
                _ => None,
            })
            .collect();
        assert_eq!(manifests.len(), 1, "the deployment needs one manifest");
        let labels: Vec<&str> = manifests
            .first()
            .expect("one deployment manifest")
            .iter()
            .map(|(label, _)| label.as_str())
            .collect();
        assert_eq!(labels, ["bzImage", "initramfs.cpio", "root.erofs"]);
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Sha256Manifest { output, entries }
                if output == "{out}/boot/manifest"
                    && entries.as_slice()
                        == [(
                            "selector-initramfs.cpio".into(),
                            "{out}/boot/selector-initramfs.cpio".into(),
                        )]
        )));
    }

    /// No account table of td's names a shadow file: td-sshd admits by this one
    /// field, through td-login's own classifier.
    #[test]
    fn there_is_no_shadow_file_and_td_sshd_reads_the_same_field() {
        for sys in [&SYSTEM, &SERVER] {
            let etc = etc_files(sys).unwrap();
            assert!(
                etc.iter().all(|(name, _, _)| *name != "shadow"),
                "{}",
                sys.stem
            );
            assert!(!shape_etc_files(sys).contains(&"shadow"), "{}", sys.stem);
            // Every class td-login tells apart, in the field td-sshd's admission reads.
            let passwd = build_passwd(sys);
            let field = |name: &str| {
                passwd
                    .lines()
                    .find_map(|line| line.strip_prefix(&format!("{name}:")))
                    .and_then(|rest| rest.split(':').next())
                    .map(str::to_string)
            };
            assert_eq!(field("root").as_deref(), Some("!"));
            assert_eq!(field(UI_USER).as_deref(), Some(""));
            assert_eq!(field(SSHD_PRIVSEP_USER).as_deref(), Some("!"));
            assert_eq!(field("td-netd").as_deref(), Some("!td-service"));
            assert!(passwd.lines().all(|line| !line.contains(":x:")));
        }
        assert!(include_str!("../../../td-ssh/src/server/account.rs").contains("db::secret(name)"));
    }

    /// The two workers' uids are their crates' own, and the health leg that
    /// reads the sentinel's back is on both profiles.
    #[test]
    fn worker_uids_are_the_ones_their_crates_name() {
        let cad = include_str!("../../../td-svc/src/cad.rs");
        assert!(cad.contains(&format!("const SENTINEL_UID: u32 = {CAD_SENTINEL_UID};")));
        let media = include_str!("../../../td-disks/src/media.rs");
        assert!(media.contains("const IDENTIFY_UID: u32 = 65532;"));
        for sys in [&SYSTEM, &SERVER] {
            let health = build_bootsuccess(sys);
            assert!(health.contains("/proc/sys/kernel/cad_pid"), "{}", sys.stem);
            assert!(
                health.contains(&format!(
                    "'{CAD_SENTINEL_UID} {CAD_SENTINEL_UID} {CAD_SENTINEL_UID} {CAD_SENTINEL_UID}'"
                )),
                "{}",
                sys.stem
            );
        }
    }

    /// One account, one kept set, written in each of the three places that
    /// has to know them; td-netd's and td-install's crates build apart from
    /// this one and cannot share a constant.
    #[test]
    fn netd_account_is_the_one_its_crates_name() {
        let privilege = include_str!("../../../td-netd/src/privilege.rs");
        assert!(privilege.contains(&format!("pub const NETD_UID: u32 = {NETD_UID};")));
        assert!(privilege.contains(&format!("pub const NETD_GID: u32 = {NETD_UID};")));
        let install = include_str!("../../../td-install/src/main.rs");
        assert!(install.contains(&format!("const NETD_UID: u32 = {NETD_UID};")));
        for sys in [&SYSTEM, &SERVER] {
            let account = sys.users.iter().find(|user| user.name == "td-netd");
            let account = account.map(|user| (user.uid, user.gid, user.service_only));
            assert_eq!(account, Some((NETD_UID, NETD_UID, true)));
            assert!(build_group(sys).contains(&format!("td-netd:x:{NETD_UID}:\n")));
            let bootsuccess = build_bootsuccess(sys);
            assert!(bootsuccess.contains(&netd_credentials()), "{}", sys.stem);
        }
        // The value of the two capabilities, CAP_NET_BIND_SERVICE and
        // CAP_NET_ADMIN, as privilege.rs's own test has them.
        assert!(netd_credentials().contains("prm=0000000000001400"));
    }

    #[test]
    fn the_render_gid_is_never_a_static_membership() {
        let gid = td_engine::workload_accounts::RENDER_GID.to_string();
        for sys in [&SYSTEM, &SERVER] {
            for (table, column) in [(build_passwd(sys), 3), (build_group(sys), 2)] {
                assert!(!table.is_empty());
                for line in table.lines() {
                    let Some(field) = line.split(':').nth(column) else {
                        panic!("missing gid in {line}");
                    };
                    assert_ne!(field, gid, "{line}");
                }
            }
        }
    }

    /// The runtime account is the engine's (td-app, td-jail and td-authd
    /// compile it from `flathub_app`), the desktop's alone, and the one
    /// td-login places in its delegation and td-firstboot makes the store
    /// and delegation for; those two build apart from the engine.
    #[test]
    fn runtime_account_is_the_one_its_crates_name() {
        use td_engine::flathub_app::{RUNTIME_ACCOUNT as NAME, RUNTIME_STORE, RUNTIME_UID};
        let account = SYSTEM.users.iter().find(|user| user.name == NAME);
        let account = account.map(|user| (user.uid, user.gid, user.home, user.service_only));
        assert_eq!(
            account,
            Some((RUNTIME_UID, RUNTIME_UID, RUNTIME_STORE, true))
        );
        assert!(build_group(&SYSTEM).contains(&format!("{NAME}:x:{RUNTIME_UID}:\n")));
        assert!(SERVER.users.iter().all(|user| user.name != NAME));
        assert!(SYSTEM
            .users
            .iter()
            .all(|user| user.name == NAME || user.uid != RUNTIME_UID));
        let cgroup = include_str!("../../../td-login/src/cgroup.rs");
        assert!(cgroup.contains(&format!("const RUNTIME_UID: u32 = {RUNTIME_UID};")));
        assert!(cgroup.contains("const RUNTIME_DELEGATION: &str = \"td-runtimes\";"));
        let delegation = include_str!("../../../td-firstboot/src/application_runtime.rs");
        assert!(delegation.contains(&format!("\nconst RUNTIME_UID: u32 = {RUNTIME_UID};")));
        assert!(delegation.contains("const RUNTIME_DELEGATION: &str = \"td-runtimes\";"));
        // The recipe's principal tests build this file alone, so it keeps
        // its own copy of the owner.
        let store = include_str!("../../../td-firstboot/src/principal_store.rs");
        assert!(store.contains(&format!("\nconst RUNTIME_UID: u32 = {RUNTIME_UID};")));
        let (parent, name) = RUNTIME_STORE.rsplit_once('/').unwrap();
        assert_eq!(parent, "/var/lib/td");
        assert!(store.contains(&format!("const RUNTIME_STORE: &str = \"{name}\";")));
        let provision = include_str!("../../../td-firstboot/src/main.rs");
        for call in [
            "principal_store::prepare_runtime_store()",
            "application_runtime::prepare_runtime_account()",
        ] {
            assert_eq!(provision.matches(call).count(), 1, "{call}");
        }
    }

    /// The tailorable `SYSTEM` const is hand-edited to shape the distro; guard the
    /// invariants a bad edit would otherwise surface only as a silent boot failure —
    /// a getty respawn-looping on `login-primary` with no primary account, a
    /// console that logs in someone the selector does not, or a login shell that
    /// was never packed into /bin.
    #[test]
    fn system_def_is_self_consistent() {
        let group_text = build_group(&SYSTEM);
        let groups: Vec<(&str, u32)> = group_text
            .lines()
            .map(|line| {
                let mut fields = line.split(':');
                let name = fields
                    .next()
                    .unwrap_or_else(|| unreachable!("group without a name"));
                let _password = fields
                    .next()
                    .unwrap_or_else(|| unreachable!("group without a password field"));
                let gid = fields
                    .next()
                    .unwrap_or_else(|| unreachable!("group without a gid"))
                    .parse::<u32>()
                    .unwrap_or_else(|_| unreachable!("group with a non-numeric gid"));
                (name, gid)
            })
            .collect();
        for (name, gid) in &groups {
            assert_eq!(
                groups
                    .iter()
                    .filter(|(candidate, _)| candidate == name)
                    .count(),
                1,
                "group name '{name}' must be unique"
            );
            assert_eq!(
                groups
                    .iter()
                    .filter(|(_, candidate)| candidate == gid)
                    .count(),
                1,
                "group gid {gid} must be unique"
            );
        }
        // Each is one program's worker, which runs as it precisely because
        // nothing else does: td-disks's media-identify (td-disks/DESIGN.md)
        // and td-svc's Ctrl-Alt-Del sentinel (td-svc/DESIGN.md §9).
        for worker in [65532, CAD_SENTINEL_UID] {
            for sys in [&SYSTEM, &SERVER] {
                assert!(
                    sys.users.iter().all(|user| user.uid != worker)
                        && !td_engine::workload_accounts::LEDGER_UIDS.contains(&worker),
                    "uid {worker} is a worker's alone"
                );
            }
            assert!(groups.iter().all(|(_, gid)| *gid != worker));
        }
        for user in SYSTEM.users {
            assert_eq!(
                SYSTEM
                    .users
                    .iter()
                    .filter(|candidate| candidate.name == user.name)
                    .count(),
                1,
                "user name '{}' must be unique",
                user.name
            );
            assert_eq!(
                SYSTEM
                    .users
                    .iter()
                    .filter(|candidate| candidate.uid == user.uid)
                    .count(),
                1,
                "uid {} must belong to exactly one user",
                user.uid
            );
            assert_eq!(
                SYSTEM
                    .users
                    .iter()
                    .filter(|candidate| candidate.gid == user.gid)
                    .count(),
                1,
                "primary gid {} must belong to exactly one user",
                user.gid
            );
        }
        assert!(
            valid_account_name(SYSTEM.autologin),
            "autologin user '{}' must be a plain account name for generated account \
             tables and diagnostic shell commands",
            SYSTEM.autologin
        );
        assert!(
            SYSTEM
                .users
                .iter()
                .find(|user| user.name == SYSTEM.autologin)
                .is_some_and(|user| user.uid != 0),
            "autologin user '{}' must resolve uniquely to an unprivileged user",
            SYSTEM.autologin
        );
        assert!(
            SYSTEM
                .users
                .iter()
                .find(|user| user.name == SYSTEM.autologin)
                .is_some_and(|user| {
                    user.name == UI_USER
                        && user.uid == UI_UID
                        && user.gid == UI_GID
                        && user.home == UI_HOME
                }),
            "the first UI profile is deliberately one fixed seat: build_td_svc_conf, \
             the human runtime binds tester 1000:1000; compositor sockets belong to UID 993; \
             make those generated before changing the graphical account"
        );
        // The autologin account is the primary one, as `login-primary`
        // resolves it from the generated passwd: the console logs in only
        // through that selector, which td-login refuses while login keys are
        // enrolled or unavailable (td-login/THREAT-MODEL.md#authentication-policy).
        let primary = crate::primary_account::parse(&build_passwd(&SYSTEM))
            .unwrap_or_else(|error| unreachable!("the generated passwd has no primary: {error}"));
        assert_eq!(
            primary.name(),
            SYSTEM.autologin,
            "the autologin account must be the primary account login-primary selects"
        );
        assert_eq!(
            build_autologin(&SYSTEM).as_deref(),
            Ok("#!/bin/sh\nexec /bin/td-login login-primary\n")
        );
        assert_eq!(
            unit_key("seat", "exec"),
            Some(format!(
                "/bin/td-seatd assign --uid {UI_UID} --gid {UI_GID} \
                 --compositor-uid {COMPOSITOR_RESERVED_UID} --audio-uid {AUDIO_UID} --audio-gid {AUDIO_GID}"
            )),
            "the seat service must create all three compiled runtime identities"
        );
        // The watcher takes the oneshot's exact account arguments, and runs
        // for the whole boot.
        assert_eq!(
            unit_key("seat-watch", "exec"),
            Some(format!(
                "/bin/td-seatd watch --uid {UI_UID} --gid {UI_GID} \
                 --compositor-uid {COMPOSITOR_RESERVED_UID} --audio-uid {AUDIO_UID} --audio-gid {AUDIO_GID}"
            ))
        );
        assert_eq!(unit_key("seat-watch", "type").as_deref(), Some("daemon"));
        assert_eq!(unit_key("seat-watch", "requires").as_deref(), Some("seat"));
        assert_eq!(unit_key("seat-watch", "restart").as_deref(), Some("always"));
        assert_eq!(
            unit_key("seat-watch", "log").as_deref(),
            Some("/var/log/svc/td-seat-watch.log")
        );
        assert_eq!(
            unit_key("td-firstboot", "exec"),
            Some("/bin/td-firstboot provision --application-primary --enroll-principals".into()),
            "td-firstboot must resolve the primary home before preparing application state"
        );
        // td-login refuses `login -f` for a LOCKED account — stricter than busybox, whose
        // `-f` skips the account database entirely
        // (td-login/THREAT-MODEL.md#authentication-policy). So a `passwordless: false` auto-login
        // user is an image that boots to a getty respawn loop and never reaches a greeter, with the
        // oracle able to report only a timeout. `password_field` writes `!` for such a user, which
        // is exactly what td-login locks on.
        assert!(
            SYSTEM
                .users
                .iter()
                .find(|user| user.name == SYSTEM.autologin)
                .is_some_and(|user| user.passwordless),
            "autologin user '{}' must be passwordless: password_field writes `!` otherwise, and \
             td-login denies a locked account even under `login -f`",
            SYSTEM.autologin
        );
        for u in SYSTEM.users {
            assert!(
                !(u.passwordless && u.service_only),
                "user '{}' cannot be both passwordless and service-only",
                u.name
            );
            // Root's password field is `!`, which every td-login path and sshd
            // refuse; root login is never re-enabled
            // (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch).
            assert!(
                !(u.uid == 0 && (u.passwordless || u.service_only)),
                "uid 0 ('{}') must stay locked: its password field is `!`",
                u.name
            );
            if u.service_only {
                assert_eq!(
                    u.shell, "/bin/false",
                    "service-only user '{}' must have the non-login shell",
                    u.name
                );
            }
            assert_ne!(
                u.uid, SSHD_PRIVSEP_UID,
                "user '{}' collides with the reserved td-sshd privilege-separation uid {}",
                u.name, SSHD_PRIVSEP_UID
            );
            assert_ne!(
                u.gid, SSHD_PRIVSEP_GID,
                "user '{}' collides with the reserved td-sshd privilege-separation gid {}",
                u.name, SSHD_PRIVSEP_GID
            );
            assert!(
                valid_account_name(u.name),
                "user name '{}' must be a plain [A-Za-z0-9._-] name of at most 32 bytes: it \
                 is written into the colon-separated /etc/{{passwd,group}} this \
                 recipe generates",
                u.name
            );
            assert!(
                valid_home(u.uid, u.home),
                "user '{}' home '{}' must be /root for uid 0 or one shell-safe direct \
                 child of /home for an unprivileged uid",
                u.name,
                u.home
            );
            // td-login execs the shell by ABSOLUTE path (`db::account` REFUSES a relative
            // one, and there is no PATH search), and we only pack applets under /bin, so the
            // shell MUST be "/bin/<applet>" packed by a farm. A bare "sh" would pass a naive
            // basename check yet fail at runtime (execv("sh") -> ENOENT -> getty respawn-
            // loops); reject it.
            let packed_applet = u.shell.strip_prefix("/bin/");
            assert!(
                (u.uid == ADMIN_ACCOUNT.uid && u.shell == "/bin/td-admin")
                    || packed_applet.is_some_and(|a| {
                        TD_SH_APPLETS.contains(&a) || UUTILS_APPLETS.contains(&a)
                    }),
                "user '{}' login shell '{}' must be \"/bin/<applet>\" packed by a /bin farm \
                 (td-login execs it by absolute path)",
                u.name,
                u.shell
            );
            // build_group materialises only `wheel` from a declared supplementary
            // group (svc-log follows the primary by uid instead); any
            // other declared group would be silently dropped from /etc/group (its
            // membership lost), so reject it until build_group learns to emit it.
            for g in u.groups {
                assert!(
                    *g == "wheel",
                    "user '{}' declares supplementary group '{}', but build_group only \
                     materialises \"wheel\"; give it a gid in build_group before naming it here",
                    u.name,
                    g
                );
            }
        }
        assert!(
            SYSTEM.applications.len() <= td_engine::launcher::MAX_APPLICATIONS,
            "the image selects {} applications; the launcher/registry limit is {}",
            SYSTEM.applications.len(),
            td_engine::launcher::MAX_APPLICATIONS
        );
        for application in SYSTEM.applications {
            assert!(
                td_engine::application::validate_application_identity(application.name).is_ok(),
                "shipped application name {:?} is not a valid launcher key",
                application.name
            );
            assert!(
                td_engine::application::validate_application_name(application.package).is_ok(),
                "shipped application package {:?} is not a plain catalog key",
                application.package
            );
            assert_eq!(
                SYSTEM
                    .applications
                    .iter()
                    .filter(|candidate| candidate.name == application.name)
                    .count(),
                1,
                "shipped application name {:?} must be unique",
                application.name
            );
            assert_eq!(
                SYSTEM
                    .applications
                    .iter()
                    .filter(|candidate| candidate.package == application.package)
                    .count(),
                1,
                "shipped application package {:?} must be unique",
                application.package
            );
            assert!(
                td_engine::application::validate_application_name(application.runtime).is_ok(),
                "shipped application runtime {:?} is not a plain recipe key",
                application.runtime
            );
            assert_ne!(
                application.package, application.runtime,
                "an application package and runtime must be distinct inputs"
            );
            let package = (application.package_recipe)();
            assert_eq!(
                package.name, application.package,
                "shipped application package provenance must come from its catalog recipe"
            );
            if application.name == FIREFOX_NAME {
                assert_eq!(
                    package
                        .application
                        .as_ref()
                        .and_then(|declaration| declaration.alias()),
                    Some(FIREFOX_APP_ID),
                    "the compositor observer must match Firefox's authenticated alias"
                );
            }
            match application.runtime_recipe {
                Some(runtime_recipe) => assert_eq!(
                    runtime_recipe().name,
                    application.runtime,
                    "shipped application runtime provenance must come from its catalog recipe"
                ),
                // A fetched runtime is the declaration's own Flathub ref,
                // under the policy it names (applications/updates.md#flathub-applications).
                None => {
                    let source = td_engine::flathub_app::flathub_source(application.name)
                        .expect("a fetched runtime is declared");
                    assert_eq!(source.runtime.name, application.runtime);
                    assert_eq!(package.flathub_runtime(), Some(source.runtime.exact_ref));
                }
            }
        }
    }

    /// The `tty` group's gid is written into the mount options in td-init and
    /// into this check here, and neither knows about `build_group`. Deriving
    /// the expectation from the group table is what the repo already does for
    /// `supplementary_gids`, and for the same reason: a `tty` that moved would
    /// otherwise leave all three sites stale and green, serving slaves that
    /// name a group nobody has -- or, if gid 5 were reassigned, one that the
    /// mount's group-write bit then hands a terminal to.
    #[test]
    fn the_devpts_gid_is_the_image_s_own_tty_group() {
        let group = build_group(&SYSTEM);
        let tty = group
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(':');
                match (fields.next(), fields.next(), fields.next()) {
                    (Some("tty"), Some(_), Some(gid)) => Some(gid.to_string()),
                    _ => None,
                }
            })
            .next()
            .unwrap_or_else(|| unreachable!("the image has no tty group"));
        let applet = super::super::td_init::module_source("devpts")
            .unwrap_or_else(|| unreachable!("td-init serves no devpts module"));
        assert!(
            applet.contains(&format!("gid={tty}")),
            "td-init's devpts mount must ask for the image's own tty gid ({tty})"
        );
        assert!(
            build_rootcheck(&SYSTEM).contains(&format!("gid={tty}(")),
            "rootcheck must expect the image's own tty gid ({tty})"
        );
    }

    /// Every option here can be ignored by a mount that still succeeds, and a
    /// machine missing any of them boots and looks fine: without `ptmxmode`
    /// the instance ptmx is 0000 and no unprivileged process can open it at
    /// all, and without `mode`/`gid` the slaves miss the tty convention that
    /// lets anything write to a terminal it does not own.
    #[test]
    fn rootcheck_proves_the_pty_instance_sysinit_mounted() {
        let profile = build_rootcheck(&SYSTEM);
        // A devpts line as the kernel actually writes it. Every literal the
        // check greps for is matched against THIS rather than against itself,
        // which is what stops a check written in the mount's spelling —
        // `mode=0620`, which devpts renders `%03o` — from passing its own test
        // while failing on every real machine.
        let proc_mounts = "devpts /dev/pts devpts rw,nosuid,noexec,relatime,\
                           gid=5,mode=620,ptmxmode=666 0 0";
        for option in ["mode=620", "gid=5", "ptmxmode=666"] {
            assert!(
                profile.contains(&format!("([^ ]*,)?{option}(,[^ ]*)?( |$)")),
                "rootcheck must check devpts was mounted with {option}"
            );
            assert!(
                proc_mounts.contains(option),
                "{option} is not how the kernel spells it in /proc/mounts"
            );
        }
        assert!(
            profile.contains("^devpts /dev/pts devpts "),
            "the check must name the mount point, not merely find devpts anywhere"
        );
        assert!(
            profile.contains("readlink /dev/ptmx)\" = pts/ptmx"),
            "/dev/ptmx must be the RELATIVE symlink into the instance"
        );
        assert!(
            profile.contains("[ -c /dev/pts/ptmx ]"),
            "the instance's own ptmx is what the symlink resolves to"
        );
        // `newinstance` is deliberately absent: modern kernels accept the token
        // and echo nothing back, so requiring it would red a correct boot.
        assert!(
            !profile.contains("newinstance"),
            "rootcheck must not require /proc/mounts to echo newinstance"
        );
        // devpts prints its modes with `%03o`. Matching the `0620` the mount
        // ASKS for would never match what the kernel writes back, so rootcheck
        // would fail on a perfectly correct boot -- and rootcheck is a gate.
        assert!(
            !profile.contains("mode=0620"),
            "rootcheck must match the kernel's %03o spelling, not the mount's"
        );
    }

    /// The greeter is the only process that can see whether `login` handed it the
    /// terminal, so the check for that lives in the profile it sources. It is a
    /// diagnostic, not a gate — see the comment at the site — which is exactly why
    /// it needs a test: nothing reds if it silently stops being emitted.
    #[test]
    fn greeter_checks_the_login_terminal_was_handed_over() {
        let profile = build_profile(&SYSTEM);
        let user = SYSTEM
            .users
            .iter()
            .filter(|u| u.name == SYSTEM.autologin)
            .next()
            .expect("the autologin account must exist");
        assert!(
            profile.contains("/bin/tty"),
            "the greeter must ask the kernel which terminal it is on"
        );
        assert!(
            profile.contains("crw-------"),
            "0600 is the whole point of the hand-over; a mode check that accepts \
             group- or world-access would green a terminal the next session can read"
        );
        assert!(
            profile.contains(&format!(
                "[ \"$3\" = {} ] && [ \"$4\" = {} ]",
                user.uid, user.gid
            )),
            "the terminal must be checked against the autologin account's OWN ids, \
             not merely against 'not root'"
        );
        // A subshell, so `set -f` cannot leak into the operator's interactive shell.
        assert!(
            profile.contains("(t=$(/bin/tty") && profile.contains("set -f;"),
            "the check must run in a subshell: `set -f` in a sourced profile persists"
        );
    }

    /// getty auto-logs-in via `-l /etc/autologin`, and login needs both applets; the
    /// respawn line is inert without them. `reboot` is what `tty-session` execs when the
    /// greeter session ends (the in-guest power-off path). `switch_root` is the stage-1
    /// pivot applet — without it the two-stage boot cannot enter the erofs root, and
    /// `mount`/`umount` are what bring every filesystem up and let it go again. These are
    /// all boot-critical and must stay on a STATIC multicall (no runtime closure) — busybox
    /// for `getty` alone now, td-login for the credential pair, td-sh for the shell and
    /// td-init for the rest since the cutovers: belt-and-braces against a farm edit that
    /// drops one or reroutes it to dynamically-linked uutils (the shape check catches it
    /// at build time, this catches it at test time).
    #[test]
    fn greeter_and_pivot_applets_are_present() {
        // Split across FOUR static multicalls now, so each name is pinned to the ONE that
        // serves it. Asserting only "some farm has it" would let a boot name drift between
        // binaries unnoticed — and for these names that drift IS the boot.
        assert!(
            td_init_applets().contains(&"getty"),
            "boot-critical applet 'getty' missing from the td-init farm - it is how the \
             machine reaches a login prompt, and it is td's own since the TCGETS/TCSETS \
             amendment"
        );
        for a in ["sh", "ash", "bash"] {
            assert!(
                TD_SH_APPLETS.contains(&a),
                "shell name '{a}' missing from the td-sh farm"
            );
        }
        assert!(
            TD_LOGIN_APPLETS.contains(&"login"),
            "credential applet 'login' missing from the td-login farm"
        );
        for a in [
            "init",
            "reboot",
            "switch_root",
            "hostname",
            "mount",
            "umount",
            "getty",
        ] {
            assert!(
                td_init_applets().contains(&a),
                "boot-glue applet '{a}' missing from the td-init farm"
            );
        }
    }

    /// The /bin farms must be DISJOINT — a name in both would pack two conflicting symlinks
    /// for one applet (last-writer-wins, non-deterministic) and blur the static-vs-dynamic
    /// boot-safety boundary. Also pin the boot-critical names to a STATIC multicall: every
    /// one of them runs somewhere no dynamic loader is reachable (the pre-pivot initramfs)
    /// or where a failure has nowhere to be reported (PID 1's own sysinit), so what matters
    /// is not which static binary serves them but that uutils never does.
    /// Every /bin farm, name-tagged. ONE table: two tests consume it, and an eighth
    /// farm added to only one of them would leave the other silently narrower.
    fn bin_farms<'a>(
        td_init: &'a [&'static str],
        applications: &'a [&'static str],
    ) -> Vec<(&'static str, &'a [&'static str])> {
        vec![
            ("uutils", UUTILS_APPLETS),
            ("td-util", TD_UTIL_APPLETS),
            ("td-txt", TD_TXT_APPLETS),
            ("td-init", td_init),
            ("td-login", TD_LOGIN_APPLETS),
            ("td-sh", TD_SH_APPLETS),
            ("applications", applications),
        ]
    }

    #[test]
    fn application_layout_is_configured_and_composed_by_typed_steps() {
        assert_eq!(
            build_application_config(),
            "format=1\npackage-root=/td/store\nstate-root=.td/app\n\
             registry=/etc/td-applications.tsv\nlauncher-table=/etc/td-launcher.tsv\n\
             cgroup-root=/sys/fs/cgroup/td-user-1000\n"
        );
        for path in [
            APPLICATION_CONFIG,
            APPLICATION_REGISTRY,
            APPLICATION_LAUNCHER_TABLE,
        ] {
            assert!(
                path.starts_with("/etc/") && !application_etc_name(path).contains('/'),
                "application image config path must be one immutable /etc file: {path}"
            );
        }

        const APPLICATIONS: &[ShippedApplication] = &[ShippedApplication {
            name: "fixture",
            package: "fixture-package",
            package_recipe: super::super::td_jail_fixture::recipe,
            class: Class::Service,
            runtime: "fixture-runtime",
            runtime_recipe: Some(super::super::empty_runtime::recipe),
        }];
        let fixture = SystemDef {
            stem: SYSTEM.stem,
            profile: SYSTEM.profile,
            hostname: SYSTEM.hostname,
            os_name: SYSTEM.os_name,
            motd: SYSTEM.motd,
            autologin: SYSTEM.autologin,
            users: SYSTEM.users,
            applications: APPLICATIONS,
        };
        let steps = real_root_steps(&TEST_ALLOC, &fixture).unwrap();
        assert_eq!(
            application_payload_inputs(&fixture),
            vec!["fixture-package", "fixture-runtime"]
        );
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::StageRuntimeClosure { roots, dest }
                if dest == "{root}/real-root"
                    && roots.contains(&"{payload:fixture-package}".to_string())
                    && roots.contains(&"{payload:fixture-runtime}".to_string())
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CompileApplicationTables { names, packages, runtimes, registry, launcher }
                if names == &["fixture".to_string()]
                    && packages == &["{payload:fixture-package}".to_string()]
                    && runtimes == &["{payload:fixture-runtime}".to_string()]
                    && registry == "{root}/real-root/etc/td-applications.tsv"
                    && launcher == "{root}/real-root/etc/td-launcher.tsv"
        )));
        // A service-account application has no /bin name: the supervised
        // launch selects it by argv[0].
        assert!(!steps.iter().any(|step| matches!(
            step,
            Step::Symlink { target, link }
                if target == "/bin/td-jail"
                    || link == "{root}/real-root/bin/fixture"
        )));
        let shipped_links: Vec<_> = real_root_steps(&TEST_ALLOC, &SYSTEM)
            .unwrap()
            .into_iter()
            .filter_map(|step| match step {
                Step::Symlink { target, link } if target == "/bin/td-jail" => Some(link),
                _ => None,
            })
            .collect();
        assert_eq!(
            shipped_links,
            Vec::<String>::new(),
            "all applications launch under their own accounts through root"
        );

        assert_eq!(SYSTEM.applications.len(), 5);
        let shipped: Vec<_> = SYSTEM
            .applications
            .iter()
            .map(|application| (application.name, application.package, application.runtime))
            .collect();
        assert_eq!(
            shipped,
            vec![
                (FIREFOX_NAME, FIREFOX_NAME, "freedesktop-platform-25-08"),
                (TD_MAIL_NAME, TD_MAIL_NAME, "static-runtime"),
                (TD_NEWS_NAME, TD_NEWS_NAME, "static-runtime"),
                (TD_WEB_NAME, TD_WEB_NAME, "static-runtime"),
                (TD_PDF_NAME, TD_PDF_NAME, "static-runtime"),
            ],
            "the system image pairs each reviewed package with its runtime: \
             Firefox, then the source-built mail, news, web and pdf"
        );
        let system_recipe = recipe();
        assert_eq!(
            system_recipe.payload_inputs,
            Some(vec![
                FIREFOX_NAME.into(),
                TD_MAIL_NAME.into(),
                TD_NEWS_NAME.into(),
                TD_PDF_NAME.into(),
                "static-runtime".into(),
                TD_WEB_NAME.into(),
            ]),
            "each reviewed package and each built runtime is one payload input, deduped \
             and sorted; the Flathub runtime is fetched, not staged"
        );
    }

    #[test]
    fn applet_farms_are_disjoint_and_boot_names_stay_static() {
        // Check every pair: a name served twice emits two Symlink steps for one link and the
        // LAST one silently wins.
        let td_init = td_init_applets();
        let applications = application_names(&SYSTEM);
        let farms = bin_farms(&td_init, &applications);
        assert_eq!(
            farms.len(),
            7,
            "the open application farm must stay registered"
        );
        for (i, (a_name, a_set)) in farms.iter().enumerate() {
            for (b_name, b_set) in farms.iter().skip(i + 1) {
                for a in a_set.iter() {
                    assert!(
                        !b_set.contains(a),
                        "applet '{a}' is in BOTH the {a_name} and {b_name} farms - a name \
                         belongs to exactly one /bin farm"
                    );
                }
            }
        }
        let collisions = application_name_collisions(&SYSTEM);
        assert!(
            collisions.is_empty(),
            "application names collide with existing direct or farmed /bin providers: {collisions:?}"
        );
        for a in [
            "hostname",
            "mount",
            "umount",
            "sh",
            "init",
            "switch_root",
            "login",
        ] {
            assert!(
                TD_SH_APPLETS.contains(&a) || td_init.contains(&a) || TD_LOGIN_APPLETS.contains(&a),
                "boot-critical applet '{a}' must be served by a STATIC binary (td-sh, \
                 td-init or td-login) - it runs where no dynamic loader is reachable"
            );
            assert!(
                !UUTILS_APPLETS.contains(&a),
                "boot-critical applet '{a}' must NOT be served by dynamically-linked uutils"
            );
        }
    }

    /// A dropped name is invisible to every other check here: absent from all four farms it
    /// looks exactly like a name nobody ever considered, so nothing would notice `vi` coming
    /// back as a busybox symlink or as a td-util applet. This is the assertion that makes the
    /// drop a decision rather than an omission. The last leg pins shape_check's own scan of
    /// the STAGED tree, which is
    /// what catches a `/bin/vi` packed by some route these lists never model.
    #[test]
    fn dropped_applets_stay_dropped() {
        // An emptied list would make every loop below vacuous, which is the one way this
        // guard can be disabled without deleting it.
        assert!(
            !DROPPED_APPLETS.is_empty(),
            "DROPPED_APPLETS is empty - either every dropped name was reinstated (say so \
             here) or the guard was hollowed out"
        );
        let td_init = td_init_applets();
        let applications = application_names(&SYSTEM);
        let farms = bin_farms(&td_init, &applications);
        let packed = packed_bin_names();
        for a in DROPPED_APPLETS {
            for (farm, set) in &farms {
                assert!(
                    !set.contains(a),
                    "'{a}' is in DROPPED_APPLETS but the {farm} farm serves it - the busybox \
                     retirement dropped this name instead of reimplementing it; remove it from \
                     DROPPED_APPLETS in the landing that brings it back"
                );
            }
            assert!(
                !packed.iter().any(|p| p == a),
                "'{a}' is in DROPPED_APPLETS but real_root_steps packs /bin/{a} - the drop \
                 did not reach the symlink steps"
            );
            // Both cpios too: shape_check's sweep sees only the real root, and an initramfs
            // /bin is a second, independent farm.
            for phase in [Phase::Selector, Phase::Deployment] {
                assert!(
                    !initramfs_bin_names(phase).iter().any(|p| p == a),
                    "'{a}' is in DROPPED_APPLETS but a boot cpio packs /bin/{a} - the drop \
                     did not reach build_initramfs_spec"
                );
            }
        }
        // The build-time half, asserted the way the td-init legs above it are. Match each
        // leg's whole condition, not just the loop header: the header survives every
        // weakening the legs can suffer, `-L` included.
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        assert!(
            shape.contains(&format!(
                "for a in {}; do if [ -e \"$root/bin/$a\" ] || [ -L \"$root/bin/$a\" ]; then",
                DROPPED_APPLETS.join(" ")
            )),
            "shape_check no longer sweeps DROPPED_APPLETS over the staged /bin with both \
             tests - only the lists in this file would still be checked, and a /bin/vi \
             packed by any other route would ship"
        );
        // The cpio legs check the SHIPPED archive listing; the initramfs_bin_names loop
        // above checks the spec that generated it. Losing these leaves only the model.
        for (list, cpio) in [("selector_list", "selector"), ("init_list", "deployment")] {
            assert!(
                shape.contains(&format!(
                    "printf '%s\\n' \"${list}\" | grep -q -x -F \"bin/$a\""
                )),
                "shape_check no longer sweeps DROPPED_APPLETS over the {cpio} initramfs \
                 listing - a dropped name repacked into that cpio would only be caught by \
                 this file's model of the spec"
            );
        }
    }

    /// The `/bin` names one initramfs actually carries, DERIVED from its gen_init_cpio spec.
    /// The two cpios differ (only the selector carries td-kexec), so each `/init` is checked
    /// against its own `/bin`, not a shared guess. Both `slink` and `file` count: everything
    /// is a symlink to the multicall today, but a directly packed binary is still a name the
    /// script may call.
    fn initramfs_bin_names(phase: Phase) -> Vec<String> {
        const BIN: &str = "/bin/";
        let spec = build_initramfs_spec("unused-init", phase);
        let mut names = Vec::new();
        for line in spec.lines() {
            let mut fields = line.split_whitespace();
            let (Some(kind), Some(path)) = (fields.next(), fields.next()) else {
                continue;
            };
            if matches!(kind, "slink" | "file") {
                if let Some(name) = path.strip_prefix(BIN) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }

    /// Every generated script TEXT, paired with the name each carries in the image (so a
    /// failure names the file to edit) and the `/bin` universe it resolves against: the two
    /// `/init` scripts run before the pivot, off a cpio whose `/bin` is far smaller than the
    /// real root's, so `None` means "the real root's packed farm".
    fn script_sources() -> Vec<(String, String, Option<Vec<String>>)> {
        let mut sources = vec![
            (
                "/init (selector)".to_string(),
                build_selector_init(),
                Some(initramfs_bin_names(Phase::Selector)),
            ),
            (
                "/init (deployment)".to_string(),
                build_deployment_init(&SYSTEM),
                Some(initramfs_bin_names(Phase::Deployment)),
            ),
        ];
        for (name, content, _) in etc_files(&SYSTEM).unwrap() {
            sources.push((format!("/etc/{name}"), content, None));
        }
        sources
    }

    /// `in_command_position` itself, which nothing else pins.
    ///
    /// Its only consumer is a NEGATIVE assertion no current script trips, so replacing
    /// the whole body with `false` disables the guard while leaving every test green —
    /// the guard can be switched off without being deleted. These are the shapes this
    /// file actually writes, in both directions.
    #[test]
    fn command_position_is_recognised_in_the_shapes_this_file_writes() {
        for yes in [
            "",      // start of text
            "foo\n", // start of line
            "cmd; ", // after a separator
            "a && ",
            "a || ",
            "a | ",
            "if ! ", // negation
            "if ",
            "while ",
            "then ",
            "do ",
            "case x in x) ", // a case arm's body
            "exec ",
            "env ",
            "TDVAR=1 ", // an assignment prefix
            "sh -c '",  // the -c body this file writes five times
            "/bin/sh -c \"",
            "cmd \\\n     ", // a line continuation
        ] {
            assert!(
                in_command_position(yes),
                "{yes:?} leaves a command next, but the guard would let a bare token there pass"
            );
        }
        for no in [
            "echo \"td-util: ", // prose — the diagnostics this file emits
            "echo 'td-init: ",
            "dir {in:", // a store-path component
            "TD_UTIL",  // a marker name
            "/bin/",    // handled by the caller, not here
            "grep -q ", // an operand, not a command
            "motif ",   // ends with a keyword but is not one
            "ado ",
        ] {
            assert!(
                !in_command_position(no),
                "{no:?} is not command position; flagging it makes the guard cry wolf on \
                 prose and invites its deletion"
            );
        }
    }

    /// The words of the `test` expression starting at `rest`, up to the first shell
    /// separator OUTSIDE quotes and `$( )`.
    ///
    /// A naive `split_whitespace` turns `"$(/bin/td-util cat /f)" = v` into five words
    /// and reads `cat` as the operator, so the scan above would either miss a bad
    /// operator or reject a good one.
    #[cfg(test)]
    fn test_words(rest: &str) -> Vec<String> {
        let (mut words, mut cur) = (Vec::new(), String::new());
        let (mut dquote, mut depth) = (false, 0usize);
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    dquote = !dquote;
                    cur.push(c);
                }
                '$' if chars.peek() == Some(&'(') => {
                    depth += 1;
                    cur.push(c);
                }
                '(' if depth > 0 => cur.push(c),
                ')' if depth > 0 => {
                    depth -= 1;
                    cur.push(c);
                }
                ';' | '&' | '|' | '\n' if !dquote && depth == 0 => break,
                c if c.is_whitespace() && !dquote && depth == 0 => {
                    if !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            }
        }
        if !cur.is_empty() {
            words.push(cur);
        }
        words
    }

    /// One of td-util `test`'s operator rosters, read out of the applet's own source.
    ///
    /// Restating them here is what the sibling applet scan avoids by deriving from
    /// `applet_table`: a roster copied into this file lets `-s` disappear from the
    /// applet while this scan stays green and a `test -s` call site breaks at boot.
    #[cfg(test)]
    fn test_operators(name: &str) -> Vec<String> {
        const SRC: &str = include_str!("../../../td-util/src/test.rs");
        let Some(after) = SRC.split_once(&format!("const {name}: &[&str] = &[")) else {
            return Vec::new();
        };
        let Some((body, _)) = after.1.split_once(']') else {
            return Vec::new();
        };
        body.split(',')
            .filter_map(|tok| {
                let t = tok.trim();
                t.strip_prefix('"')?.strip_suffix('"').map(str::to_string)
            })
            .collect()
    }

    /// Every operator a generated script hands `/bin/td-util test` must be one the
    /// applet SERVES.
    ///
    /// An unserved operator is not a build error and not a loud runtime one either:
    /// the applet reports it on stderr and exits 2, and `if test -w /var; then A; else
    /// B; fi` takes the ELSE branch on a 2 exactly as it does on a 1. So re-adding
    /// `test -w` — the prediction this landing deleted — would silently answer "no"
    /// at every call site while the console scrolled past the reason. A whitelist,
    /// not a `-r`/`-w`/`-x` denylist, so an operator nobody has thought about yet
    /// reds too.
    #[test]
    fn every_scripted_test_operator_is_one_the_applet_serves() {
        let unary = test_operators("UNARY");
        let binary = test_operators("BINARY");
        let refused = test_operators("REFUSED");
        assert!(
            unary.len() >= 5 && binary.len() >= 5 && refused.len() == 3,
            "could not read the operator rosters out of td-util's test.rs \
             ({unary:?} {binary:?} {refused:?}); the scan below would vacuously pass"
        );
        let mut checked = 0usize;
        for (name, text, _) in script_sources() {
            for (idx, _) in text.match_indices("/bin/td-util test ") {
                let Some(rest) = text.get(idx + "/bin/td-util test ".len()..) else {
                    continue;
                };
                let words = test_words(rest);
                let mut words = words.iter().map(String::as_str).peekable();
                if words.peek() == Some(&"!") {
                    words.next();
                }
                let Some(first) = words.next() else {
                    panic!("{name}: `/bin/td-util test` with an empty expression")
                };
                // Mirrors the applet's own dispatch: a leading `-token` is a unary
                // operator, anything else is an operand and the operator follows it.
                if first.starts_with('-') {
                    assert!(
                        unary.iter().any(|op| op == first),
                        "{name} asks `test {first}`, which td-util does not serve — it \
                         exits 2 and every `if` around it silently takes the else branch"
                    );
                } else {
                    let op = words.next().unwrap_or("");
                    assert!(
                        binary.iter().any(|b| b == op),
                        "{name} asks `test {first} {op}`, whose operator td-util does not \
                         serve — it exits 2 and every `if` around it silently takes the \
                         else branch"
                    );
                }
                checked += 1;
            }
        }
        assert!(
            checked >= 16,
            "only {checked} `/bin/td-util test` call sites found (18 today); the scan is not \
             reaching the generated scripts and would pass vacuously"
        );
    }

    /// Every `td-util <applet>` / `td-init <applet>` a generated script invokes must be an
    /// applet that multicall actually serves.
    ///
    /// The busybox scan below has covered its own multiplexer since it existed. When the
    /// nine coreutils names moved to `td-util` and `sync` to `td-init`, those call sites
    /// left that scan's reach and landed under NO check at all: `/bin/td-util cta` would
    /// have shipped, and the first sign would have been a boot script failing at run time.
    /// Same discipline, same failure mode, so the same shape of test — read from each
    /// crate's own APPLETS table, not from a list restated here, since a restated one drifts.
    ///
    /// These are invoked as `td-util <applet>` rather than `/bin/<applet>` because uutils
    /// owns those `/bin` names and the farms are disjoint.
    #[test]
    fn scripted_multicall_applets_are_served() {
        for (token, source) in [
            ("td-util", include_str!("../../../td-util/src/main.rs")),
            ("td-init", include_str!("../../../td-init/src/main.rs")),
        ] {
            let served = applet_table(source);
            assert!(
                served.len() > 1,
                "could not read {token}'s APPLETS table; the scan below would vacuously pass"
            );
            let mut calls = 0usize;
            for (name, text, _) in script_sources() {
                for (idx, _) in text.match_indices(token) {
                    let before = text.get(..idx).unwrap_or("");
                    if !before.ends_with("/bin/") {
                        // Not a call through the absolute path. Unlike `busybox`, this
                        // token is also a store-path component, a marker name and a
                        // word in diagnostics, so the busybox scan's blanket refusal
                        // would reject prose that is not an invocation at all. What
                        // must not escape is a bare token in COMMAND position, which
                        // would resolve through $PATH unchecked — so that is what is
                        // asserted, rather than skipping every non-`/bin/` mention.
                        assert!(
                            !in_command_position(before),
                            "{name} runs `{token}` as a bare token rather than \
                             `/bin/{token} <applet>`. In command position that resolves \
                             through $PATH, invisibly to this scan, so its applet would \
                             never be checked against the roster; write the absolute form"
                        );
                        continue;
                    }
                    let Some(rest) = text.get(idx + token.len()..) else {
                        continue;
                    };
                    let rest = rest.trim_start();
                    let applet: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                        .collect();
                    // Fail CLOSED on a form this cannot resolve statically, for the reason
                    // the busybox scan gives: the one call that most needs review is
                    // exactly the one an unresolvable form would let through.
                    assert!(
                        !applet.is_empty(),
                        "{name} invokes /bin/{token} with a form this scan cannot resolve \
                         ({:?}); invoke the applet under a literal name",
                        rest.chars().take(24).collect::<String>()
                    );
                    // `--list` is the multicall's own flag, not an applet. Named
                    // explicitly rather than skipping every dash-led operand, so a
                    // mistyped flag still reds instead of being read as "not an applet".
                    if applet.starts_with('-') {
                        assert_eq!(
                            applet, "--list",
                            "{name} invokes /bin/{token} with an unknown multicall flag"
                        );
                        continue;
                    }
                    assert!(
                        served.iter().any(|a| a == &applet),
                        "{name} invokes `{token} {applet}`, which {token} does not serve \
                         (it serves {served:?})"
                    );
                    calls = calls.saturating_add(1);
                }
            }
            // A scan that matched nothing proves nothing. Both multicalls ARE called by
            // the generated scripts, so zero here means the spelling moved and the check
            // silently stopped looking.
            assert!(
                calls > 0,
                "no /bin/{token} <applet> call sites found; the scan is inert"
            );
        }
    }

    /// NO generated script invokes the busybox multiplexer, and this is what keeps it
    /// that way. The four `/bin/busybox sh -c '…'` call sites that used to live here
    /// were spelled that way because busybox had `umask` and td-sh did not; once
    /// `umask(2)` entered td-sh's confined surface they became `/bin/sh -c`, and with
    /// them went the last reason any script reached the multiplexer.
    ///
    /// The assertion is the whole SUBSTRING, as `no_generated_script_invokes_awk` is
    /// and for the same reason: deciding "is this token in command position" needs a
    /// shell grammar, and every approximation of one leaves a spelling that reads as
    /// prose and escapes — a bare `busybox` found through PATH most of all. No
    /// generated script contains the word at all, so banning it outright costs nothing
    /// and cannot be evaded. A script that some day needs the multiplexer reds here and
    /// gets a deliberate decision — reinstating the packed binary, the `/bin` entry
    /// and a `shape_check` probe — rather than quietly reviving the dependency.
    #[test]
    fn no_generated_script_invokes_the_busybox_multiplexer() {
        const TOKEN: &str = "busybox";
        // Guard the guard: a shrunken source list would make the ban vacuous
        // while every assertion in it stayed green. By NAME rather than by
        // count, because a count is satisfied by the WRONG eighteen -- one
        // script dropped and one config file added leaves the total right and
        // the ban blind to whatever left. The two `/init`s matter most, since
        // they carried all four `/bin/busybox sh -c` call sites this replaced,
        // but every /etc script is a boot path too.
        let sources = script_sources();
        for required in [
            "/init (selector)",
            "/init (deployment)",
            "/etc/profile",
            "/etc/autologin",
            "/etc/tty-session",
            "/etc/shutdown",
            "/etc/rootcheck",
            "/etc/netup",
            "/etc/bootsuccess",
            "/etc/bootfail",
            "/etc/inittab",
            "/etc/td-svc.conf",
        ] {
            assert!(
                sources.iter().any(|(n, _, _)| n == required),
                "{required} is not among the scanned sources - the ban no longer \
                 covers it, and nothing else would say so"
            );
        }
        for (name, text, _) in &sources {
            assert!(
                !text.contains(TOKEN),
                "{name} names `{TOKEN}`. Nothing on this image runs the multiplexer: \
                 `sh` was the last applet any script reached it for, `getty` the last \
                 name it held, and the binary is not packed at all. Re-adding a call \
                 means packing it again and giving `shape_check` a probe for it"
            );
        }
    }

    #[test]
    fn both_images_link_the_standalone_awk() {
        for sys in [&SYSTEM, &SERVER] {
            let steps = real_root_steps(&TEST_ALLOC, sys).unwrap();
            assert!(steps
                .iter()
                .any(|step| matches!(step,Step::CopyTree {from,dest}
            if from == "{in:td-awk}" && dest == "{root}/real-root{in:td-awk}")));
            assert!(steps
                .iter()
                .any(|step| matches!(step,Step::Symlink {link,target}
            if link == "{root}/real-root/bin/awk" && target == "{in:td-awk}/bin/td-awk")));
        }
    }

    /// Development scripts use awk. Boot predicates stay on td-txt's tested subset.
    #[test]
    fn no_generated_script_invokes_awk() {
        for (name, text, _) in script_sources() {
            assert!(
                !text.contains("awk"),
                "{name} contains `awk`. Keep boot predicates on grep and sed."
            );
        }
    }

    /// The ERE that replaced rootcheck's awk field test, pinned because its correctness is
    /// not local: `ro` must match as a whole comma-delimited option, so `errors=remount-ro`
    /// and `rootcontext=…` must NOT satisfy it. The truth table lives where it can actually
    /// be EXECUTED — the td-txt corpus runs this pattern against the real binary — so this
    /// asserts BOTH ends carry it. One end alone is not a pin: the script and the corpus
    /// could drift apart with each suite still green, leaving the corpus scoring a pattern
    /// the image no longer runs.
    #[test]
    fn rootcheck_pins_the_td_volume_ere() {
        // The quoted pattern is the substring the two ends SHARE: rootcheck spells it
        // `/bin/grep -Eq <PATTERN> /proc/mounts`, a corpus case `grep -Eq <PATTERN> mounts`.
        const PATTERN: &str = "'^[^ ]+ /run/td-volume btrfs ([^ ]*,)?ro(,[^ ]*)?( |$)'";
        const CORPUS: &str = include_str!("../../../td-txt/spec/grep-cli.test.txt");
        const OVERLAY: &str = include_str!("../../../td-txt/spec/expectations.txt");
        const SCORED: usize = 17;
        let text = build_rootcheck(&SYSTEM);
        assert!(
            text.contains(&format!("/bin/grep -Eq {PATTERN} /proc/mounts")),
            "rootcheck no longer runs the td-volume ERE the td-txt corpus scores.\n\
             want: /bin/grep -Eq {PATTERN} /proc/mounts\ngot:\n{text}"
        );
        // `## argv:` lines, not raw occurrences: only an argv line is a case the harness
        // runs, so counting text would keep this green with the whole block commented out.
        let scored = CORPUS
            .lines()
            .filter(|l| l.starts_with("## argv:") && l.contains(PATTERN))
            .count();
        assert!(
            scored >= SCORED,
            "td-txt/spec/grep-cli.test.txt runs the td-volume ERE in {scored} case(s), want \
             at least the {SCORED} `rootcheck td-volume` ones. The image decides boot health \
             with this pattern and the corpus is the only thing that executes it"
        );
        // ...and each must still be RUN and ASSERTED. The overlay tolerates a case by name,
        // so an `xfail`/`skip` entry would retire the boot-critical predicate from scoring
        // with the count above, both suites, and the whole gate still green.
        for line in OVERLAY.lines() {
            let entry = line.trim();
            assert!(
                entry.starts_with('#') || !entry.contains("rootcheck td-volume"),
                "td-txt/spec/expectations.txt tolerates a `rootcheck td-volume` case \
                 ({entry:?}) - the predicate the image decides boot health with would stop \
                 being scored while everything stayed green"
            );
        }
    }

    /// Every name `real_root_steps` actually links into the real root's /bin, DERIVED from
    /// the steps rather than restated: both farms plus each binary packed by hand. A list
    /// spelled out here would silently rot behind a newly packed daemon.
    fn packed_bin_names_for(sys: &SystemDef) -> Vec<String> {
        const LINK_PREFIX: &str = "{root}/real-root/bin/";
        let mut names = Vec::new();
        for step in real_root_steps(&TEST_ALLOC, sys).unwrap() {
            if let Step::Symlink { link, .. } = step {
                if let Some(name) = link.strip_prefix(LINK_PREFIX) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }

    fn packed_bin_names() -> Vec<String> {
        packed_bin_names_for(&SYSTEM)
    }

    fn application_name_collisions(sys: &SystemDef) -> Vec<&'static str> {
        let without_applications = SystemDef {
            stem: sys.stem,
            profile: sys.profile,
            hostname: sys.hostname,
            os_name: sys.os_name,
            motd: sys.motd,
            autologin: sys.autologin,
            users: sys.users,
            applications: &[],
        };
        let existing = packed_bin_names_for(&without_applications);
        sys.applications
            .iter()
            .filter_map(|application| {
                existing
                    .iter()
                    .any(|name| name == application.name)
                    .then_some(application.name)
            })
            .collect()
    }

    #[test]
    fn application_names_cannot_shadow_direct_bin_links() {
        const COLLIDING: &[ShippedApplication] = &[
            ShippedApplication {
                name: "rg",
                package: "catalog-rg",
                package_recipe: super::super::td_jail_fixture::recipe,
                class: Class::Service,
                runtime: "runtime-rg",
                runtime_recipe: Some(super::super::empty_runtime::recipe),
            },
            ShippedApplication {
                name: "td-netd",
                package: "catalog-netd",
                package_recipe: super::super::td_jail_fixture::recipe,
                class: Class::Service,
                runtime: "runtime-netd",
                runtime_recipe: Some(super::super::empty_runtime::recipe),
            },
        ];
        let fixture = SystemDef {
            stem: SYSTEM.stem,
            profile: SYSTEM.profile,
            hostname: SYSTEM.hostname,
            os_name: SYSTEM.os_name,
            motd: SYSTEM.motd,
            autologin: SYSTEM.autologin,
            users: SYSTEM.users,
            applications: COLLIDING,
        };
        assert_eq!(application_name_collisions(&fixture), vec!["rg", "td-netd"]);
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        assert_eq!(
            application_names(&SYSTEM),
            vec![
                FIREFOX_NAME,
                TD_MAIL_NAME,
                TD_NEWS_NAME,
                TD_WEB_NAME,
                TD_PDF_NAME
            ]
        );
        assert!(shape.contains(&format!(
            "for a in {FIREFOX_NAME} {TD_MAIL_NAME} {TD_NEWS_NAME} {TD_WEB_NAME} {TD_PDF_NAME}; do \
             if [ -e \"$root/bin/$a\" ] || [ -L \"$root/bin/$a\" ]; then"
        )));
    }

    /// The mirror of the busybox-multiplexer ban, for the form this commit actually
    /// re-points: a direct `/bin/<name>`. Every one must be a name its own image actually
    /// packs, or the script calls a dangling symlink — and `shape_check` only validates
    /// farm → symlink, never script → farm, so nothing else would catch it.
    ///
    /// The two `/init` scripts are stricter: each runs from its cpio, whose `/bin` holds
    /// only the handful of `slink`s `build_initramfs_spec` emits, and runs BEFORE the pivot
    /// that makes uutils' glibc closure reachable. A `/bin/<anything-else>` there is an
    /// unbootable image, even for a name the real root packs.
    #[test]
    fn direct_bin_calls_resolve_to_a_packed_name() {
        const PREFIX: &str = "/bin/";
        let packed = packed_bin_names();
        // Guard the derivation: if it stops seeing real_root_steps' symlinks it would
        // accept nothing (and red on everything) or, worse, be edited into accepting all.
        let td_init = td_init_applets();
        for a in UUTILS_APPLETS
            .iter()
            .chain(TD_UTIL_APPLETS)
            .chain(TD_TXT_APPLETS)
            .chain(TD_SH_APPLETS)
            .chain(&td_init)
            .chain(&["td-util", "td-init"])
        {
            assert!(
                packed.iter().any(|p| p == a),
                "'{a}' is a /bin name this file packs, but packed_bin_names() did not derive \
                 it from real_root_steps - the derivation has gone stale"
            );
        }
        // The pre-pivot half is the strict one, and it lives entirely in the sources that
        // carry a cpio /bin. Pin their count here: a script_sources() that stopped returning
        // the two inits would make that half vacuous with every remaining assertion green.
        let cpio_backed = script_sources()
            .iter()
            .filter(|(_, _, c)| c.is_some())
            .count();
        assert_eq!(
            cpio_backed, 2,
            "expected the selector and deployment inits to be checked against their own cpio \
             /bin, found {cpio_backed} such sources - the pre-pivot half has gone vacuous"
        );
        for (name, text, cpio_bin) in script_sources() {
            // Same guard for the initramfs side: an empty derived /bin would accept nothing.
            if let Some(names) = &cpio_bin {
                // `sh` is the anchor now that busybox is not in either cpio: every
                // line of both /init scripts runs through it, so a derived /bin
                // without it is a derivation that stopped working, not a boot that
                // stopped needing the shell.
                assert!(
                    names.iter().any(|n| n == "sh"),
                    "{name} runs from a cpio whose derived /bin does not contain sh - \
                     initramfs_bin_names() has gone stale"
                );
            }
            let available = cpio_bin.as_ref().unwrap_or(&packed);
            for (idx, _) in text.match_indices(PREFIX) {
                let before = text.get(..idx).unwrap_or("");
                // Only the ROOT /bin. `/td/store/<hash>/bin/coreutils` is an absolute store
                // path, not a call into the farm this checks, and would resolve against the
                // wrong universe.
                if before.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '.') {
                    continue;
                }
                let Some(rest) = text.get(idx + PREFIX.len()..) else {
                    continue;
                };
                let called: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '['))
                    .collect();
                // Fail CLOSED, as the multiplexer scan does: `/bin/"$cmd"` and `/bin//ls`
                // both leave this empty, and skipping them would let the calls that most
                // need review escape unchecked.
                assert!(
                    !called.is_empty(),
                    "{name} calls /bin/ with a form this scan cannot resolve statically \
                     ({:?}) - it would silently escape the check; call it under a literal name",
                    rest.chars().take(24).collect::<String>()
                );
                assert!(
                    available.iter().any(|p| *p == called),
                    "{name} calls /bin/{called}, which its image does not pack - it would be \
                     a dangling symlink at boot; add it to a farm or call it through the \
                     busybox multiplexer"
                );
            }
        }
    }

    /// The uutils recipe must build exactly the applets we symlink into /bin.
    /// coreutils 0.12.0 names each applet's cargo feature after the applet, so an
    /// applet in UUTILS_APPLETS with no matching feature would dispatch to nothing
    /// (a dead /bin symlink), and a feature we don't symlink is dead weight in the
    /// COMPILED graph. Selecting only these applets (vs the `feat_Tier1`/`unix`
    /// aggregate) trims what cargo COMPILES and links — NOT the derivation's INPUT
    /// closure: the committed Cargo.lock still pins the full resolved set (488 crates)
    /// and stage_verified_vendor interns every pinned `.crate` — build-time-unused cc /
    /// bindgen / clang-sys sources included — as authenticated input. So only the
    /// compiled/linked graph is the smaller, cc-free one; shrinking the interned input
    /// set too would need a committed selected-closure sub-lock. Guard the
    /// feature↔applet coupling here.
    #[test]
    fn uutils_recipe_builds_exactly_the_shipped_farm() {
        let uutils = crate::catalog::lookup("uutils")
            .expect("uutils recipe must be registered in the catalog");
        let feats: std::collections::BTreeSet<&str> = uutils
            .features
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(String::as_str)
            .collect();
        let applets: std::collections::BTreeSet<&str> = UUTILS_APPLETS.iter().copied().collect();
        assert_eq!(
            feats, applets,
            "uutils recipe features must equal UUTILS_APPLETS; drift means a dead \
             /bin symlink or a wasted crate subtree"
        );
        assert_eq!(
            uutils.no_default_features,
            Some(true),
            "uutils must set no_default_features so only the shipped applets build \
             (the default `feat_common_core` pulls ~76 utilities)"
        );
    }

    /// Read a `const NAME: &str = "…";` value out of td-firstboot's own source — the
    /// text the recipe embeds and rustc compiles, so this is what the shipped binary
    /// will actually use rather than a second declaration that could drift.
    fn firstboot_const(name: &str) -> Option<&'static str> {
        const FIRSTBOOT_MAIN_RS: &str = include_str!("../../../td-firstboot/src/main.rs");
        let (_, after) = FIRSTBOOT_MAIN_RS.split_once(&format!("const {name}: &str = \""))?;
        let (value, _) = after.split_once('"')?;
        Some(value)
    }

    /// td-ui's loader and the image must agree on where the outline face is:
    /// the loader names `/etc/fonts/jetbrains-mono-nerd` and a file in it,
    /// and a mismatch shows only as every program drawing with Unifont.
    #[test]
    fn td_ui_reads_the_outline_face_where_the_image_links_it() {
        const FACE_FILE_RS: &str = include_str!("../../../td-ui/src/face_file.rs");
        let constant = |name: &str| {
            FACE_FILE_RS
                .split_once(&format!("pub const {name}: &str = \""))
                .and_then(|(_, after)| after.split_once('"'))
                .map(|(value, _)| value)
        };
        let dir = constant("DIR").unwrap_or_default();
        let entry = IMMUTABLE_ETC
            .iter()
            .find(|entry| format!("/etc/{}", entry.etc) == dir)
            .unwrap_or_else(|| unreachable!("no IMMUTABLE_ETC entry is td-ui's {dir:?}"));
        assert_eq!(
            entry.target,
            format!(
                "{{in:jetbrains-mono-nerd-font}}/{}",
                super::super::jetbrains_mono_nerd_font::DIR
            )
        );
        // A host's copy, where install-fonts puts it.
        assert_eq!(
            constant("INSTALLED"),
            Some(super::super::jetbrains_mono_nerd_font::DATA_DIR)
        );
        // The regular style for every consumer and the other three for
        // td-term.
        for name in ["REGULAR", "BOLD", "ITALIC", "BOLD_ITALIC"] {
            let file = constant(name).unwrap_or_default();
            assert!(
                super::super::jetbrains_mono_nerd_font::FILES.contains(&file),
                "td-ui reads {file:?}, which the font recipe does not ship"
            );
        }
    }

    /// The same agreement for the proportional families: td-ui's Noto
    /// directory is the image's link to noto-fonts' output, its installed
    /// one install-fonts' directory, and every Noto file it names one the
    /// recipe ships.
    #[test]
    fn td_ui_reads_the_proportional_faces_where_the_image_links_them() {
        use super::super::noto_fonts;
        const FACE_FILE_RS: &str = include_str!("../../../td-ui/src/face_file.rs");
        let constant = |name: &str| {
            FACE_FILE_RS
                .split_once(&format!("pub const {name}: &str = \""))
                .and_then(|(_, after)| after.split_once('"'))
                .map(|(value, _)| value)
        };
        let dir = constant("NOTO_DIR").unwrap_or_default();
        let entry = IMMUTABLE_ETC
            .iter()
            .find(|entry| format!("/etc/{}", entry.etc) == dir)
            .unwrap_or_else(|| unreachable!("no IMMUTABLE_ETC entry is td-ui's {dir:?}"));
        assert_eq!(
            entry.target,
            format!("{{in:noto-fonts}}/{}", noto_fonts::DIR)
        );
        assert!(entry.desktop_only);
        assert_eq!(constant("NOTO_INSTALLED"), Some(noto_fonts::DATA_DIR));
        // Every Noto face td-ui names, the four styles of both families.
        let named: Vec<&str> = FACE_FILE_RS
            .split('"')
            .skip(1)
            .step_by(2)
            .filter(|text| text.starts_with("Noto") && text.ends_with(".ttf"))
            .collect();
        assert_eq!(named.len(), noto_fonts::FILES.len());
        for file in named {
            assert!(
                noto_fonts::FILES.iter().any(|(_, name)| *name == file),
                "td-ui reads {file:?}, which noto-fonts does not ship"
            );
        }
    }

    /// The table and td-firstboot are two crates that must agree on four paths, and
    /// nothing in the type system makes them: the image points `/etc` symlinks at
    /// `/var/lib/td/...` while the provisioner independently decides where to write.
    /// Disagree and the symlinks dangle forever — the machine boots, `/etc` looks
    /// right, and every identity file is missing.
    #[test]
    fn firstboot_and_the_mutable_etc_table_agree_on_every_path() {
        assert_eq!(
            firstboot_const("DEFAULT_STATE_DIR"),
            Some(STATE_DIR),
            "td-firstboot writes its state somewhere other than where MUTABLE_ETC points"
        );
        // Each persistent entry's target must be exactly the state dir joined with the
        // relative path td-firstboot declares for it.
        for (name, etc) in [
            ("HOSTNAME", "hostname"),
            ("MACHINE_ID", "machine-id"),
            ("HOST_KEY", "ssh/ssh_host_ed25519_key"),
            ("HOST_KEY_PUB", "ssh/ssh_host_ed25519_key.pub"),
            ("AUTHORIZED_KEYS", "ssh/authorized_keys"),
        ] {
            let relative = firstboot_const(name);
            assert_eq!(
                relative,
                Some(etc),
                "td-firstboot's `{name}` is not the /etc name MUTABLE_ETC uses"
            );
            let entry = MUTABLE_ETC
                .iter()
                .find(|entry| entry.etc == etc)
                .unwrap_or_else(|| unreachable!("MUTABLE_ETC has no entry for {etc}"));
            assert_eq!(
                entry.target,
                format!("{STATE_DIR}/{etc}"),
                "/etc/{etc} points somewhere other than td-firstboot's state dir"
            );
            assert_eq!(
                entry.state,
                State::Persistent,
                "/etc/{etc} is provisioned by td-firstboot into /var, so it cannot be volatile"
            );
        }
        // Every PERSISTENT entry must be one td-firstboot actually creates: a table
        // entry with no provisioner is a symlink that dangles for the life of the
        // machine, which is worse than no entry at all.
        let provisioned = [
            "HOSTNAME",
            "MACHINE_ID",
            "HOST_KEY",
            "HOST_KEY_PUB",
            "AUTHORIZED_KEYS",
        ]
        .iter()
        .filter_map(|name| firstboot_const(name))
        .collect::<Vec<_>>();
        for entry in MUTABLE_ETC.iter().filter(|e| e.state == State::Persistent) {
            assert!(
                provisioned.contains(&entry.etc),
                "/etc/{} is persistent state but nothing in td-firstboot provisions it",
                entry.etc
            );
        }
    }

    #[test]
    fn hostname_startup_reads_the_persistent_choice_and_has_its_applet() {
        assert_eq!(
            hostname::Hostname::parse(SYSTEM.hostname).unwrap().name(),
            SYSTEM.hostname
        );
        let saved = MUTABLE_ETC
            .iter()
            .find(|entry| entry.etc == "hostname")
            .unwrap();
        assert_eq!(saved.state, State::Persistent);
        assert_eq!(saved.target, "/var/lib/td/hostname");
        assert!(include_str!("../../../td-install/src/main.rs")
            .contains("const HOSTNAME_STATE_RELATIVE: &str = \"lib/td/hostname\";"));
        assert_eq!(
            firstboot_const("HOSTNAME_DEFAULT"),
            Some("/etc/hostname-default")
        );
        assert_eq!(firstboot_const("HOSTNAME_PROGRAM"), Some("/bin/hostname"));
        assert!(td_init_applets().contains(&"hostname"));
        assert_eq!(
            unit_key("hostname", "exec").as_deref(),
            Some("/bin/td-firstboot hostname")
        );
        assert!(etc_files(&SYSTEM)
            .unwrap()
            .iter()
            .any(|(path, text, _)| *path == "hostname-default"
                && *text == format!("{}\n", SYSTEM.hostname)));
        assert!(!etc_files(&SYSTEM)
            .unwrap()
            .iter()
            .any(|(path, _, _)| *path == "hostname"));
        assert!(unit_key("bootsuccess", "requires")
            .unwrap()
            .split(',')
            .any(|unit| unit == "hostname"));
    }

    #[test]
    fn the_optional_timezone_link_names_the_installers_persistent_file() {
        let optional: Vec<_> = MUTABLE_ETC
            .iter()
            .filter(|entry| entry.state == State::OptionalPersistent)
            .collect();
        assert_eq!(optional.len(), 2);
        assert_eq!(optional[0].etc, "timezone");
        assert_eq!(optional[0].target, "/var/lib/td/timezone");
        assert_eq!(optional[1].etc, "localtime");
        assert_eq!(optional[1].target, "/var/lib/td/localtime");
        assert!(include_str!("../../../td-install/src/main.rs")
            .contains("const TIMEZONE_STATE_RELATIVE: &str = \"lib/td/timezone\";"));
        let check = build_mutable_etc_check();
        assert!(check.contains("readlink /etc/timezone"));
        assert!(!check.contains("test -f /etc/timezone"));
        assert!(
            build_mutable_state().contains("timezone  optional-persistent  /var/lib/td/timezone")
        );
    }
    /// The table's invariants, including the ones that keep it safe to interpolate
    /// unquoted into `shape_check`'s and `rootcheck`'s generated shell.
    #[test]
    fn mutable_etc_paths_are_shell_safe_and_well_formed() {
        assert!(!MUTABLE_ETC.is_empty());
        for entry in MUTABLE_ETC {
            let etc = entry.etc;
            assert!(
                !etc.is_empty() && !etc.starts_with('/') && !etc.ends_with('/'),
                "/etc/{etc}: the table stores a path RELATIVE to /etc"
            );
            assert!(
                !etc.contains("..") && !etc.contains("//"),
                "/etc/{etc}: a traversal or empty component would escape /etc"
            );
            assert!(
                !etc.starts_with('-') && !etc.contains("/-"),
                "/etc/{etc}: a leading '-' in any component is read as an OPTION by the \
                 `grep`/`test` the generated shell runs on it"
            );
            for (label, path) in [("etc", etc), ("target", entry.target)] {
                assert!(
                    path.bytes().all(
                        |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/')
                    ),
                    "{label} {path:?} has a character that is not safe unquoted in the \
                     generated shell (or that td-builder's ASCII config reader would mangle)"
                );
            }
            assert!(
                entry.target.starts_with('/'),
                "/etc/{etc} must point at an ABSOLUTE path: a relative symlink out of /etc \
                 would resolve against /etc itself"
            );
            let wanted_root = match entry.state {
                // Volatile state must be on the /run tmpfs, which starts every boot
                // empty — that is what makes it volatile rather than merely mutable.
                State::Volatile => "/run/",
                State::Persistent | State::OptionalPersistent => "/var/",
            };
            assert!(
                entry.target.starts_with(wanted_root),
                "/etc/{etc} is {:?} state but points at {} instead of {wanted_root}",
                match entry.state {
                    State::Volatile => "volatile",
                    State::Persistent => "persistent",
                    State::OptionalPersistent => "optional-persistent",
                },
                entry.target
            );
            assert!(
                entry.why.len() > 20,
                "/etc/{etc} needs a real reason it cannot be image content - every hole in \
                 the read-only /etc is an individually reviewed decision"
            );
        }
        // Duplicates would stage two symlinks at one path (last wins) and make the
        // allowlist sweep pass on a name nobody meant to review twice.
        let mut names = mutable_etc_names();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(count, names.len(), "MUTABLE_ETC lists a path twice");
        let mut targets: Vec<&str> = MUTABLE_ETC.iter().map(|e| e.target).collect();
        targets.sort_unstable();
        targets.dedup();
        assert_eq!(
            count,
            targets.len(),
            "two MUTABLE_ETC entries share a target, so one /etc name silently shadows another"
        );
    }

    /// A `MUTABLE_ETC` entry must not collide with generated image config: the same
    /// name cannot be both a regular file in the erofs and a symlink out of it, and
    /// whichever step ran last would decide which — silently.
    #[test]
    fn no_mutable_etc_entry_shadows_a_generated_etc_file() {
        for (generated, _, _) in etc_files(&SYSTEM).unwrap() {
            assert!(
                !mutable_etc_names().contains(&generated),
                "/etc/{generated} is both generated image config and a MUTABLE_ETC entry"
            );
        }
    }

    /// Every immutable-/etc name resolves INTO the store, is staged as a
    /// symlink, and is never also written as a file. The distinction from the
    /// mutable table is the point: those are deliberately dangling, and a
    /// dangling `/etc/terminfo` is a terminal whose child cannot look up its
    /// own TERM — which nothing on the boot path reports, because a program
    /// that cannot resolve TERM just draws badly.
    #[test]
    fn every_immutable_etc_entry_points_into_the_store() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        for entry in IMMUTABLE_ETC {
            let link = format!("{{root}}/real-root/etc/{}", entry.etc);
            assert!(
                entry.target.starts_with("{in:"),
                "/etc/{} does not point into a staged package, so it is not immutable content",
                entry.etc
            );
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::Symlink { target, link: at } if at == &link && target == entry.target
                )),
                "nothing stages /etc/{} as a symlink to {}",
                entry.etc,
                entry.target
            );
            // The target must name a package this image actually STAGES.
            // Pointing INTO the store is only syntax:
            // `{in:busybox-x86-64}/share/foo` satisfies it and would ship a
            // dangling link, busybox being no input of this image at all.
            let input = entry
                .target
                .split_once('}')
                .map(|(head, _)| format!("{head}}}"))
                .unwrap_or_default();
            let staged = steps.iter().any(|step| match step {
                Step::CopyTree { from, dest } => {
                    from == &input && dest == &format!("{{root}}/real-root{input}")
                }
                Step::StageRuntimeClosure { roots, dest } => {
                    roots.contains(&input) && dest == "{root}/real-root"
                }
                _ => false,
            });
            assert!(
                staged,
                "/etc/{} points into {input}, which nothing stages under real-root",
                entry.etc
            );
            // Exactly ONE step may touch the name, whatever its kind. A
            // WriteFile, a MkDir, or a second Symlink with a different target
            // would all be resolved by step ORDER rather than by this table.
            let touching = steps
                .iter()
                .filter(|step| match step {
                    Step::Symlink { link: at, .. } => at == &link,
                    Step::WriteFile { path, .. } | Step::MkDir { path } => path == &link,
                    _ => false,
                })
                .count();
            assert_eq!(
                touching, 1,
                "/etc/{} is staged by {touching} steps, not one",
                entry.etc
            );
            // The two tables must not name the same path: one dangles by
            // design and the other must not, so whichever step ran last would
            // decide which.
            assert!(
                !MUTABLE_ETC.iter().any(|mutable| mutable.etc == entry.etc),
                "/etc/{} is in both the mutable and immutable tables",
                entry.etc
            );
        }
    }

    /// The `/etc` symlink sweep must know about BOTH tables.
    ///
    /// It is not a check that merely skips what it does not recognise: it
    /// counts every symlink under `/etc` and compares the total against a
    /// declared one, so a table it has never heard of does not go unchecked —
    /// it reports the link as unreviewed and fails every system build. That
    /// failure is invisible to `cargo test`, because the sweep is shell that
    /// runs inside the image build, which is why it is asserted here.
    #[test]
    fn the_etc_symlink_sweep_counts_both_tables() {
        let check = shape_check(&TEST_ALLOC, &SYSTEM);
        let names = |table: &[&str]| format!("for a in {}; do", table.join(" "));
        let immutable: Vec<&str> = IMMUTABLE_ETC.iter().map(|entry| entry.etc).collect();
        let mutable = mutable_etc_names();
        assert!(
            check.contains(&names(&immutable)),
            "the sweep's allowlist does not name every IMMUTABLE_ETC entry"
        );
        assert!(
            check.contains(&names(&mutable)),
            "the sweep's allowlist does not name every MUTABLE_ETC entry"
        );
        // Each table is counted against its OWN length rather than a merged
        // total, so a link moving between the tables is still a mismatch.
        assert!(
            check.contains(&format!(r#"[ "$m" = {} ]"#, MUTABLE_ETC.len())),
            "the sweep does not compare the mutable count against MUTABLE_ETC"
        );
        assert!(
            check.contains(&format!(r#"[ "$i" = {} ]"#, IMMUTABLE_ETC.len())),
            "the sweep does not compare the immutable count against IMMUTABLE_ETC"
        );
        assert!(
            check.contains("case $p in .|..|*/.|*/..) continue;; esac"),
            "the directory sweep mistakes each declared directory's `.` and `..` glob \
             entries for undeclared children"
        );
    }

    /// An `IMMUTABLE_ETC` row reaches the shape check as an unquoted
    /// `name=target` word, and its target as a `{in:…}` reference the engine
    /// expands. Both halves must survive that unquoted.
    #[test]
    fn immutable_etc_paths_are_shell_safe_and_well_formed() {
        assert!(!IMMUTABLE_ETC.is_empty());
        let safe = |path: &str| {
            path.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        };
        for entry in IMMUTABLE_ETC {
            let etc = entry.etc;
            assert!(
                !etc.is_empty() && !etc.starts_with('/') && !etc.ends_with('/'),
                "/etc/{etc}: the table stores a path RELATIVE to /etc"
            );
            assert!(
                !etc.starts_with('-') && !etc.contains("/-"),
                "/etc/{etc}: a leading '-' in any component is read as an OPTION by the \
                 `readlink`/`test` the generated shell runs on it"
            );
            assert!(
                !etc.contains("..") && !etc.contains("//"),
                "/etc/{etc}: a traversal or empty component would escape /etc"
            );
            assert!(
                safe(etc),
                "/etc/{etc} is not safe unquoted in the generated shell"
            );
            // The target is a store reference rather than a literal path: the
            // hash a package lands under is not knowable here.
            let rest = entry
                .target
                .strip_prefix("{in:")
                .and_then(|rest| rest.split_once('}'))
                .map(|(input, rest)| {
                    assert!(safe(input), "{input:?} is not a safe input name");
                    rest
                });
            let Some(rest) = rest else {
                panic!(
                    "/etc/{etc} points at {:?}, which is not a {{in:…}} store reference \
                        - an absolute path would name a store hash this file cannot know",
                    entry.target
                );
            };
            assert!(
                rest.starts_with('/') && safe(rest),
                "/etc/{etc}: {rest:?} is not a safe absolute path under the input"
            );
            assert!(
                entry.why.len() > 20,
                "/etc/{etc}: a hole in the read-only /etc is recorded with WHY it exists"
            );
            // The reason is emitted inside a single-quoted `:` no-op, which has
            // no escape for a quote of its own.
            assert!(
                !entry.why.contains('\'') && !entry.why.contains('\n'),
                "/etc/{etc}: the reason would break out of the `:` no-op that carries it"
            );
        }
    }

    /// The terminal is its own static package, packed rather than merely
    /// symlinked, beside its terminfo data package, and both are declared
    /// inputs so their `{in:...}` names resolve.
    #[test]
    fn the_terminal_is_packaged_as_bin_td_term() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        for package in ["td-term", "td-term-terminfo"] {
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::CopyTree { from, dest }
                        if from == &format!("{{in:{package}}}")
                            && dest == &format!("{{root}}/real-root{{in:{package}}}")
                )),
                "{package} must be CopyTree'd into the immutable root"
            );
        }
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::Symlink { target, link }
                    if target == "{in:td-term}/bin/td-term"
                        && link == "{root}/real-root/bin/td-term"
            )),
            "/bin/td-term does not symlink into the staged td-term package"
        );
        assert!(
            !steps.iter().any(|step| matches!(
                step,
                Step::Symlink { target, .. } if target == "{in:td-compositor}/bin/td-term"
            )),
            "the compositor no longer carries a td-term name"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        for package in ["td-term", "td-term-terminfo"] {
            assert!(
                native_inputs.iter().any(|input| input == package),
                "{package} must be a declared native input"
            );
        }
    }

    /// The staged tree must carry one symlink per table entry, with the recorded
    /// target, and the directory to hold it. Asserted on the STEPS, so a table entry
    /// that never became a staging step reds here rather than in a full image build.
    #[test]
    fn every_mutable_etc_entry_is_staged_as_a_symlink() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        for entry in MUTABLE_ETC {
            let link = format!("{{root}}/real-root/etc/{}", entry.etc);
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::Symlink { target, link: at } if at == &link && target == entry.target
                )),
                "nothing stages /etc/{} as a symlink to {}",
                entry.etc,
                entry.target
            );
            // …and NOT as a file: a WriteFile at the same path would win or lose
            // depending on step order.
            assert!(
                !steps.iter().any(|step| matches!(
                    step,
                    Step::WriteFile { path, .. } if path == &link
                )),
                "/etc/{} is written as a regular file as well as symlinked",
                entry.etc
            );
        }
        for dir in etc_dirs(&SYSTEM) {
            let path = format!("{{root}}/real-root/etc/{dir}");
            assert!(
                steps
                    .iter()
                    .any(|step| matches!(step, Step::MkDir { path: at } if at == &path)),
                "/etc/{dir} is never created, so the symlinks it holds cannot be staged"
            );
        }
    }

    /// The sshd service must read its identity and its authorization from per-machine
    /// state, not from image content. Both paths its generated config names have to be
    /// table entries —
    /// otherwise a rebuild is the only way to rotate a host key or grant access, and
    /// every machine booting the image shares both.
    #[test]
    fn the_sshd_service_reads_only_mutable_etc_paths() {
        let exec = unit_key("sshd", "exec").unwrap_or_else(|| unreachable!("no sshd unit"));
        for path in [SSHD_HOST_KEY, SSHD_AUTHORIZED_KEYS] {
            let relative = path
                .strip_prefix("/etc/")
                .unwrap_or_else(|| unreachable!("{path} must be under /etc"));
            assert!(
                mutable_etc_names().contains(&relative),
                "the sshd service reads {path}, which is not a reviewed MUTABLE_ETC entry"
            );
        }
        assert_eq!(
            exec, "/bin/td-sshd -f /run/td-sshd.conf",
            "the service must run td-sshd, which stays in the foreground, against the rendered \
             config"
        );
        // TOKEN-LOGIN.md, "SSH": the login state selects the form; both keep
        // every line and refuse root, and the enforced one admits only the
        // primary. Authentication, forwarding and the suite
        // have no keyword: td-sshd refuses a file naming one (td-ssh/DESIGN.md §5).
        for (form, admission) in [
            (
                ssh_policy::Form::Ordinary,
                &[
                    "PermitRootLogin no",
                    "AllowUsers alice td-admin",
                    "Match User td-admin",
                    "Match User alice",
                ][..],
            ),
            (
                ssh_policy::Form::Enforced,
                &[
                    "PermitRootLogin no",
                    "AllowUsers alice td-admin",
                    "Match User td-admin",
                    "Match User alice",
                ][..],
            ),
        ] {
            let config = ssh_policy::config("alice", form, ssh_policy::Provisioned::No);
            for required in [
                format!("HostKey {SSHD_HOST_KEY}"),
                format!("AuthorizedKeysFile {SSHD_AUTHORIZED_KEYS}"),
                "PermitRootLogin no".into(),
                "LoginGraceTime 30".into(),
                "MaxAuthTries 3".into(),
                "MaxSessions 4".into(),
            ] {
                assert!(
                    config.lines().any(|line| line == required),
                    "the rendered td-sshd policy lost {required:?}"
                );
            }
            let admitted: Vec<&str> = config
                .lines()
                .filter(|line| {
                    ["PermitRootLogin ", "Allow", "Deny", "Match"]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                })
                .collect();
            assert_eq!(admitted, admission, "{form:?}");
            assert!(
                !config.lines().any(|line| line.starts_with("Subsystem ")),
                "td-sshd has no subsystem, and would refuse the whole file"
            );
            assert!(
                config.ends_with(&format!(
                    "\nMatch User alice\n\
                     \tAuthorizedKeysFile {SSHD_SELFTEST_AUTHORIZED_KEYS} .ssh/authorized_keys\n"
                )),
                "the volatile boot key must authorize only the admitted primary account"
            );
        }
    }

    /// The admission step runs once, right after the system's `/run` tmpfs
    /// is mounted and before anything else is written there, so the record
    /// lands only on that tmpfs; its failure is no refusal; `mount-root`,
    /// which leaves the record, runs before it; and sysfs stays mounted
    /// until after it, since td-boot's console mirror reads
    /// `/sys/class/tty/console/active` to reach the VT.
    #[test]
    fn the_admission_record_moves_right_after_the_run_tmpfs() {
        let init = build_deployment_init(&SYSTEM);
        assert_eq!(ADMIT_STEP, "/bin/td-boot admit /sysroot/run || :");
        assert_eq!(
            init.lines()
                .filter(|line| line.contains("td-boot admit"))
                .count(),
            1
        );
        let run = "/bin/mount -t tmpfs -o mode=0755 tmpfs /sysroot/run\n";
        assert!(init.contains(&format!("{run}{ADMIT_STEP}\n")), "{init}");
        let admit = init.find(ADMIT_STEP).expect("admission step");
        let mount_roots: Vec<usize> = init
            .match_indices("/bin/td-boot on-volume mount-root /volume")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(mount_roots.len(), 2);
        assert!(mount_roots.iter().all(|at| *at < admit));
        assert!(admit < init.find("/sysroot/run/td-deployment").expect("deployment"));
        assert!(
            init.contains(&format!("{ADMIT_STEP}\n/bin/umount /sys\n")),
            "{init}"
        );
        assert_eq!(init.matches("/bin/umount /sys\n").count(), 1);
        let sysfs = init
            .find("#!/bin/td-boot initramfs")
            .expect("API filesystem entry");
        assert!(sysfs < admit);
    }

    /// `/etc/os-release` names the commit only once `/run` can hold it and
    /// before the system starts, and its failure is no failed boot.
    #[test]
    fn the_deployment_init_names_its_build_before_entering_the_system() {
        let init = build_deployment_init(&SYSTEM);
        assert_eq!(OS_RELEASE_STEP, "/bin/td-boot os-release /sysroot || :");
        assert_eq!(init.lines().filter(|l| *l == OS_RELEASE_STEP).count(), 1);
        let step = init.find(OS_RELEASE_STEP).expect("build identity step");
        assert!(init.find("tmpfs /sysroot/run").expect("run") < step);
        assert!(step < init.find("/bin/switch_root").expect("pivot"));
        // The selector kexecs a deployment and names nothing.
        assert!(!build_selector_init().contains("os-release"));
        let rootcheck = build_rootcheck(&SYSTEM);
        assert!(rootcheck.contains("': >> /etc/os-release'"));
        assert!(rootcheck.contains("echo \"TD-OS-RELEASE $b\""));
        // The image's own file keeps naming no build.
        assert!(!build_os_release(&SYSTEM).contains("BUILD_ID"));
        assert!(!build_os_release(&SYSTEM).contains("VERSION"));
        for sys in [&SYSTEM, &SERVER] {
            let variant = format!("VARIANT_ID={}", sys.stem);
            assert!(build_os_release(sys).lines().any(|line| line == variant));
        }
    }

    #[test]
    fn primary_server_policy_is_required_before_entering_the_deployment() {
        assert!(!etc_files(&SYSTEM)
            .expect("generated etc")
            .iter()
            .any(|(path, _, _)| *path == "ssh/sshd_config"));
        let init = build_deployment_init(&SYSTEM);
        // td-firstboot publishes the policy and the cutover record itself
        // (TOKEN-LOGIN.md increment 5's A2): no shell redirect truncates
        // the file in place, and a failure stops the boot.
        let render = "/bin/td-firstboot render-primary-sshd /sysroot || exit 1";
        assert_eq!(init.lines().filter(|line| line.trim() == render).count(), 1);
        let at = init
            .find(render)
            .expect("required account-derived server policy");
        // It writes under the volatile run directory and reads the boot ID
        // through /proc, so both are mounted first and /proc stays until it ends.
        assert!(
            init.find("/bin/mount -t tmpfs -o mode=0755 tmpfs /sysroot/run")
                .expect("volatile run")
                < at
        );
        assert!(
            init.find("#!/bin/td-boot initramfs")
                .expect("API filesystem entry")
                < at
        );
        assert!(at < init.find("exec /bin/switch_root").expect("switch"));
        assert!(!init.contains(SSHD_CONFIG), "{init}");
        assert!(!init.contains("td-login-cutover"), "{init}");
        assert_eq!(
            unit_key("sshd", "exec"),
            Some(format!("/bin/td-sshd -f {SSHD_CONFIG}"))
        );
    }

    /// The card is the running compositor's. Boot health opens nothing on
    /// it: a probe taking mastership would contend with the compositor that
    /// holds it, and the card evidence is what the compositor itself prints.
    #[test]
    fn boot_health_leaves_the_card_to_the_compositor() {
        let bootsuccess = build_bootsuccess(&SYSTEM);
        assert!(!bootsuccess.contains("/dev/dri"), "{bootsuccess}");
        assert!(
            !bootsuccess.contains("td-compositor probe-"),
            "{bootsuccess}"
        );
    }

    /// td-ssh/DESIGN.md §9: every profile's root tree holds td-ssh's three names,
    /// each packed with its companion, and nothing left of OpenSSH: no program of
    /// its in /bin or under any store item, whatever that item is called, and no
    /// OpenSSH store item at all.
    #[test]
    fn the_root_tree_holds_td_ssh_and_no_openssh() {
        for sys in [&SYSTEM, &SERVER] {
            let check = shape_check(&TEST_ALLOC, sys);
            assert_eq!(
                check
                    .matches("for pair in ssh:td-ssh ssh-keygen:td-ssh-keygen td-ssh:td-ssh td-ssh-keygen:td-ssh-keygen td-sshd:td-sshd; do")
                    .count(),
                1
            );
            for (name, binary) in SSH_BIN_LINKS {
                assert!(
                    check.contains(&format!("{name}:{binary}")),
                    "{name} -> {binary} is not checked"
                );
            }
            for absent in [
                "\"$root\"/bin/sshd ",
                "\"$root\"/bin/scp ",
                "\"$root\"/bin/sftp ",
                "\"$root\"/bin/sftp-server ",
                "\"$root\"/bin/ssh-add ",
                "\"$root\"/bin/ssh-agent ",
                "\"$root\"/bin/ssh-keyscan ",
                "\"$root\"/bin/ssh-keysign ",
                "\"$root\"/libexec/sshd-session ",
                "\"$root\"/libexec/sshd-auth ",
                "\"$root\"/libexec/sftp-server ",
                "\"$root\"/libexec/ssh-keysign ",
                "\"$store\"/*openssh* ",
                "\"$store\"/*/bin/sshd ",
                "\"$store\"/*/bin/scp ",
                "\"$store\"/*/bin/sftp ",
                "\"$store\"/*/bin/sftp-server ",
                "\"$store\"/*/bin/ssh-add ",
                "\"$store\"/*/bin/ssh-agent ",
                "\"$store\"/*/bin/ssh-keyscan ",
                "\"$store\"/*/bin/ssh-keysign ",
                "\"$store\"/*/libexec/sftp-server ",
                "\"$store\"/*/libexec/ssh-keysign ",
                "\"$store\"/*/libexec/ssh-pkcs11-helper ",
                "\"$store\"/*/libexec/ssh-sk-helper ",
                "\"$store\"/*/libexec/sshd-session ",
                "\"$store\"/*/libexec/sshd-auth;",
            ] {
                assert!(check.contains(absent), "{absent} is not held absent");
            }
            assert!(!check.contains("{in:openssh-x86-64}"));
            assert_eq!(
                check
                    .matches("{in:td-ssh}/lib/debug/bin/$binary.debug")
                    .count(),
                1
            );
        }
        let steps = recipe().steps.unwrap_or_default();
        for (name, binary) in SSH_BIN_LINKS {
            let target = format!("{{in:td-ssh}}/bin/{binary}");
            let link = format!("{{root}}/real-root/bin/{name}");
            assert!(steps.iter().any(|step| matches!(step,
                Step::Symlink { target: t, link: l } if *t == target && *l == link)));
        }
        assert!(steps.iter().any(|step| matches!(step,
            Step::CopyTree { from, dest }
                if from == "{in:td-ssh}" && dest == "{root}/real-root{in:td-ssh}")));
    }

    /// The system ssh_config holds the one setting td-ssh does not compile in.
    #[test]
    fn the_system_ssh_config_is_hashed_known_hosts_alone() {
        assert_eq!(build_ssh_config(), "HashKnownHosts yes\n");
    }

    /// td-ssh/DESIGN.md §9: the marker's evidence comes from the running daemon's
    /// /proc, read while a real connection holds a pre-auth worker open, and no
    /// worker at all, or one outside the jail, fails boot health.
    #[test]
    fn boot_health_reads_a_live_pre_auth_workers_jail() {
        let bootsuccess = build_bootsuccess(&SYSTEM);
        let at = |needle: &str| {
            bootsuccess
                .find(needle)
                .unwrap_or_else(|| panic!("boot health lacks {needle:?}"))
        };
        assert_eq!(bootsuccess.matches(SSHD_JAIL_MARKER).count(), 1);
        assert!(!SSHD_JAIL_MARKER.contains(SSHD_MARKER));
        let refused = at(&format!("echo {ROOT_SSH_REFUSED_MARKER}\n"));
        let asked = at(&format!(
            "SSH_ASKPASS={SSHD_JAIL_PROBE} SSH_ASKPASS_REQUIRE=force /bin/ssh -F /dev/null "
        ));
        let unknown = at("-o StrictHostKeyChecking=ask -o UserKnownHostsFile=/dev/null ");
        let read = at(&format!(
            "jail=$(/bin/td-util cat {SSHD_JAIL_VERDICT} 2>/dev/null)"
        ));
        let none =
            at("'workers=0 '*|'') echo \"td-sshd: no pre-auth worker to read: $jail\"; fail;;");
        let clean = at(
            "*'bad=') ;; *) echo \"td-sshd: a pre-auth worker is not jailed: $jail\"; fail;; esac",
        );
        let marker = at(&format!("echo {SSHD_JAIL_MARKER}\n"));
        assert!(refused < asked && asked < unknown && unknown < read);
        assert!(read < none && none < clean && clean < marker);
        for pinned in [
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}", uid = SSHD_PRIVSEP_UID),
            "Seccomp:\t2".to_string(),
            "NoNewPrivs:\t1".to_string(),
            format!("Gid:\t{gid}\t{gid}\t{gid}\t{gid}", gid = SSHD_PRIVSEP_GID),
            format!("Groups:\t{gid} \n", gid = SSHD_PRIVSEP_GID),
            format!("[ \"$root\" = {SSHD_PRIVSEP_PATH} ] || bad="),
            "/bin/td-util readlink \"${f%/status}/root\"".to_string(),
        ] {
            assert!(bootsuccess.contains(&pinned), "{pinned:?}");
        }
        // Worker and signer alike take this jail: it is every uid-995 process, and the
        // chroot's path is the daemon's own.
        let jail = include_str!("../../../td-ssh/src/server/jail.rs");
        assert!(jail.contains(&format!(
            "pub const PRIVSEP_PATH: &str = \"{SSHD_PRIVSEP_PATH}\";"
        )));
        // Only a reading that stays bad is a failure; none at all fails at once.
        let rescan = at(&format!(
            "while [ -n \"$bad\" ] && [ \"$tries\" -lt {SSHD_JAIL_RESCANS} ]; do"
        ));
        assert!(rescan < asked);
        assert!(bootsuccess[rescan..asked].contains("/bin/td-util sleep 1; scan;"));
        assert!(
            bootsuccess.contains(&format!("/bin/chmod 0700 {SSHD_JAIL_PROBE} || fail")),
            "the probe is root's alone: root runs it"
        );
    }

    /// The seeded root key is refusal evidence, not an administrative path; the primary's volatile
    /// key still logs in.
    #[test]
    fn boot_health_proves_root_refused_and_the_primary_admitted() {
        let bootsuccess = build_bootsuccess(&SYSTEM);
        assert!(!bootsuccess.contains("TD-OPENSSH-ADMIN-ROUNDTRIP"));
        let at = |needle: &str| {
            bootsuccess
                .find(needle)
                .unwrap_or_else(|| panic!("boot health lacks {needle:?}"))
        };
        let gate = at("if [ \"$refusal_fixture\" = 1 ]; then");
        let key = at(&format!(
            "/bin/td-util test -f {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} || fail"
        ));
        let locked = at(&format!(
            "/bin/grep -q -x -F '{ROOT_PASSWD_LINE}' /etc/passwd || \
             {{ echo \"td-login: root's password field is not locked\"; fail; }}"
        ));
        let verbose = at(&format!(
            "/bin/ssh -F /dev/null -v -i {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} "
        ));
        let login = at("root@127.0.0.1 /bin/echo TD-ROOT-SSH-ADMITTED 2>&1); rootssh_status=$?");
        // Refused means the client offered the seeded key and the daemon then
        // denied it: ssh's own 255, the key's offer, then the publickey denial,
        // in that order. A connection failure offers nothing, and a key the
        // client could not load is never offered.
        let refused = at(&format!(
            "[ \"$rootssh_status\" = 255 ] || \
             {{ echo \"td-ssh: root login was not refused: $rootssh\"; fail; }}\n\
             case \"$rootssh\" in \
             *'Offering public key: {QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY} ED25519 \
             {ROOT_SSH_REFUSAL_KEY_FINGERPRINT}'*'Permission denied (publickey)'*) ;; \
             *) echo \"td-ssh: the root key was not offered and then refused: $rootssh\"; \
             fail;; esac\n\
             echo {ROOT_SSH_REFUSED_MARKER}\n"
        ));
        // A listing rather than a path test, so a dangling link counts and no
        // script names the retired path; `sh` is the listing's control.
        let su = at(&format!(
            "bin=$(/bin/ls -1 -A /bin) || fail\n\
             /bin/td-util printf '%s\\n' \"$bin\" | /bin/grep -q -x -F sh || \
             {{ echo \"td-login: the /bin listing lacks sh\"; fail; }}\n\
             if /bin/td-util printf '%s\\n' \"$bin\" | /bin/grep -q -x -F su; then \
             echo \"td-login: /bin lists su\"; fail; fi\n\
             echo {SU_ABSENT_MARKER}; fi\n"
        ));
        assert!(
            gate < key
                && key < locked
                && locked < verbose
                && verbose < login
                && login < refused
                && refused < su
        );
        assert_eq!(bootsuccess.matches(ROOT_SSH_REFUSED_MARKER).count(), 1);
        assert_eq!(bootsuccess.matches(SU_ABSENT_MARKER).count(), 1);
        assert!(
            bootsuccess.contains(&format!("{AUTOTEST_CMDLINE_TOKEN}) refusal_fixture=1")),
            "only an explicit QEMU autotest boot may expect the disposable root fixture"
        );
        assert!(
            !bootsuccess.contains(SSHD_AUTHORIZED_KEYS)
                && !bootsuccess.contains(SSHD_AUTHORIZED_KEYS_STATE),
            "boot health must never read, append, replace, or remove live authorization state"
        );
        assert!(
            bootsuccess.contains("\"$USER@127.0.0.1\" /bin/echo TD-SSH-ROUNDTRIP"),
            "the volatile primary-account Match override also needs a successful login"
        );
        assert!(
            !bootsuccess.contains(&format!(
                "/bin/chown {UI_UID}:{UI_GID} /run/td-ssh-selftest.pub"
            )),
            "the tester must not be able to rewrite the file that authorizes it"
        );
        assert!(
            bootsuccess.contains(&format!("/bin/chown 0:0 {SSHD_SELFTEST_AUTHORIZED_KEYS}"))
                && bootsuccess
                    .contains(&format!("/bin/chmod 0644 {SSHD_SELFTEST_AUTHORIZED_KEYS}")),
            "the tester authorization must stay root-owned but be readable after \
             td-sshd reads it"
        );
    }

    /// td-firstboot mints the per-machine identity, so it must be ordered BEFORE
    /// everything that reads or checks what it writes.
    ///
    /// This used to compare line positions in the inittab, because "sysinit runs in
    /// table order" made position the whole guarantee. It is now a declared edge, and
    /// the transitive form is what matters: sshd is ordered behind the identity whether
    /// it names td-firstboot directly or reaches it through netup and rootcheck.
    #[test]
    fn firstboot_provisions_before_anything_reads_the_identity() {
        for (label, later) in [
            // rootcheck asserts the identity is readable THROUGH the /etc symlinks.
            ("rootcheck", "rootcheck"),
            // td-netd writes the volatile /run targets; ordering here is only about
            // keeping the identity ahead of the network coming up.
            ("netup", "netup"),
            // sshd's immutable config names the host key and authorized_keys.
            ("sshd", "sshd"),
        ] {
            assert!(
                ordered_before("td-firstboot", later),
                "{label} is not ordered after td-firstboot, so it can run before the \
                 identity it reads has been minted"
            );
        }
        assert_eq!(
            unit_key("td-firstboot", "type").as_deref(),
            Some("oneshot"),
            "td-firstboot must be a oneshot: a daemon releases its dependents when it \
             SPAWNS, and the identity is not minted until it EXITS"
        );
    }

    #[test]
    fn uutils_expansion_is_shipped_and_behavior_probed() {
        let mut probed = std::collections::BTreeSet::new();
        for probe in UUTILS_BEHAVIOR_PROBES {
            let applet = probe.applet();
            assert!(
                UUTILS_APPLETS.contains(&applet),
                "probed applet '{applet}' is not shipped in the uutils /bin farm"
            );
            assert!(
                probed.insert(applet),
                "uutils applet '{applet}' has duplicate behavior probes"
            );
        }

        let bootsuccess = build_bootsuccess(&SYSTEM);
        let mut rendered_probes = String::new();
        for probe in UUTILS_BEHAVIOR_PROBES {
            let applet = probe.applet();
            let segment = uutils_behavior_probe(probe);
            rendered_probes.push_str(&segment);
            assert!(
                !segment.contains('\''),
                "the /bin/{applet} probe would break the enclosing single-quoted /bin/sh -c script"
            );
            assert!(
                bootsuccess.contains(&segment),
                "the health target does not carry the generated /bin/{applet} probe"
            );
            if let UutilsProbe::Output { args, expected, .. } = probe {
                for (label, value) in [("argument", *args), ("expected output", *expected)] {
                    assert!(
                        value.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'/' | b'-' | b'.' | b'_')
                        }),
                        "/bin/{applet} {label} is not a shell-literal-safe token: {value:?}"
                    );
                }
            }
        }
        for (contract, expected) in [
            (
                "basename exact output",
                "if o=$(/bin/basename /tmp/td-uutils-probe/source 2>&1); then \
                 [ \"$o\" = \"source\" ]",
            ),
            (
                "dirname exact output",
                "if o=$(/bin/dirname /tmp/td-uutils-probe/source 2>&1); then \
                 [ \"$o\" = \"/tmp/td-uutils-probe\" ]",
            ),
            ("true zero status", "/bin/true ||"),
            ("false captured status", "o=$(/bin/false 2>&1); s=$?;"),
            (
                "false exact status and output",
                "if [ \"$s\" != 1 ] || [ -n \"$o\" ]; then",
            ),
            ("printenv exact lookup", "/bin/printenv TD_UUTILS_PROBE"),
            (
                "hard-link creation",
                "/bin/link /tmp/td-uutils-probe/source /tmp/td-uutils-probe/hard",
            ),
            (
                "hard link is not a symlink",
                "if [ -h /tmp/td-uutils-probe/hard ]; then",
            ),
            (
                "hard-link identity",
                "if o=$(/bin/cat /tmp/td-uutils-probe/hard 2>&1); then \
                 if [ \"$o\" = td-uutils-after ]; then h=1",
            ),
            ("unlink removal", "/bin/unlink /tmp/td-uutils-probe/hard"),
            (
                "unlink entry absence",
                "if [ -e /tmp/td-uutils-probe/hard ] || \
                 [ -h /tmp/td-uutils-probe/hard ]; then",
            ),
            (
                "unlink source preservation",
                "if o=$(/bin/cat /tmp/td-uutils-probe/source 2>&1); then \
                 [ \"$o\" = td-uutils-after ]",
            ),
        ] {
            assert!(
                bootsuccess.contains(expected),
                "the uutils probe does not enforce {contract}"
            );
        }
        let link = UUTILS_BEHAVIOR_PROBES
            .iter()
            .position(|probe| matches!(probe, UutilsProbe::Link));
        let unlink = UUTILS_BEHAVIOR_PROBES
            .iter()
            .position(|probe| matches!(probe, UutilsProbe::Unlink));
        assert!(
            matches!((link, unlink), (Some(link), Some(unlink)) if link < unlink),
            "the link probe must create the hard link before unlink consumes it"
        );
        let gated_probes = format!(
            "if {PRIMARY_PROBE_LAUNCHER} /bin/sh -c \
             'u=1; h=0; o=; m=; /bin/cat /etc/os-release >/dev/null 2>&1 || \
             {{ echo \"uutils: /bin/cat failed\"; u=0; }}; \
             /bin/rm -rf /tmp/td-uutils-probe; \
             /bin/mkdir /tmp/td-uutils-probe || \
             {{ echo \"uutils: /bin/mkdir could not create probe directory\"; u=0; }}; \
             {rendered_probes}/bin/rm -rf /tmp/td-uutils-probe || \
             {{ echo \"uutils: /bin/rm could not remove probe directory\"; u=0; }}; \
             [ \"$u\" = 1 ]'; then \
             [ \"$mu\" = 1 ] || {{ echo {UUTILS_RUNTIME_MARKER}; mu=1; }}; \
             else healthy=0; fi;"
        );
        assert!(
            bootsuccess.contains(&gated_probes),
            "the complete unprivileged behavior probe must gate the uutils marker"
        );
    }

    /// The inittab must respawn `tty-session` (not a bare getty), run `rootcheck` at
    /// sysinit (the read-only-root self-check), and `tty-session` must ask init to reboot
    /// after the login flow — the "exit / Ctrl-D powers off the VM" path. A refactor that
    /// reverts the inittab to a bare getty, drops rootcheck, or drops the reboot would
    /// silently strip a guarantee; red it here.
    #[test]
    fn exit_powers_off_and_rootcheck_runs() {
        let inittab = build_inittab(&SYSTEM);
        // These moved out of the inittab and into the unit table; each must still be
        // there, running the same command, or the cutover dropped a job.
        for (unit, exec) in [
            ("greeter", "/etc/tty-session"),
            ("rootcheck", "/etc/rootcheck"),
            ("netup", "/etc/netup"),
            ("bootsuccess", "/etc/bootsuccess"),
            ("bootfail", "/etc/bootfail"),
        ] {
            assert_eq!(
                unit_key(unit, "exec").as_deref(),
                Some(exec),
                "the {unit} unit must run {exec}"
            );
        }
        assert_eq!(
            unit_key("greeter", "tty").as_deref(),
            Some("ttyS0"),
            "the greeter must be handed ttyS0, as `ttyS0::respawn:` did"
        );
        // td-init supervises with no signals, so an inittab action it does not implement is
        // not "inert" — it is a line PID 1 reports as unsupported on every boot, and (for
        // `shutdown`) a teardown silently never run. shape_check dry-runs this table through
        // the real parser; this catches the same thing without a target build.
        const SUPPORTED_ACTIONS: &[&str] = &["sysinit", "wait", "once", "respawn"];
        for line in inittab
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        {
            let mut fields = line.splitn(4, ':');
            let action = fields.nth(2).unwrap_or("");
            assert!(
                SUPPORTED_ACTIONS.contains(&action),
                "inittab line {line:?} uses action '{action}', which td-init does not \
                 implement - it supervises with NO signals, so `ctrlaltdel`/`shutdown`/\
                 `restart` have nothing to trigger them. Teardown belongs in /etc/tty-session"
            );
        }
        let session = build_tty_session();
        // getty must gate the reboot (`&&`), so a FAILED session respawns rather than tearing
        // a live system down and masking a broken greeter as a clean exit-0 shutdown. This is
        // the only thing keeping "the greeter never started" and "the user logged out"
        // distinguishable.
        assert!(
            session.contains("/bin/getty ")
                && session.contains("-l /etc/autologin ")
                && session.contains("&& exec /bin/td-svc reboot")
                && !session.contains("reboot -f"),
            "tty-session must run getty (autologin at /etc/autologin) then, only on success, \
             ask td-svc to reboot, while a failed login retries"
        );
        // The wrapper must not tear the system down itself: td-svc owns the ordered teardown,
        // and a second copy of that sequence here would reset the machine with services still
        // running.
        assert!(
            !session.contains("/etc/shutdown"),
            "the greeter wrapper must delegate the teardown to td-svc, not inline /etc/shutdown"
        );
        // td-svc's own diagnostics must reach /dev/console, not the hung-up tty. This runs
        // AFTER the greeter shell — the ttyS0 session leader — exited, so the kernel has
        // vhangup'd that terminal and writes through the inherited descriptor return EIO.
        // Without this a refused or unreachable control socket is silent and the machine just
        // sits there. Observed as a reboot with no output at all, not theorised.
        assert!(
            session.contains("exec /bin/td-svc reboot >/dev/console 2>&1"),
            "the reboot client must write to /dev/console, not the hung-up tty it inherits \
             from the ended login session - otherwise its errors go to a descriptor returning \
             EIO and a greeter that cannot reach td-svc looks like a hang with no explanation"
        );
        let shutdown = build_shutdown(&SYSTEM);
        let var_unmount = "/bin/umount /var || {";
        assert!(
            shutdown.contains("/bin/td-init sync || {")
                && shutdown.contains(var_unmount)
                && shutdown.contains("/bin/umount -a -r --exclude /run || {")
                && shutdown.contains("/bin/td-util test \"$ok\" = 1")
                && shutdown.contains(SYSTEM_SHUTDOWN_MARKER),
            "the teardown must attempt every safety step and emit its marker only when all pass"
        );
        assert_eq!(shutdown.matches(var_unmount).count(), 1);
        for release in [
            "/bin/td-authd release-grant-views || {",
            "/bin/td-authd release-portal-files || {",
            "/bin/td-authd release-portal-handoff || {",
        ] {
            assert_eq!(shutdown.matches(release).count(), 1, "{release}");
            assert!(
                shutdown.find(release) < shutdown.find(var_unmount),
                "{release} must precede unmounting /var"
            );
        }
        // Init mounts nothing at the human's Downloads, so shutdown unmounts
        // only /var and then everything else: the views above are released
        // by td-authd, and no other umount names a path of its own.
        assert_eq!(
            shutdown.matches("/bin/umount ").count(),
            2,
            "shutdown must unmount only /var and the final sweep"
        );
    }

    #[test]
    fn the_live_branches_run_in_order_and_only_on_their_handoffs() {
        let selector = build_selector_init();
        let at = |text: &str, needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?}"))
        };
        // The selector branches on the provisioned marker, before the
        // installed exec, and never on the command line.
        let marker = format!("test -e /{}", td_boot_protocol::LIVE_MEDIA_MARKER_PATH);
        assert!(
            at(&selector, &marker) < at(&selector, "td-boot live-boot /media")
                && at(&selector, "td-boot live-boot /media")
                    < at(&selector, "td-boot on-volume boot /volume")
        );
        assert!(!selector.contains("td.live"));

        let init = build_deployment_init(&SYSTEM);
        let live = at(&init, "if /bin/td-util test -n \"$live\"; then");
        let order = [
            "mknod /dev/loop0 b 7 0",
            "if /bin/td-util test -n \"$live\"; then",
            "live boot without a td.volume handoff",
            "/bin/td-boot live-root /media \"$deployment\" /dev/loop0",
            "/bin/td-boot live-seed /media \"$deployment\" /live-seed",
            "/bin/mkfs.btrfs --quiet --uuid \"$volume\" --label td-system --rootdir /live-seed",
            "--subvol rw:@var /dev/ram0",
            "/bin/td-boot on-volume mount-root /volume\nelse",
            "/bin/td-boot root-loop /volume",
            "mount -t erofs -o ro /dev/loop0 /sysroot",
            "mount -t tmpfs -o mode=0755 tmpfs /sysroot/run",
            "mount -o move /volume /sysroot/run/td-volume",
            "/bin/mount -o move /media /sysroot/run/td-media",
        ];
        for pair in order.windows(2) {
            assert!(at(&init, pair[0]) < at(&init, pair[1]), "{pair:?}");
        }
        assert!(at(&init, "td.live=1) live=1") < live);
        // The medium moves only on a live boot.
        let media = at(&init, "/bin/mount -o move /media");
        let guard = init
            .get(..media)
            .and_then(|head| head.rfind("if /bin/td-util test -n \"$live\"; then"))
            .unwrap();
        let branch = init.get(guard..media).unwrap();
        assert!(
            branch.lines().all(|line| !matches!(
                line.split_whitespace()
                    .next()
                    .map(|w| w.trim_end_matches(';')),
                Some("fi" | "else" | "elif")
            )),
            "{branch}"
        );
    }

    /// A `td.feed=` token's value reaches td-app's boot endpoint on the
    /// fresh /run, root-owned and world-readable, only on an autotest boot
    /// (the oracles'), and a second token refuses the boot; td-net checks
    /// the value.
    #[test]
    fn a_boot_feed_token_becomes_td_apps_endpoint() {
        let init = build_deployment_init(&SYSTEM);
        let token = td_engine::flathub_app::BOOT_FEED_TOKEN;
        assert!(init.contains(&format!("feed_seen=1; feed=${{word#{token}}} ;;")));
        assert!(init.contains(&format!("{token}*) /bin/td-util test -z \"$feed_seen\"")));
        assert!(init.contains(&format!("{}) autotest=1 ;;", AUTOTEST_CMDLINE_TOKEN)));
        let write = format!("/bin/td-util printf '%s' \"$feed\" > /sysroot{BOOT_FEED}\n");
        let guard =
            "if /bin/td-util test -n \"$feed\" && /bin/td-util test -n \"$autotest\"; then\n";
        let at = |needle: &str| init.find(needle).unwrap();
        assert!(at("mount -t tmpfs -o mode=0755 tmpfs /sysroot/run") < at(guard));
        // The string continuation drops indentation: the write is the
        // guard's first line.
        assert_eq!(at(guard) + guard.len(), at(&write));
        assert!(init.contains(&format!("/bin/td-util chmod 0644 /sysroot{BOOT_FEED}\n")));
        assert_eq!(init.matches(BOOT_FEED).count(), 2);
    }

    /// An ordinary boot starts no terminal or application and installs nothing:
    /// the init marks every boot without the autotest token, and every live
    /// one, as on demand, and Firefox and the oracles' installs name that
    /// mark. An oracle's boot installs through root's application-cache
    /// operation, the path td-software's Install takes, then drives that
    /// path from the control socket, then starts Firefox
    /// (applications/updates.md#flathub-applications, td-software/DESIGN.md §6.4).
    #[test]
    fn ordinary_boots_start_the_applications_on_demand() {
        let init = build_deployment_init(&SYSTEM);
        let guard =
            "if /bin/td-util test -z \"$autotest\" || /bin/td-util test -n \"$live\"; then\n";
        let write =
            format!("/bin/td-util printf 'on-demand\\n' > /sysroot{APPLICATIONS_ON_DEMAND}\n");
        let at = |needle: &str| init.find(needle).unwrap();
        assert!(at("mount -t tmpfs -o mode=0755 tmpfs /sysroot/run") < at(guard));
        assert_eq!(at(guard) + guard.len(), at(&write));
        assert!(init.contains(&format!(
            "/bin/td-util chmod 0644 /sysroot{APPLICATIONS_ON_DEMAND}\n"
        )));
        for (unit, name) in [("firefox-fetch", FIREFOX_NAME)] {
            assert_eq!(
                unit_key(unit, "exec"),
                Some(format!(
                    "/bin/td-authd application-cache {UI_UID} {name} install"
                ))
            );
            assert_eq!(unit_key(unit, "console").as_deref(), Some("yes"));
            assert_eq!(
                unit_key(unit, "log"),
                Some(format!("/var/log/svc/{unit}.log"))
            );
            assert_eq!(unit_key(unit, "type").as_deref(), Some("oneshot"));
            assert_eq!(
                unit_key(unit, "unless-exists").as_deref(),
                Some(APPLICATIONS_ON_DEMAND)
            );
            assert_eq!(
                unit_key(unit, "timeout"),
                Some(svc_timeouts::APPLICATION_FETCH.to_string())
            );
        }
        assert_eq!(
            unit_key("firefox", "unless-exists").as_deref(),
            Some(APPLICATIONS_ON_DEMAND)
        );
        assert!(unit_after("firefox").contains(&"firefox-fetch".to_string()));
        // The terminal, applications and workspace switches run at boot only
        // on an oracle's. Ordinary sessions open windows from the launcher.
        // Evidence keeps the live gate and exits 0 without the autotest token,
        // so a skipped window settles it.
        for unit in [
            "terminal",
            "applications-workspace",
            "mail",
            "news",
            "web",
            "shell-workspace",
        ] {
            assert_eq!(
                unit_key(unit, "unless-exists").as_deref(),
                Some(APPLICATIONS_ON_DEMAND),
                "{unit}"
            );
        }
        for unit in [
            "mail-evidence",
            "news-evidence",
            "web-evidence",
            "placement-evidence",
        ] {
            assert_eq!(
                unit_key(unit, "unless-exists").as_deref(),
                Some(LIVE_MEDIUM),
                "{unit}"
            );
            assert!(
                unit_key(unit, "exec").is_some_and(|exec| exec.contains(&format!(
                    "*\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac;"
                ))),
                "{unit}"
            );
        }
        // td-software's request path runs after the install and before
        // Firefox, under the autotest token alone, as the human through the
        // control socket, and prints its marker only on root's report of
        // that install's success.
        let software = unit_key("software-evidence", "exec").unwrap_or_default();
        assert!(software.contains(&format!(
            "*\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;;"
        )));
        for request in ["install", "status"] {
            assert!(software.contains(&format!(
                "/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} {request} {FIREFOX_NAME}"
            )));
        }
        assert!(software.contains(
            "*\"operation=none\"*\"last=install\"?\"ok\"*\"record=current\"*\"current=\"[0-9]*) store="
        ));
        // Before the marker: the runtime is in the runtime store, read
        // through root's operation, and Firefox's cache deploys exactly one
        // commit, its application's.
        assert!(software.contains(&format!(
            "store=$(/bin/td-authd runtime-cache {FIREFOX_RUNTIME} status 2>&1); case \"$store\" in *\"kind=runtime\"*\"current=\"[0-9]*) :;;"
        )));
        assert!(software.contains(&format!(
            "deploys=$(/bin/ls -1 -A {FIREFOX_DEPLOYS} 2>&1); case \"$deploys\" in \"\"|*[!0-9a-f]*) "
        )));
        assert!(software.contains(&format!(
            "exit 1;; esac; /bin/echo {TD_SOFTWARE_INSTALL_MARKER}; exit 0;;"
        )));
        let firefox = td_engine::flathub_app::flathub_source(FIREFOX_NAME).unwrap();
        assert_eq!(FIREFOX_RUNTIME, firefox.runtime.name);
        assert_eq!(
            FIREFOX_DEPLOYS,
            format!(
                "/var/lib/td/applications/65536/{}/{}",
                td_engine::flathub_app::CACHE_DIR,
                td_engine::flathub_app::DEPLOY
            )
        );
        assert_eq!(
            unit_key("software-evidence", "unless-exists").as_deref(),
            Some(APPLICATIONS_ON_DEMAND)
        );
        assert_eq!(
            unit_key("software-evidence", "timeout"),
            Some(svc_timeouts::SOFTWARE_EVIDENCE.to_string())
        );
        assert!(unit_after("software-evidence").contains(&"firefox-fetch".to_string()));
        assert!(unit_after("firefox").contains(&"software-evidence".to_string()));
        // Every way out but the token's absence says why on the console.
        assert!(software.contains("software-evidence: the install failed: %s\\n"));
        assert!(software.ends_with(
            "/bin/td-util printf \"software-evidence: no install record after %s polls: %s\\n\" \"$n\" \"$last\"; exit 1'"
        ));
        assert!(!software.contains("/dev/null"));
        // Its polls stop at a deadline on uptime, inside the unit's bound.
        assert!(software.contains(&format!(
            "read up rest </proc/uptime; end=$((${{up%%.*}}+{SOFTWARE_EVIDENCE_WAIT_SECS}));"
        )));
        // The grant request path: a grant asked as the human through the
        // control socket before Firefox's launch, which publishes it; its
        // view checked after, then revoked and listed without it.
        let request = unit_key("grant-request", "exec").unwrap_or_default();
        let evidence = unit_key("grant-evidence", "exec").unwrap_or_default();
        for exec in [&request, &evidence] {
            assert!(exec.contains(&format!(
                "*\" {AUTOTEST_CMDLINE_TOKEN} \"*) :;; *) exit 0;; esac;"
            )));
            assert!(!exec.contains("/dev/null"));
        }
        assert!(request.contains(&format!(
            "/bin/td-login exec-primary -- /bin/mkdir -p -m 0700 \"$home/{GRANT_EVIDENCE_DIRECTORY}\""
        )));
        assert!(request.contains(&format!(
            "/bin/td-login exec-primary -- /bin/td-ctl --socket {CONTROL_SOCKET} grant application {FIREFOX_NAME} ro {GRANT_EVIDENCE_DIRECTORY} 2>&1); case \"$granted\" in added|unchanged) break;;"
        )));
        assert!(request.contains(&format!(
            "while [ \"$n\" -lt {GRANT_REQUEST_ATTEMPTS} ]; do"
        )));
        assert!(request.contains(&format!(
            "case \"$listed\" in *\"ro\"?\"{GRANT_EVIDENCE_DIRECTORY}\"*) exit 0;; esac;"
        )));
        // Each attempt is bounded at the control socket's 5 seconds and a
        // second's sleep; then the final listing, another 5, and a second
        // for the home's lookup and the directory.
        assert!(GRANT_REQUEST_ATTEMPTS * 6 + 5 + 1 <= svc_timeouts::GRANT_REQUEST);
        // grant-evidence: two local reads, then a revoke and a listing at 5
        // seconds each.
        assert!(5 + 5 + 5 <= svc_timeouts::GRANT_EVIDENCE);
        assert!(evidence.contains(&format!(
            "\"^([0-9]+)\\tro\\t{GRANT_EVIDENCE_DIRECTORY}$\" {FIREFOX_GRANT_VIEWS}/manifest"
        )));
        assert!(evidence.contains(&format!(
            "{FIREFOX_GRANT_VIEWS}/$view ro,[^ ]*idmapped\" /proc/self/mountinfo"
        )));
        assert!(evidence.contains(&format!(
            "td-ctl --socket {CONTROL_SOCKET} revoke application {FIREFOX_NAME} {GRANT_EVIDENCE_DIRECTORY} 2>&1); [ \"$revoked\" = revoked ]"
        )));
        assert!(evidence.contains(&format!(
            "case \"$listed\" in *\"{GRANT_EVIDENCE_DIRECTORY}\"*) :;; *\"rw\"?\"Downloads\"*) /bin/echo {TD_GRANT_REQUEST_MARKER}; exit 0;; esac;"
        )));
        assert_eq!(
            FIREFOX_GRANT_VIEWS,
            format!("{}/65536", td_engine::workload_grants::VIEW_ROOT)
        );
        assert!(
            td_engine::workload_grants::validate_path(GRANT_EVIDENCE_DIRECTORY.as_bytes()).is_ok()
        );
        for (unit, timeout) in [
            ("grant-request", svc_timeouts::GRANT_REQUEST),
            ("grant-evidence", svc_timeouts::GRANT_EVIDENCE),
        ] {
            assert_eq!(
                unit_key(unit, "unless-exists").as_deref(),
                Some(APPLICATIONS_ON_DEMAND)
            );
            assert_eq!(unit_key(unit, "timeout"), Some(timeout.to_string()));
        }
        assert!(unit_after("firefox").contains(&"grant-request".to_string()));
        assert_eq!(unit_after("grant-evidence"), ["firefox"]);
    }

    /// The first pass must select through td-boot. The selected pass must bind
    /// root.erofs through td-boot, mount persistent @var, leave `/etc`
    /// untouched, and `exec switch_root` so the pivot inherits PID 1.
    #[test]
    fn distinct_initramfses_select_then_mount_persistent_state() {
        let selector = build_selector_init();
        let init = build_deployment_init(&SYSTEM);
        assert!(
            selector.contains("exec /bin/td-boot on-volume boot /volume")
                && selector.starts_with("#!/bin/td-boot initramfs\n")
                && !selector.contains("root-loop")
                && init.contains("root-loop")
                && !init.contains("td-boot boot"),
            "the direct-boot selector and selected-deployment initramfs must be structurally distinct"
        );
        // Fail-safe: abort on the first mount failure instead of switch_rooting
        // into a partial system.
        assert!(
            selector.contains("\nset -e\n") && init.contains("\nset -e\n"),
            "both initramfs phases must fail closed"
        );
        assert!(
            selector.contains("\nset -f\n")
                && init.contains("\nset -f\n")
                && init.contains("duplicate td.deployment handoff")
                && init.contains("missing td.deployment handoff"),
            "both initramfses must disable globbing and the selected phase must require one handoff"
        );
        assert!(
            init.contains("/bin/td-boot root-loop /volume")
                && init.contains("mount -t erofs -o ro /dev/loop0 /sysroot"),
            "the selected pass must bind the reverified root to a read-only loop device"
        );
        assert!(
            init.contains("td-boot on-volume mount-var /sysroot/var")
                && init.contains("td-boot on-volume mount-root /volume")
                && !init.contains("/dev/vda")
                && !selector.contains("/dev/vda")
                && init.contains("mount -t tmpfs -o mode=0755 tmpfs /sysroot/run")
                && init.contains("tmpfs /sysroot/tmp")
                && init.contains("rm -rf /sysroot/var/run")
                && init.contains("ln -s /run /sysroot/var/run"),
            "stage-1 init must mount persistent @var, keep runtime state volatile, and link /var/run into /run"
        );
        assert!(
            !init.lines().any(|line| {
                line.contains("-t tmpfs") && line.trim_end().ends_with(" /sysroot/var")
            })
                && !init.contains("-t overlay")
                && !init.contains(" /sysroot/etc"),
            "init issues no /etc mount; td-firstboot alone publishes the three read-only account file binds"
        );
        assert!(
            init.contains("mount -o move /volume /sysroot/run/td-volume")
                && init.contains("printf '%s\\n' \"$deployment\" > /sysroot/run/td-deployment")
                && init.contains("chmod 0600 /sysroot/run/td-deployment")
                && !init.contains("/bin/umount /proc")
                && init.contains("/bin/umount /dev"),
            "the selected id must be handed to the real root before the verified backing volume moves below it"
        );
        assert!(
            init.contains("/sysroot/var/home"),
            "stage-1 init must create the shared home-state directory"
        );
        for user in SYSTEM.users {
            let path = format!("/sysroot/var{}", user.home);
            if gets_generic_persistent_home_setup(user) && user.uid != UI_UID {
                assert!(
                    init.contains(&path),
                    "stage-1 init must create state directory {path} before switch_root"
                );
                // Whole lines: the Downloads lines beneath the home start with
                // the same words and must not answer for it.
                let chmod = format!("chmod 0700 {path}\n");
                assert!(
                    init.contains(&chmod),
                    "stage-1 init must make application home {path} private"
                );
                // The home is the user's before sysinit: td-firstboot provisions
                // into it and refuses one the user does not own.
                let chown = format!("chown {}:{} {path}\n", user.uid, user.gid);
                assert!(
                    init.contains(&chown),
                    "stage-1 init must hand application home {path} to its user"
                );
                assert!(
                    init.find(&chown) < init.find(&chmod),
                    "the hand-over precedes the mode, as the Downloads setup does"
                );
            } else if user.uid == UI_UID {
                assert!(init.contains(
                    "primary_home=$(/bin/td-firstboot prepare-primary-profile /sysroot)"
                ));
                assert!(!init.contains(&path));
            } else if user.uid == 0 {
                assert!(init.contains("/sysroot/var/root"));
            } else {
                assert!(user.service_only || user.uid == ADMIN_ACCOUNT.uid);
                assert!(!init.contains(&path));
            }
        }
        assert!(
            init.contains("umask 077") && init.contains("mkdir -p /sysroot/var/root"),
            "stage-1 init must create the root home with mode 0700"
        );
        assert!(
            init.contains("chown 0:0 /sysroot/var")
                && init.contains("chmod 0755 /sysroot/var")
                && init.contains("chmod 0700 /sysroot/var/root")
                && init.contains("chown 0:0 /sysroot/var/lib /sysroot/var/lib/td-test")
                && init.contains("chmod 0555 /sysroot/var/lib/td-test/td-jail-seccomp-probe")
                && init.contains(&format!(
                    "if /bin/td-util test -e /sysroot{DMABUF_PROBE_PATH}; then\n\
                     /bin/td-util test -f /sysroot{DMABUF_PROBE_PATH}\n\
                     /bin/td-util chown 0:0 /sysroot/var/lib /sysroot/var/lib/td-test \
                     /sysroot{DMABUF_PROBE_PATH}\n\
                     /bin/td-util chmod 0755 /sysroot/var/lib /sysroot/var/lib/td-test\n\
                     /bin/td-util chmod 0555 /sysroot{DMABUF_PROBE_PATH}\nfi\n"
                ))
                && init.contains(&format!(
                    "chmod 0600 /sysroot{QEMU_ROOT_SSH_REFUSAL_PRIVATE_KEY}",
                ))
                && init.contains(&format!("/sysroot{SSHD_AUTHORIZED_KEYS_STATE}")),
            "selected init must normalize persistent state ownership and modes"
        );
        assert!(
            init.trim_end()
                .ends_with("exec /bin/switch_root /sysroot /init"),
            "stage-1 init must END by exec-ing switch_root so the pivot inherits PID 1"
        );
    }

    #[test]
    fn homes_are_immutable_links_into_var() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        for (link, target) in [("/home", "var/home"), ("/root", "var/root")] {
            let path = format!("{{root}}/real-root{link}");
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::Symlink {
                        target: actual_target,
                        link: actual_link,
                    } if actual_target == target && actual_link == &path
                )),
                "{link} must be an immutable root-image symlink to {target}"
            );
            assert!(
                steps.iter().all(|step| !matches!(
                    step,
                    Step::MkDir { path: actual } if actual == &path
                )),
                "{link} must not also be materialized as a root-image directory"
            );
        }
    }

    #[test]
    fn firefox_downloads_is_prepared_once_before_switch_root() {
        let init = build_deployment_init(&SYSTEM);
        let source_mkdir = format!("elif /bin/td-util mkdir -p \"/sysroot$downloads\"; then");
        let download_link_guard =
            format!("if /bin/td-util readlink \"/sysroot$downloads\" >/dev/null 2>&1; then");
        let download_directory_guard = format!(
            "elif /bin/td-util test -e \"/sysroot$downloads\" && ! /bin/td-util test -d \"/sysroot$downloads\"; then"
        );
        let source_chown = format!("/bin/td-util chown {UI_UID}:{UI_GID} \"/sysroot$downloads\"");
        let source_chmod = format!("/bin/td-util chmod 0700 \"/sysroot$downloads\"");
        let downloads_end = "/bin/sh -c 'umask 077; /bin/td-util mkdir -p /sysroot/var/root'";
        assert_eq!(init.matches(&source_mkdir).count(), 1);
        assert_eq!(init.matches(&download_link_guard).count(), 1);
        assert_eq!(init.matches(&download_directory_guard).count(), 1);
        assert_eq!(init.matches(&source_chown).count(), 1);
        assert_eq!(init.matches(&source_chmod).count(), 1);
        assert_eq!(init.matches("grant disabled").count(), 3);
        let setup = init
            .split_once(&download_link_guard)
            .expect("Firefox Downloads setup start")
            .1
            .split_once(downloads_end)
            .expect("Firefox Downloads setup end")
            .0;
        assert!(
            !setup.contains("exit 1"),
            "untrusted persistent Downloads entries must disable the grant, not abort init"
        );
        // td-jail derives the source's identity from the home's mount, so
        // init makes the directory and mounts nothing at it.
        assert!(!setup.contains("/bin/mount") && !setup.contains("/run/"));
        assert!(
            init.find(&download_link_guard) < init.find(&download_directory_guard)
                && init.find(&download_directory_guard) < init.find(&source_mkdir)
                && init.find(&source_mkdir) < init.find(&source_chown)
                && init.find(&source_chown) < init.find(&source_chmod)
                && init.find(&source_chmod) < init.find("exec /bin/switch_root /sysroot /init"),
            "the Downloads source must be prepared before switch_root"
        );
    }

    #[test]
    fn home_validation_rejects_shell_and_path_syntax() {
        for home in [
            "/home/..",
            "/home/.",
            "/home/a b",
            "/home/a;b",
            // Rootcheck's generic-home word list is unquoted shell syntax;
            // variable expansion and quote characters must remain forbidden.
            "/home/a$b",
            "/home/a\"b",
            "/home/a/b",
            "/srv/user",
            "/root",
        ] {
            assert!(!valid_home(1000, home), "unsafe user home passed: {home}");
        }
        assert!(valid_home(0, "/root"));
        assert!(valid_home(1000, "/home/test-user_1.0"));
        assert!(valid_home(AUDIO_UID, AUDIO_RUNTIME));
        assert!(!valid_home(AUDIO_UID, "/home/audio"));
    }

    fn renamed_primary_system() -> SystemDef {
        static USERS: std::sync::LazyLock<Vec<User>> = std::sync::LazyLock::new(|| {
            SYSTEM
                .users
                .iter()
                .map(|user| {
                    if user.uid == UI_UID {
                        User {
                            name: "alice",
                            home: "/home/alice",
                            ..*user
                        }
                    } else {
                        User { ..*user }
                    }
                })
                .collect()
        });
        SystemDef {
            users: USERS.as_slice(),
            autologin: "alice",
            ..SYSTEM
        }
    }

    #[test]
    fn rootcheck_resolves_the_login_home_at_runtime() {
        let renamed = renamed_primary_system();
        let stock = build_rootcheck(&SYSTEM);
        assert_eq!(stock, build_rootcheck(&renamed));
        assert!(!stock.contains("/home/tester") && !stock.contains("/bin/su"));
        assert_eq!(
            stock
                .matches("/bin/td-login exec-primary -- /bin/sh -c")
                .count(),
            2
        );
        assert_eq!(
            stock
                .matches("/bin/td-util rm -f \"$HOME/.tdwr-probe\"")
                .count(),
            2
        );
    }

    /// TOKEN-LOGIN.md, "The login record": the directory step runs on every
    /// boot, installed and live alike, once `@var` is mounted, right before
    /// the SSH render that reads its state, while `/proc` is still mounted
    /// for the predicate's descriptor paths; and no refusal fails the boot.
    #[test]
    fn the_login_directory_is_ensured_before_the_ssh_render_and_never_fails_the_boot() {
        let init = build_deployment_init(&SYSTEM);
        assert_eq!(
            LOGIN_DIRECTORY_STEP,
            "/bin/td-firstboot ensure-login-directory /sysroot || :"
        );
        assert!(init.starts_with("#!/bin/td-boot initramfs\nset -e\n"));
        assert_eq!(init.matches("ensure-login-directory").count(), 1);
        // The render's form follows the state the step leaves (TOKEN-LOGIN.md,
        // "SSH"), so there is exactly one render and it comes next.
        assert_eq!(init.matches("render-primary-sshd").count(), 1);
        let lines: Vec<&str> = init.lines().map(str::trim).collect();
        let at = lines
            .iter()
            .position(|line| *line == LOGIN_DIRECTORY_STEP)
            .expect("the step is a line of its own");
        assert_eq!(
            lines.get(at + 1),
            Some(&"/bin/td-firstboot render-primary-sshd /sysroot || exit 1")
        );
        let before = lines.get(..at).unwrap_or_default();
        let position = |needle: &str| {
            before
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle} does not precede the step"))
        };
        // Both branches of the live split have joined, and @var is mounted.
        assert!(position("/bin/td-boot root-loop") < position("/bin/mount -t erofs"));
        assert!(position("/bin/td-boot live-root") < position("/bin/mount -t erofs"));
        position("/bin/td-boot on-volume mount-var /sysroot/var");
        // No conditional is open around it.
        let opened = before
            .iter()
            .filter(|line| line.starts_with("if ") && !line.ends_with("; fi"))
            .count();
        let closed = before.iter().filter(|line| **line == "fi").count();
        assert_eq!(opened, closed);
        let switched = lines
            .iter()
            .position(|line| *line == "exec /bin/switch_root /sysroot /init")
            .expect("switch");
        assert!(at < switched);
    }

    /// Rootcheck reports the directory on its own marker and never lowers
    /// the flag boot health reads, so a damaged directory still boots healthy.
    #[test]
    fn rootcheck_reports_the_login_directory_outside_boot_health() {
        let rootcheck = build_rootcheck(&SYSTEM);
        let report = format!(
            "if /bin/td-firstboot check-login-directory / 2>/dev/null; then \
             echo {SYSTEM_LOGIN_DIRECTORY_MARKER}; fi"
        );
        assert_eq!(
            rootcheck.lines().filter(|line| *line == report).count(),
            1,
            "{rootcheck}"
        );
        assert_eq!(rootcheck.matches("login-directory").count(), 1);
        assert_eq!(rootcheck.matches(SYSTEM_LOGIN_DIRECTORY_MARKER).count(), 1);
        assert!(!build_bootsuccess(&SYSTEM).contains(SYSTEM_LOGIN_DIRECTORY_MARKER));
        assert!(!build_bootsuccess(&SYSTEM).contains("login-directory"));
    }

    #[test]
    fn deployment_prepares_the_checked_home_before_releasing_boot_filesystems() {
        let init = build_deployment_init(&SYSTEM);
        assert_eq!(init, build_deployment_init(&renamed_primary_system()));
        let prepare =
            "primary_home=$(/bin/td-firstboot prepare-primary-profile /sysroot) || exit 1";
        assert_eq!(init.matches(prepare).count(), 1);
        assert!(init.find("mount-var /sysroot/var").unwrap() < init.find(prepare).unwrap());
        assert!(
            init.find("/bin/td-util chmod 0755 /sysroot/var/lib /sysroot/var/lib/td-profiler")
                .unwrap()
                < init.find(prepare).unwrap()
        );
        assert!(init.find(prepare).unwrap() < init.find("render-primary-sshd /sysroot").unwrap());
        assert_eq!(init.matches("/bin/umount /dev").count(), 1);
        assert!(init.find(prepare).unwrap() < init.find("/bin/umount /dev").unwrap());
        assert!(init.find("/bin/umount /dev").unwrap() < init.find("/bin/switch_root").unwrap());
        assert!(init.find(prepare).unwrap() < init.find("/bin/switch_root").unwrap());
        assert!(!init.contains("/home/tester") && !init.contains("/home/alice"));
        let downloads = "downloads=\"$primary_home/Downloads\"";
        assert_eq!(init.matches(downloads).count(), 1);
        assert!(init.find(prepare).unwrap() < init.find(downloads).unwrap());
        let deployment = build_initramfs_spec("deployment-init", Phase::Deployment);
        let selector = build_initramfs_spec("selector-init", Phase::Selector);
        assert!(deployment.contains(
            "file {in:td-firstboot}/bin/td-firstboot {in:td-firstboot}/bin/td-firstboot 0755 0 0"
        ));
        assert!(deployment
            .contains("slink /bin/td-firstboot {in:td-firstboot}/bin/td-firstboot 0777 0 0"));
        assert!(!selector.contains("td-firstboot"));
        let steps = recipe().steps.unwrap();
        let normalized = steps
            .iter()
            .position(|step| {
                matches!(step,
                    Step::Run { argv, .. } if argv.iter().any(|arg|
                        arg.contains("chmod 0755 '{root}/real-root'"))
                )
            })
            .unwrap();
        let checked = steps
            .iter()
            .position(|step| {
                matches!(step,
                    Step::Run { argv, .. } if argv == &[
                        "{in:td-firstboot}/bin/td-firstboot", "check-primary-name",
                        "{root}/real-root", UI_USER,
                    ]
                )
            })
            .unwrap();
        let packed = steps
            .iter()
            .position(|step| matches!(step, Step::PackErofs { .. }))
            .unwrap();
        assert!(normalized < checked && checked < packed);
    }

    #[test]
    fn boot_health_resolves_one_name_and_keeps_both_credential_frontends() {
        let script = build_bootsuccess(&SYSTEM);
        assert_eq!(script, build_bootsuccess(&renamed_primary_system()));
        let setup = "health_user=$(/bin/td-login exec-primary -- /bin/printenv USER) || fail";
        let probe = format!("{PRIMARY_PROBE_LAUNCHER} /bin/sh -c '");
        assert_eq!(script.matches(setup).count(), 1);
        assert!(script.find(setup).unwrap() < script.find(&probe).unwrap());
        assert_eq!(script.matches(&probe).count(), 13);
        assert!(!script.contains("/bin/su") && !script.contains("su -s"));
        assert!(script.contains(
            "/bin/td-login exec-as \"$health_user\" -- /bin/td-login verify-credentials"
        ));
        assert!(!script.contains("tester") && !script.contains("alice"));
    }

    #[test]
    fn boot_health_reports_a_missing_configured_account_before_probes() {
        let invalid = SystemDef {
            autologin: "nobody-here",
            ..SYSTEM
        };
        let script = build_bootsuccess(&invalid);
        let refusal = "echo \"td-boot: no autologin account for health probes\"; fail";
        let probe = format!("{PRIMARY_PROBE_LAUNCHER} /bin/sh -c '");
        assert!(script.find(refusal).unwrap() < script.find(&probe).unwrap());
        assert!(!script.contains("health_user=$("));
    }

    /// The identity `exec-primary` gives a probe's shell, and nothing else of the
    /// caller's survives (td-login/threat-model/environment.md). `SHELL` is the fifth, but it
    /// names the account's shell rather than the `/bin/sh` the retired `su -s` set,
    /// so a probe may not read it at all.
    const PRIMARY_PROBE_IDENTITY: &[&str] = &["HOME", "USER", "LOGNAME", "PATH"];

    /// One lexed piece of a probe body: a word as its byte range in the body
    /// (quotes, escapes, `$(…)`, `$((…))` and `${…}` stay inside it, and
    /// `subs` holds the byte range of each outermost command substitution's
    /// script), or an operator.
    #[derive(Debug)]
    enum ProbeToken {
        Word {
            start: usize,
            end: usize,
            subs: Vec<(usize, usize)>,
        },
        Op(&'static str),
    }

    /// What encloses a command: an `if`, a `while`/`until`, a `case`, a
    /// `{ … }` group or a `( … )` subshell.
    #[derive(Debug, PartialEq)]
    enum ProbeFrame {
        If,
        Loop,
        Case,
        Brace,
        Paren,
    }

    /// The tokens of `body[from..to]`, which holds no single quote, backtick,
    /// here-document or whitespace but a space (the caller refuses those).
    fn probe_tokens(body: &str, from: usize, to: usize) -> Result<Vec<ProbeToken>, String> {
        let chars: Vec<(usize, char)> = body
            .char_indices()
            .filter(|(o, _)| (from..to).contains(o))
            .collect();
        let at = |i: usize| chars.get(i).map(|(_, c)| *c);
        let offset = |i: usize| chars.get(i).map_or(to, |(o, _)| *o);
        let mut tokens = Vec::new();
        let mut i = 0;
        while let Some(c) = at(i) {
            let pair = |second: char| at(i + 1) == Some(second);
            let op = match c {
                ' ' => {
                    i += 1;
                    continue;
                }
                ';' if pair(';') => ";;",
                ';' => ";",
                '&' if pair('&') => "&&",
                '&' => "&",
                '|' if pair('|') => "||",
                '|' => "|",
                '(' => "(",
                ')' => ")",
                '<' | '>' => {
                    // A redirection; its target is the next word.
                    i += 1;
                    while matches!(at(i), Some('>' | '&')) {
                        i += 1;
                    }
                    tokens.push(ProbeToken::Op("redirect"));
                    continue;
                }
                _ => {
                    // Contexts the word is inside: `"`, `{` for `${`, and `(`
                    // with the char index a command substitution's script
                    // starts at when it is the outermost one.
                    let start = i;
                    let mut stack: Vec<(char, Option<usize>)> = Vec::new();
                    let mut subs = Vec::new();
                    while let Some(d) = at(i) {
                        if d == '\\' {
                            i += 2;
                            continue;
                        }
                        if d == '$' && pair_at(&chars, i + 1, '(') {
                            if pair_at(&chars, i + 2, '(') {
                                stack.push(('(', None));
                                stack.push(('(', None));
                                i += 3;
                                continue;
                            }
                            let outermost = !stack.iter().any(|(_, s)| s.is_some());
                            stack.push(('(', outermost.then_some(i + 2)));
                            i += 2;
                            continue;
                        }
                        if d == '$' && pair_at(&chars, i + 1, '{') {
                            stack.push(('{', None));
                            i += 2;
                            continue;
                        }
                        match (stack.last().map(|(c, _)| *c), d) {
                            (Some('"'), '"') | (Some('{'), '}') => {
                                stack.pop();
                            }
                            (Some('"'), _) => {}
                            (Some('('), '(') => stack.push(('(', None)),
                            (Some('('), ')') => {
                                if let Some((_, Some(script))) = stack.pop() {
                                    subs.push((offset(script), offset(i)));
                                }
                            }
                            (_, '"') => stack.push(('"', None)),
                            (None, ' ' | ';' | '&' | '|' | '(' | ')' | '<' | '>') => break,
                            _ => {}
                        }
                        i += 1;
                    }
                    if !stack.is_empty() {
                        return Err("an unterminated quote or substitution".into());
                    }
                    tokens.push(ProbeToken::Word {
                        start: offset(start),
                        end: offset(i),
                        subs,
                    });
                    continue;
                }
            };
            i += op.len();
            tokens.push(ProbeToken::Op(op));
        }
        Ok(tokens)
    }

    fn pair_at(chars: &[(usize, char)], i: usize, want: char) -> bool {
        chars.get(i).is_some_and(|(_, c)| *c == want)
    }

    /// Every parameter `body` expands, as `(offset of its $, name)`: `$NAME`,
    /// `${NAME…}` and `${#NAME}`. Positional and special parameters are never
    /// inherited, so they are not names here. Err names what the scan does not
    /// model, which includes any name or `$` inside `$((…))`: td-sh evaluates a
    /// name's value there as an expression in turn (td-sh/src/arith.rs), so
    /// `n=TERM; echo $((n))` reads `TERM`.
    fn probe_expansions(body: &str) -> Result<Vec<(usize, String)>, String> {
        let chars: Vec<(usize, char)> = body.char_indices().collect();
        let name_start = |c: char| c.is_ascii_alphabetic() || c == '_';
        let name_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let at = |i: usize| chars.get(i).map(|(_, c)| *c);
        let name_at = |i: usize| -> String {
            chars
                .iter()
                .skip(i)
                .map(|(_, c)| *c)
                .take_while(|c| name_char(*c))
                .collect()
        };
        let mut reads = Vec::new();
        let mut i = 0;
        while let Some(&(offset, c)) = chars.get(i) {
            i += 1;
            if c == '\\' {
                i += 1;
                continue;
            }
            if c != '$' {
                continue;
            }
            match at(i) {
                Some('{') if at(i + 1) == Some('!') => {
                    return Err("an indirect `${!…}` expansion".into())
                }
                Some('{') => {
                    let from = if at(i + 1) == Some('#') { i + 2 } else { i + 1 };
                    let name = name_at(from);
                    if name.starts_with(name_start) {
                        reads.push((offset, name));
                    }
                }
                Some('(') if at(i + 1) == Some('(') => {
                    let (mut j, mut depth) = (i + 2, 0usize);
                    loop {
                        match at(j) {
                            Some('(') => depth += 1,
                            Some(')') if depth > 0 => depth -= 1,
                            Some(')') if at(j + 1) == Some(')') => break,
                            None | Some(')') => {
                                return Err("arithmetic not closed by its `))`".into())
                            }
                            Some('$') => return Err("an expansion inside `$((…))`".into()),
                            Some(d) if name_start(d) && !at(j - 1).is_some_and(name_char) => {
                                return Err(
                                    "a name inside `$((…))`, which td-sh evaluates recursively"
                                        .into(),
                                );
                            }
                            Some(_) => {}
                        }
                        j += 1;
                    }
                    i = j + 2;
                }
                Some(d) if name_start(d) => reads.push((offset, name_at(i))),
                _ => {}
            }
        }
        Ok(reads)
    }

    /// Command words whose effect on variables this scan does not model, so a
    /// body running one is refused rather than guessed at. `command` and
    /// `builtin` are here because they run a builtin named as their argument;
    /// `exec` and `env` run a program, never `eval` or `.`. `[[` is td-sh's
    /// conditional, whose `-v NAME` reads a name with no `$`.
    const PROBE_UNMODELLED: &[&str] = &[
        "eval", "source", ".", "function", "for", "select", "alias", "read", "getopts", "local",
        "typeset", "declare", "readonly", "trap", "command", "builtin", "[[",
    ];

    /// The reserved words the scan tracks, which a quoted spelling would turn
    /// into an ordinary command word.
    const PROBE_RESERVED: &[&str] = &[
        "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "case", "esac", "{",
        "}", "!",
    ];

    /// Shells a probe could hand a script to: td-sh's farm (`sh`, `ash`, `bash`) and
    /// its own name, and the common others should one ever ship.
    const PROBE_SHELLS: &[&str] = &["sh", "td-sh", "ash", "dash", "bash", "ksh", "zsh"];

    /// Programs that run a program named among their operands, so an operand
    /// that expands could name a shell this scan never sees spelled.
    const PROBE_RUNNERS: &[&str] = &[
        "exec", "env", "nohup", "xargs", "timeout", "nice", "setsid", "chroot", "stdbuf", "time",
        "chrt", "ionice", "taskset", "unshare", "nsenter", "flock", "setpriv", "runuser", "sudo",
        "doas", "su", "td-jail", "td-login",
    ];

    /// The script a nested `sh -c` runs, from its one argv word: a double-quoted
    /// word with the backslash escapes double quotes give, or a word with no
    /// quoting at all. Anything else is not modelled.
    fn probe_nested_script(raw: &str) -> Result<String, String> {
        let not_modelled = || Err("a nested `sh -c` script quoted other than as one word".into());
        let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) else {
            if raw.contains(['"', '\\']) {
                return not_modelled();
            }
            return Ok(raw.to_string());
        };
        let mut script = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some(e @ ('$' | '\\' | '"')) => script.push(e),
                    Some(e) => {
                        script.push('\\');
                        script.push(e);
                    }
                    None => return not_modelled(),
                },
                '"' => return not_modelled(),
                c => script.push(c),
            }
        }
        Ok(script)
    }

    /// Walks the commands of `body[from..to]`, recursing into each command
    /// substitution as `nested`, where nothing is credited. Pushes a bare
    /// top-level `NAME=value` statement's name to `credited` with the offset
    /// its word ends at, and each `export NAME` to `reads`.
    fn probe_commands(
        body: &str,
        from: usize,
        to: usize,
        nested: bool,
        credited: &mut Vec<(usize, String)>,
        reads: &mut Vec<(usize, String)>,
    ) -> Result<(), String> {
        let tokens = probe_tokens(body, from, to)?;
        let text = |start: usize, end: usize| body.get(start..end).unwrap_or("");
        // Without quotes and escapes: how the shell sees a literal word.
        let plain =
            |raw: &str| -> String { raw.chars().filter(|c| !matches!(c, '"' | '\\')).collect() };
        let is_name = |s: &str| {
            let mut chars = s.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        let assignment = |raw: &str| -> Option<String> {
            let (name, _) = raw.split_once('=')?;
            is_name(name).then(|| name.to_string())
        };
        let mut stack: Vec<ProbeFrame> = Vec::new();
        // The next word is a command word, and it starts a statement.
        let (mut command, mut statement, mut exporting) = (true, true, false);
        for (index, token) in tokens.iter().enumerate() {
            let pattern = stack.last() == Some(&ProbeFrame::Case) && !command;
            let (start, end, subs) = match token {
                ProbeToken::Op(op) => {
                    exporting = false;
                    match (*op, pattern) {
                        ("|" | "(", true) | ("redirect", _) => {}
                        (")", true) => command = true,
                        (";", _) => (command, statement) = (true, true),
                        ("&&" | "||" | "|" | "&", _) => (command, statement) = (true, false),
                        (";;", _) if stack.last() == Some(&ProbeFrame::Case) => command = false,
                        ("(", _) if command => {
                            stack.push(ProbeFrame::Paren);
                            statement = false;
                        }
                        (")", _) if stack.last() == Some(&ProbeFrame::Paren) => {
                            stack.pop();
                            command = false;
                        }
                        (op, _) => return Err(format!("`{op}` where it is not modelled")),
                    }
                    continue;
                }
                ProbeToken::Word { start, end, subs } => (*start, *end, subs),
            };
            for &(script, close) in subs {
                probe_commands(body, script, close, true, credited, reads)?;
            }
            let raw = text(start, end);
            let word = plain(raw);
            let word_at = |n: usize| match tokens.get(n) {
                Some(ProbeToken::Word { start, end, .. }) => Some(text(*start, *end)),
                _ => None,
            };
            let basename = |w: &str| w.rsplit('/').next().unwrap_or("").to_string();
            let named = basename(&word);
            // Wherever it appears, a shell's name must be followed by exactly
            // `-c` and a literal script that holds no `$` and is itself a body
            // this scan passes; td-sh, like dash, would take further options
            // after `-c`, and with no `-c` reads a script this scan cannot see.
            // The one exception names no script: `which sh`.
            let which_operand = index
                .checked_sub(1)
                .and_then(word_at)
                .is_some_and(|before| basename(&plain(before)) == "which");
            if !word.contains('=') && PROBE_SHELLS.contains(&named.as_str()) && !which_operand {
                let script = match (word_at(index + 1).map(plain).as_deref(), word_at(index + 2)) {
                    // td-sh would take a word led by `-` or `+` (`--` too) as
                    // a further option, and the script as the one after it.
                    (Some("-c"), Some(script)) if !plain(script).starts_with(['-', '+']) => {
                        probe_nested_script(script)?
                    }
                    _ => {
                        return Err(format!(
                            "`{word}` not followed by `-c` and a literal script"
                        ))
                    }
                };
                if script.contains('$') {
                    return Err("a nested `sh -c` script that expands a parameter".into());
                }
                let problems = primary_probe_inherited_reads(&script);
                if !problems.is_empty() {
                    return Err(format!("a nested `sh -c` script: {problems:?}"));
                }
            }
            // A runner's operands could name a shell through an expansion.
            if PROBE_RUNNERS.contains(&named.as_str()) {
                for later in tokens.get(index + 1..).unwrap_or(&[]) {
                    match later {
                        ProbeToken::Word { start, end, .. } => {
                            let operand = text(*start, *end);
                            if operand.contains('$') && assignment(operand).is_none() {
                                return Err(format!(
                                    "`{word}` given an operand that expands: `{operand}`"
                                ));
                            }
                        }
                        ProbeToken::Op("redirect") => {}
                        ProbeToken::Op(_) => break,
                    }
                }
            }
            if matches!(
                tokens.get(index.wrapping_sub(1)),
                Some(ProbeToken::Op("redirect"))
            ) {
                continue;
            }
            if pattern {
                if word == "esac" {
                    stack.pop();
                }
                continue;
            }
            if exporting {
                if is_name(&word) {
                    reads.push((start, word));
                } else if assignment(raw).is_none() {
                    return Err(format!("`export {word}`"));
                }
                continue;
            }
            if !command {
                continue;
            }
            let top = |want: ProbeFrame| stack.last() == Some(&want);
            if raw != word && PROBE_RESERVED.contains(&word.as_str()) {
                // Quoted, it is a command named `fi`, not the keyword.
                return Err(format!("a quoted reserved word `{raw}`"));
            }
            match word.as_str() {
                w if PROBE_UNMODELLED.contains(&w) => return Err(format!("`{w}`")),
                "if" => stack.push(ProbeFrame::If),
                "while" | "until" => stack.push(ProbeFrame::Loop),
                "case" => {
                    stack.push(ProbeFrame::Case);
                    command = false;
                }
                "{" => stack.push(ProbeFrame::Brace),
                "then" | "elif" | "else" if top(ProbeFrame::If) => {}
                "do" if top(ProbeFrame::Loop) => {}
                "fi" | "done" | "esac" | "}" => {
                    let want = match word.as_str() {
                        "fi" => ProbeFrame::If,
                        "done" => ProbeFrame::Loop,
                        "esac" => ProbeFrame::Case,
                        _ => ProbeFrame::Brace,
                    };
                    if !top(want) {
                        return Err(format!("an unbalanced `{word}`"));
                    }
                    stack.pop();
                    command = false;
                }
                "then" | "elif" | "else" | "do" => return Err(format!("an unbalanced `{word}`")),
                "!" => {}
                "export" => {
                    exporting = true;
                    command = false;
                }
                _ => match assignment(raw) {
                    Some(name) => {
                        let ends = matches!(
                            tokens.get(index + 1),
                            None | Some(ProbeToken::Op(";" | "&&" | "||"))
                        );
                        if !nested && stack.is_empty() && statement && ends {
                            credited.push((end, name));
                        }
                    }
                    None if raw.contains('$') => {
                        return Err(format!("a command word that expands: `{raw}`"))
                    }
                    None => command = false,
                },
            }
            statement = false;
        }
        if stack.is_empty() {
            Ok(())
        } else {
            Err("an unclosed compound command".into())
        }
    }

    /// Why `body`, a probe's `/bin/sh -c` script, could read a value it did not
    /// set itself: a read of `SHELL`; a read of a name neither in
    /// `PRIMARY_PROBE_IDENTITY` nor assigned earlier by a bare top-level
    /// `NAME=value` statement; or a construct this scan does not model.
    ///
    /// Conservative rather than a shell. Only `NAME=value` that starts a
    /// statement at the top level — outside `( … )`, `$( … )`, `{ … }` and every
    /// `if`, `while`, `until` and `case` — and is followed by `;`, `&&`, `||` or
    /// the end assigns, taking effect where its word ends. A prefix
    /// (`NAME=value cmd`), an `env NAME=value` operand, `export NAME=value` and
    /// anything after `&&`, `||`, `|` or `&` assign nothing; `export NAME`
    /// reads `NAME`. Refused outright, inside command substitutions too:
    /// whitespace other than a space, single quotes, backticks,
    /// here-documents, `${!…}`, any name or `$` inside `$((…))` (td-sh
    /// evaluates names there recursively), function definitions, a quoted
    /// reserved word, a command word that expands, a `PROBE_UNMODELLED`
    /// command word however quoted or escaped, a `PROBE_RUNNERS` word given an
    /// operand that expands, and a `PROBE_SHELLS` name anywhere — but as
    /// `which`'s operand — not followed by exactly `-c` and one literal script
    /// that holds no `$` and passes this scan itself. Not modelled because
    /// td-sh has no such reader: `[ -v NAME ]` (its `test` has no `-v`) and
    /// `printf -v`. It sees the shell's own parameters only: a program reading
    /// its environment is not a read here, and gets only the identity
    /// `exec-primary` gave and what the body exported.
    fn primary_probe_inherited_reads(body: &str) -> Vec<String> {
        let unsupported = |why: &str| vec![format!("unsupported: {why}")];
        if body.chars().any(|c| c.is_whitespace() && c != ' ') {
            return unsupported("whitespace other than a space");
        }
        if body.contains(['\'', '`']) || body.contains("<<") {
            return unsupported("single quotes, backticks or a here-document");
        }
        let mut reads = match probe_expansions(body) {
            Ok(reads) => reads,
            Err(why) => return unsupported(&why),
        };
        let mut credited = Vec::new();
        if let Err(why) = probe_commands(body, 0, body.len(), false, &mut credited, &mut reads) {
            return unsupported(&why);
        }
        let mut problems = Vec::new();
        for (at, name) in reads {
            if name == "SHELL" {
                problems.push("reads $SHELL, which is the account's shell".into());
            } else if !PRIMARY_PROBE_IDENTITY.contains(&name.as_str())
                && !credited.iter().any(|(set, n)| *n == name && *set <= at)
            {
                problems.push(format!("reads ${name} before assigning it"));
            }
        }
        problems
    }

    /// Root-run probes drop to the primary account through `exec-primary`
    /// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch),
    /// whose shell inherits only the five identity variables, starts in `/`, and gets the
    /// account's `SHELL`. So every body handed to `PRIMARY_PROBE_LAUNCHER /bin/sh -c`,
    /// in every generated script, reads only what a bare top-level statement of its
    /// own assigned first, or the identity — a value `su` once carried across from
    /// td-svc would now read empty.
    #[test]
    fn every_primary_probe_reads_only_what_it_assigns_or_its_identity() {
        // The scanner itself, both ways, before it is trusted with the image.
        for (body, problem) in [
            ("echo \"$TERM\"", "reads $TERM before"),
            ("echo $SHELL", "reads $SHELL"),
            ("SHELL=/bin/sh; echo ${SHELL}", "reads $SHELL"),
            ("echo $x; x=1", "reads $x before"),
            ("TERM=$TERM /bin/env", "reads $TERM before"),
            ("o=$(/bin/echo \"$o\")", "reads $o before"),
            ("export LANG=$LANG", "reads $LANG before"),
            ("n=$((count+1))", "unsupported"),
            ("[ \"${#PWD}\" = 1 ]", "reads $PWD before"),
            ("export LANG", "reads $LANG before"),
            (
                "/bin/ssh -o BatchMode=yes h; echo $BatchMode",
                "reads $BatchMode",
            ),
            ("echo \"x=1\"; echo $x", "reads $x before"),
            ("read x", "unsupported"),
            // A subshell's or a command substitution's assignment does not
            // persist.
            ("(x=1); echo $x", "reads $x before"),
            ("o=$(y=1; echo); echo $y", "reads $y before"),
            ("{ x=1; }; echo $x", "reads $x before"),
            // A conditional assignment is not one.
            (
                "if false; then TERM=x; fi; echo $TERM",
                "reads $TERM before",
            ),
            ("if o=$(/bin/true); then echo \"$o\"; fi", "reads $o before"),
            ("/bin/false && TERM=x; echo $TERM", "reads $TERM before"),
            ("TERM=x | /bin/true; echo $TERM", "reads $TERM before"),
            // Neither a prefix nor an env operand assigns the shell's own.
            ("B=2 /bin/env; echo $B", "reads $B before"),
            ("TD_X=1 /bin/td-jail; echo $TD_X", "reads $TD_X before"),
            ("/bin/env C=3 /bin/true; echo $C", "reads $C before"),
            ("A=1; export A; export C=3; echo $A $C", "reads $C before"),
            // A for list expands before its variable is set.
            ("for TERM in $TERM; do :; done", "unsupported"),
            ("for d in a b; do echo $d; done", "unsupported"),
            // td-sh evaluates an arithmetic name's value recursively.
            ("n=$(( (a) + b ))", "unsupported"),
            ("n=$(( (1) + 2 )", "unsupported"),
            ("n=TERM; echo $((n))", "unsupported"),
            ("n=TERM; echo $(($n))", "unsupported"),
            ("[[ -v TERM ]]", "unsupported"),
            // A shell takes options after `-c`, and with none reads stdin
            // or a file.
            ("/bin/sh -c -- \"echo \\$TERM\"", "unsupported"),
            ("/bin/sh -c -e \"echo \\$TERM\"", "unsupported"),
            ("/bin/td-sh -c -x \"echo \\$TERM\"", "unsupported"),
            ("echo \"echo \\$TERM\" | /bin/env sh", "unsupported"),
            ("echo \"echo \\$TERM\" | exec sh", "unsupported"),
            ("echo \"echo \\$TERM\" | exec /bin/env sh", "unsupported"),
            ("/bin/env sh -s \"$HOME\" </tmp/x", "unsupported"),
            ("nohup sh </tmp/x", "unsupported"),
            ("/bin/td-util xargs sh </tmp/x", "unsupported"),
            ("c=/bin/sh; /bin/env \"$c\" </tmp/x", "unsupported"),
            ("c=/bin/sh; /bin/timeout 5 \"$c\" -c :", "unsupported"),
            ("/bin/sh -c \"/bin/printf x | sh\"", "unsupported"),
            ("/bin/sh -c \"eval x\"", "unsupported"),
            // Refused however it is spelled.
            ("e\\val \"echo \\$TERM\"", "unsupported"),
            ("\"eval\" x", "unsupported"),
            ("command eval x", "unsupported"),
            ("o=$(eval \"echo \\$TERM\"); echo \"$o\"", "unsupported"),
            ("[ \"$(ev\"\"al x)\" = 1 ]", "unsupported"),
            ("c=/bin/true; \"$c\" x", "unsupported"),
            ("echo \"echo \\$TERM\" | /bin/sh", "unsupported"),
            ("echo \"echo \\$TERM\" | /bin/env /bin/sh", "unsupported"),
            ("if true; then \"fi\"; x=1; fi; echo $x", "unsupported"),
            ("/bin/sh -ec \"echo \\$TERM\"", "unsupported"),
            ("export\tTERM", "unsupported"),
            ("/bin/sh -c \"echo \\$TERM\"", "unsupported"),
            ("/bin/sh -c \"echo $TERM\"", "unsupported"),
            (". /etc/profile", "unsupported"),
            ("source /etc/profile", "unsupported"),
            ("echo ${!SHELL}", "unsupported"),
            ("f() { TERM=x; }; f; echo $TERM", "unsupported"),
            ("/bin/cat <<EOF", "unsupported"),
            ("x=1; echo '$x'", "unsupported"),
            ("if x; then :", "unsupported"),
        ] {
            let found = primary_probe_inherited_reads(body);
            assert!(
                found.iter().any(|p| p.contains(problem)),
                "{body}: {found:?}"
            );
        }
        for body in [
            "x=1; echo \"$x\" ${x} $HOME $USER $LOGNAME $PATH $# $1 ${#1} $?",
            "o=$(/bin/true) || exit 1; echo \"$o\"",
            "n=$((1+2)); echo \\$x",
            "A=1; export A; if [ \"$A\" = 1 ]; then echo \"$A\"; fi",
            "m=$(/bin/cat f) || { echo no; m=1; }; \
             case \"$m\" in \"\"|*[!0-9]*) echo \"$m\";; 0) :;; esac",
            "/bin/sh -c \": > /tmp/x\" 2>/dev/null && exit 1; : > \"$HOME/x\"",
            "/bin/which sh >/dev/null 2>&1 || echo no",
        ] {
            assert_eq!(
                primary_probe_inherited_reads(body),
                Vec::<String>::new(),
                "{body}"
            );
        }

        let launch = format!("{PRIMARY_PROBE_LAUNCHER} /bin/sh -c '");
        // Rootcheck's two, bootsuccess's thirteen and netup's one; the
        // server's bootsuccess has no session-bus probe.
        for (sys, expected) in [(&SYSTEM, 16), (&SERVER, 15)] {
            let mut bodies = 0;
            for (name, script, _) in etc_files(sys).unwrap() {
                assert!(!script.contains("/bin/su"), "{name} still runs /bin/su");
                for (at, _) in script.match_indices(&launch) {
                    let rest = script.get(at + launch.len()..).unwrap();
                    let body = rest.split_once('\'').map(|(body, _)| body).unwrap();
                    let problems = primary_probe_inherited_reads(body);
                    assert!(
                        problems.is_empty(),
                        "an exec-primary probe in /etc/{name} {problems:?}: {body}"
                    );
                    bodies += 1;
                }
            }
            assert_eq!(bodies, expected, "{:?}", sys.profile);
        }
    }

    /// The read-only-root self-check must emit both diagnostic markers the headless
    /// oracle asserts on, and the greeter must emit its marker and honour the autotest
    /// exit — the seam between the recipe and `qemu-boot-system`.
    #[test]
    fn boot_markers_are_wired() {
        let rootcheck = build_rootcheck(&SYSTEM);
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            rootcheck.contains(SYSTEM_ROOT_RO_MARKER),
            "rootcheck must emit the ro-root marker"
        );
        assert!(
            rootcheck.contains(SYSTEM_ETC_RO_MARKER),
            "rootcheck must emit the immutable-/etc marker"
        );
        assert!(
            rootcheck.contains(SYSTEM_STATE_WRITABLE_MARKER),
            "rootcheck must emit the writable-state marker"
        );
        assert!(
            rootcheck.contains("readlink /var/run)\" = /run"),
            "rootcheck must prove /var/run resolves into volatile /run"
        );
        // Negative writes must abort on success. The positive write must fail
        // the child; td-sh aborts a failed special-builtin redirection before
        // reaching its explicit || exit 1 fallback.
        assert!(
            rootcheck.contains(SYSTEM_STATE_OWNER_MARKER)
                && rootcheck.contains("/bin/sh -c \": > /var/.tdwr-probe\" 2>/dev/null && exit 1")
                && rootcheck
                    .contains("/bin/sh -c \": > /var/root/.tdwr-probe\" 2>/dev/null && exit 1")
                && rootcheck.contains(": > \"$HOME/.tdwr-probe\" || exit 1"),
            "rootcheck must prove the login user cannot own system state by WRITING"
        );
        // The pre-clear must come BEFORE the child, and its failure must count. A stale
        // root-owned probe file makes the unprivileged write fail with EACCES even
        // where `/var` is world-writable, and that failure reads as a pass — so
        // moving both clears after the child, or letting one fail quietly, reopens the
        // hole while leaving the assertion above green.
        let clear = "/bin/td-util rm -f /var/.tdwr-probe /var/root/.tdwr-probe";
        let (Some(first_clear), Some(child), Some(last_clear)) = (
            rootcheck.find(clear),
            rootcheck.find("if /bin/td-login exec-primary -- /bin/sh -c"),
            rootcheck.rfind(clear),
        ) else {
            panic!("rootcheck lost either the probe clears or the child block")
        };
        assert!(
            first_clear < child && last_clear > child,
            "the probe files must be cleared on BOTH sides of the child ({first_clear} \
             {child} {last_clear})"
        );
        assert_eq!(
            rootcheck.matches(&format!("{clear} || ok=0")).count(),
            2,
            "a clear that fails is the one case the clear exists for; it must set ok=0"
        );
        // `-w` must not come back. It is access(2), which no td multicall serves, and
        // the mode-bits stand-in reads root's own bit on 0755 `/var`. Spelled with the
        // surrounding characters so a `grep -w` elsewhere is not what trips it.
        assert!(
            !rootcheck.contains(" -w /") && !rootcheck.contains(" -w \""),
            "rootcheck must not ask `-w`: the write attempts above replaced that prediction"
        );
        assert!(
            rootcheck.contains(PERSIST_WRITE_CMDLINE_TOKEN)
                && rootcheck.contains(SYSTEM_PERSIST_WRITE_MARKER)
                && rootcheck.contains(PERSIST_READ_CMDLINE_TOKEN)
                && rootcheck.contains(SYSTEM_PERSIST_READ_MARKER),
            "rootcheck must wire both halves of the two-boot persistence oracle"
        );
        assert!(
            rootcheck.contains("test ! -e /var/lib/td/boot-marker")
                && rootcheck.contains("&& /bin/td-init sync"),
            "the write marker must require a fresh path and a successful sync"
        );
        let bootsuccess = build_bootsuccess(&SYSTEM);
        let services = build_td_svc_conf(&SYSTEM);
        let bootfail = build_bootfail();
        let profile = build_profile(&SYSTEM);
        assert!(
            rootcheck.contains("td-rootcheck-v1 > /run/td-rootcheck-ok")
                && bootsuccess.contains("set -f")
                && bootsuccess.contains(&format!("{PRIMARY_PROBE_LAUNCHER} /bin/sh -c '"))
                && bootsuccess.contains("/bin/cat /etc/os-release")
                && bootsuccess.contains(
                    "/bin/rg --color never --no-filename --fixed-strings --line-regexp -- \"$n\" /etc/hostname"
                )
                && bootsuccess.contains(
                    "/bin/fd --color never --absolute-path --max-depth 1 ^hostname$ /etc"
                )
                && bootsuccess.contains(RIPGREP_FD_RUNTIME_MARKER)
                && bootsuccess.contains("/bin/ssh-keygen -q -t ed25519 -N ''")
                && bootsuccess.contains("GIT_SSH_COMMAND=\"/bin/ssh -F /dev/null")
                && bootsuccess.contains(&format!(
                    "-o KexAlgorithms={SSH_KEX_ALGORITHMS}"
                ))
                && bootsuccess.contains(&format!(
                    "-o Ciphers={SSH_CIPHERS}"
                ))
                && bootsuccess.contains("/bin/git init --bare -b main origin")
                && bootsuccess
                    .contains("/bin/git -C work push -u origin HEAD:refs/heads/main")
                && bootsuccess.contains("/bin/git clone \"$remote\" work")
                && bootsuccess.contains("/bin/git clone \"$remote\" verify")
                && !bootsuccess.contains("--upload-pack=")
                && !bootsuccess.contains("remote.origin.receivepack")
                && bootsuccess.contains("remote=\"ssh://$USER@127.0.0.1")
                && bootsuccess.contains("HOME=/tmp/td-git-probe/home")
                && bootsuccess.contains("GIT_CONFIG_GLOBAL=/dev/null")
                && bootsuccess.contains("/bin/git -C work submodule --td-invalid")
                && bootsuccess.contains("git: SSH upload-pack clone failed")
                && bootsuccess.contains("git: receive-pack push failed")
                && bootsuccess.contains("/etc/ssl/certs/ca-certificates.crt")
                && bootsuccess.contains(GIT_RUNTIME_MARKER)
                && bootsuccess.contains("TD-SSH-ROUNDTRIP")
                && bootsuccess.contains(SSHD_MARKER)
                && bootsuccess.contains("/bin/td-util --list")
                && bootsuccess.contains(TD_UTIL_RUNTIME_MARKER)
                && bootsuccess.contains("/bin/td-jail --probe-transition")
                && bootsuccess.contains(&format!(
                    "\"{TD_JAIL_TRANSITION_MARKER} pid=1\""
                ))
                // applications/testing.md stage-1 teardown check, pinned leg-whole for the reason
                // the comment further down gives: `contains` on the command and `contains` on the
                // marker both keep matching if the `echo` moves out of the `then` branch, and the
                // marker would then print for a probe that failed. The match is pinned too, because
                // it is what refuses a probe that exited 0 having printed something else, and its
                // SHAPE is the pin: the probe's diagnostic line comes first on stdout, so a bare
                // equality test would never match, while the `case "$k" in *"MARKER")` this
                // replaced accepted any output ENDING in the marker's bytes --
                // `garbageTD-JAIL-KILL-REAPS-OK` among them. `grep -x -F` is the whole-line match
                // that was meant.
                && bootsuccess.contains("/bin/td-jail --probe-kill-reaps")
                && bootsuccess.contains(&format!(
                    "/bin/grep -q -x -F {TD_JAIL_KILL_REAPS_MARKER} ||"
                ))
                && bootsuccess.contains(&format!(
                    "}}'; then echo {TD_JAIL_KILL_REAPS_MARKER}; mtk=1; fi"
                ))
                && bootsuccess.contains("td-jail: kill-reaps probe failed: $k")
                && bootsuccess.contains("/bin/td-jail --internal-write-seccomp-filter")
                && bootsuccess.contains("/var/lib/td-test/td-jail-seccomp-probe")
                && bootsuccess.contains("/run/td-jail-seccomp-probe/probe")
                && bootsuccess.contains("[ ! -w /run/td-jail-seccomp-probe/filter.bpf ]")
                && bootsuccess.contains("--application-filter mail")
                && bootsuccess.contains("--application-filter news")
                && bootsuccess.contains("--application-filter web")
                && bootsuccess.contains(TD_JAIL_APPLICATION_FILTER_PROBE_MARKER)
                && bootsuccess.contains(TD_JAIL_SECCOMP_PROBE_MARKER)
                && bootsuccess.contains(&format!(
                    "/bin/td-busd probe {SESSION_BUS_SOCKET}"
                ))
                && bootsuccess.contains(TD_BUSD_RUNTIME_MARKER)
                // The GATE, and the whole leg, not merely that the command
                // and the marker both appear somewhere in the script. Moving
                // the `echo` out of the `then` branch leaves both `contains`
                // above matching while the marker prints for a bus that never
                // answered. Every farm beside it is pinned leg-whole for the
                // same reason; see the td-login assertion further down.
                //
                // What this leg's `else` holds is NOT `healthy=0`, and an
                // earlier version of this comment named dropping that as the
                // mutation to catch — while the commit it was written for
                // dropped it deliberately. It counts instead: `btb` is what
                // gives the marker its bounded grace on the success gate, and
                // a leg whose `else` disappeared would take the retry with it
                // and turn a restarting broker into a red image.
                && bootsuccess.contains(&format!(
                    "[ \"$mtb\" = 1 ] || {{ echo {TD_BUSD_RUNTIME_MARKER}; mtb=1; }}; \
                     else btb=$((btb+1)); fi"
                ))
                && bootsuccess.contains(
                    "&& { [ \"$mtb\" = 1 ] || [ \"$btb\" -ge \"$bg\" ]; } \
                     && /bin/td-boot on-volume success"
                )
                // And the two lines that make that gate a RETRY. The
                // initialiser, because an unset `bg` makes the comparison
                // `[ 1 -ge "" ]` and the gate an error rather than a wait; and
                // the CLAMP, which is the whole safety argument. `wait` comes
                // off the kernel command line and may legitimately be 1, and
                // with an unclamped grace of 2 a single failed probe could
                // never reach the threshold — `td-boot success` would never be
                // called, the loop would end in `fail`, and the rollback lever
                // this landing removed would be back by another route. Neither
                // line has a test of its own anywhere else, and both were
                // silently removable before this assertion.
                && bootsuccess.contains(&format!("bg={BUS_MARKER_GRACE_SWEEPS}"))
                && bootsuccess
                    .contains("[ \"$bg\" -ge \"$wait\" ] && bg=$((wait-1))")
                // And the probe's own words reach the console. The oracle's
                // failure text asks the reader to tell a refused bind from a
                // refused uid from a bus that accepted and said nothing, and
                // only the probe knows which of those it was: a leg that
                // redirected the diagnostic to /dev/null would leave one fixed
                // sentence on ttyS0 for five different faults.
                && bootsuccess.contains(&format!("{SESSION_BUS_SOCKET}: $b\"; exit 1; }}"))
                && bootsuccess.contains("[ \"$mtj\" = 1 ] || healthy=0")
                && bootsuccess.contains("[ \"$mtk\" = 1 ] || healthy=0")
                && bootsuccess.contains("[ \"$mts\" = 1 ] || healthy=0")
                && bootsuccess
                    .contains("td-boot on-volume success /run/td-update \"$deployment\"")
                && bootsuccess.contains(SYSTEM_BOOT_SUCCESS_MARKER)
                && bootsuccess.contains("test -n \"$deployment\" || fail")
                && bootsuccess.contains(&format!("wait={BOOT_SUCCESS_RETRY_SECS}"))
                && bootsuccess.contains(BOOT_SUCCESS_WAIT_CMDLINE_PREFIX)
                && bootsuccess.contains(&format!(
                    "case \"$wait\" in ''|*[!0-9]*|0) wait={BOOT_SUCCESS_RETRY_SECS}"
                ))
                && bootsuccess.contains(&format!(
                    "[ \"$wait\" -gt {BOOT_SUCCESS_RETRY_MAX_SECS} ] \
                     && wait={BOOT_SUCCESS_RETRY_MAX_SECS}"
                ))
                && bootsuccess.contains("while [ \"$n\" -lt \"$wait\" ]")
                && profile.contains("/run/td-boot-success-ok"),
            "the root-owned target must probe unprivileged runtime health, retry, and acknowledge the exact deployment"
        );
        assert!(
            services.contains(&format!(
                "/bin/td-compositor probe-application {FIREFOX_WINDOW_READY_SOCKET} \
                 {FIREFOX_APP_ID} {FIREFOX_CONTENT_RGB_A} \
                 {FIREFOX_CONTENT_RGB_B} 2>/dev/null"
            )) && services.contains(&format!(
                "/bin/td-jail --probe-process-token {FIREFOX_NAME} -contentproc 2>/dev/null"
            )) && services.contains(&format!(
                "{FIREFOX_EVIDENCE} > {FIREFOX_EVIDENCE_TMP_PATH}"
            )) && services.contains(&format!(
                "/bin/echo {TD_FIREFOX_BOOT_MARKER}"
            )) && services.contains(&format!(
                "/bin/echo {TD_FIREFOX_CONTENT_MARKER}"
            )) && services.contains(&format!(
                "/bin/mv {FIREFOX_EVIDENCE_TMP_PATH} {FIREFOX_EVIDENCE_PATH}"
            )) && services.contains(&format!(
                "{FIREFOX_COMPLETION} > {FIREFOX_COMPLETION_TMP_PATH}"
            )) && services.contains(&format!(
                "/bin/mv {FIREFOX_COMPLETION_TMP_PATH} {FIREFOX_COMPLETION_PATH}"
            )) && !bootsuccess.contains(TD_FIREFOX_BOOT_MARKER)
                && !bootsuccess.contains(TD_FIREFOX_CONTENT_MARKER)
                && !bootsuccess.contains(TD_FIREFOX_SUPPORT_MARKER)
                && profile.contains(&format!(
                    "firefox_complete=$(/bin/td-util cat {FIREFOX_COMPLETION_PATH} 2>/dev/null)"
                ))
                && profile.contains(&format!(
                    "input=$(/bin/td-util cat {FIREFOX_INPUT_COMPLETION_PATH} 2>/dev/null)"
                ))
                && profile.contains(&format!(
                    "[ \"$input\" = {FIREFOX_INPUT_COMPLETION} ] && input_ok=1"
                ))
                && profile.contains(&format!(
                    "[ \"$status\" = td-boot-success-v1 ] && [ \"$firefox\" = {FIREFOX_EVIDENCE} ] && [ \"$firefox_complete\" = {FIREFOX_COMPLETION} ] && [ \"$input_ok\" = 1 ] && [ -f {SANDBOX_COMPLETION_PATH} ] && break"
                )),
            "Firefox evidence must be exact without controlling deployment health"
        );
        assert!(
            bootsuccess.find("/bin/cat /etc/os-release").unwrap()
                < bootsuccess
                    .find("&& /bin/td-boot on-volume success")
                    .unwrap()
                && bootsuccess.find("/bin/rg --color never").unwrap()
                    < bootsuccess
                        .find("&& /bin/td-boot on-volume success")
                        .unwrap()
                && bootsuccess.find("/bin/fd --color never").unwrap()
                    < bootsuccess
                        .find("&& /bin/td-boot on-volume success")
                        .unwrap()
                && bootsuccess.find("/bin/git init --bare").unwrap()
                    < bootsuccess
                        .find("&& /bin/td-boot on-volume success")
                        .unwrap()
                && bootsuccess.find("TD-SSH-ROUNDTRIP").unwrap()
                    < bootsuccess
                        .find("&& /bin/td-boot on-volume success")
                        .unwrap()
                && bootsuccess.find("/bin/td-util --list").unwrap()
                    < bootsuccess.find("if [ \"$healthy\" = 1 ]").unwrap(),
            "deployment success must follow every unprivileged runtime probe"
        );
        assert!(
            bootsuccess.contains(
                "r=$(/bin/rg --color never --no-filename --fixed-strings --line-regexp -- \"$n\" \
                 /etc/hostname) || { echo \"ripgrep: /bin/rg failed\"; exit 1; }"
            ) && bootsuccess.contains(
                "f=$(/bin/fd --color never --absolute-path --max-depth 1 ^hostname$ /etc) || \
                 { echo \"fd: /bin/fd failed\"; exit 1; }"
            ) && bootsuccess.contains(&format!(
                "[ \"$f\" = /etc/hostname ] || \
                 {{ echo \"fd: unexpected hostname path: $f\"; exit 1; }}'; then \
                 [ \"$mrf\" = 1 ] || {{ echo {RIPGREP_FD_RUNTIME_MARKER}; mrf=1; }}; \
                 else healthy=0; fi"
            )),
            "ripgrep and fd must both return exact results before their shared marker is emitted"
        );
        let configured = SystemDef {
            hostname: "configured.host",
            ..SYSTEM
        };
        let configured_bootsuccess = build_bootsuccess(&configured);
        assert!(
            configured_bootsuccess.contains("n=$(/bin/hostname) && [ -n \"$n\" ]")
                && configured_bootsuccess.contains("[ \"$r\" = \"$n\" ]")
                && !configured_bootsuccess.contains("configured.host /etc/hostname"),
            "runtime probes must read the installed hostname rather than the deployment default"
        );
        assert!(etc_files(&configured)
            .unwrap()
            .iter()
            .any(|(path, text, _)| *path == "hostname-default" && text == "configured.host\n"));
        assert!(
            bootsuccess.contains(DEPLOY_INSTALL_CMDLINE_TOKEN)
                && bootsuccess.contains(&format!(
                    "td-boot on-volume {} /run/td-update",
                    td_boot_protocol::UPDATE_VERB
                ))
                && bootsuccess.contains(SYSTEM_DEPLOY_INSTALL_MARKER),
            "the root-owned health target must wire the transactional update through \
             td-boot's own update verb"
        );
        // EVERY pass names the volume, counted here as well as pinned by each
        // whole fragment below. `update` requires it to be a
        // real mount point, so a pass that dropped it would not merely lose the
        // check — it would take the CHANNEL as the volume and fail for a reason
        // that has nothing to do with what the pass is about.
        assert_eq!(
            bootsuccess
                .matches("/run/td-update /run/td-volume /run/td-volume/")
                .count(),
            3,
            "all three update passes — idle, real, and the reinstall after the \
             rollback — must name the volume between the mountpoint and the \
             channel"
        );
        // The verb takes a CHANNEL, not a bundle. Passing the candidate would
        // make it look for `<candidate>/candidate` and read every tick as
        // nothing to do — a silent no-op that leaves every other marker green.
        //
        // Scoped to the update chain rather than asked of the whole script,
        // which review called correctly: it is a bare substring test for a
        // common English word over 10 KB that also carries the uutils, td-init,
        // td-util, td-txt and td-login probe farms and the configured hostname,
        // so unscoped it false-REDS on any innocent later use of the word —
        // rewording a diagnostic here would do it — and the message it fails
        // with points at these passes. The scan grew with the rollback
        // pass and so did that hazard: its diagnostics sit inside the
        // region now, and one reworded to say "a different candidate" would
        // red this for no reason. None of them does today.
        let chain = bootsuccess
            .split_once(DEPLOY_INSTALL_CMDLINE_TOKEN)
            .and_then(|(_, rest)| rest.split_once(SYSTEM_DEPLOY_ROLLBACK_MARKER))
            .map(|(chain, _)| chain)
            .expect("the update chain runs from the cmdline token to the rollback marker");
        assert!(
            !chain.contains(td_boot_protocol::CHANNEL_CANDIDATE),
            "the update passes a channel; naming the candidate would look one \
             level too deep and read as nothing to do"
        );
        // An IDLE channel is the state a machine is in on almost every tick, so
        // the oracle drives it: exit 0 AND print nothing. Only the second half
        // separates it from an update that silently installed something.
        //
        // Pinned as ONE fragment rather than as two `contains` calls, because
        // the two halves are only a contract when they are joined: review
        // showed that dropping the `!` — which inverts the exit test — and
        // redirecting the command somewhere other than the file `-s` reads
        // BOTH left the separate assertions green. The second is the worse of
        // the two: `/run/td-idle-id` would then never be written, `-s` would be
        // false forever, and the pass would fall through to the install having
        // asserted nothing at all.
        let idle_branch = format!(
            "if ! /bin/td-boot on-volume {update} /run/td-update {volume} {volume}/{idle} \
>{out}; then echo 'td-boot update failed on a channel with nothing \
in it'; healthy=0; elif [ -s {out} ]; then",
            update = td_boot_protocol::UPDATE_VERB,
            volume = "/run/td-volume",
            idle = crate::shared::DEPLOY_IDLE_CHANNEL,
            out = "/run/td-idle-id",
        );
        assert!(
            bootsuccess.contains(&idle_branch),
            "the oracle must drive an empty channel, require exit 0, and read the \
             same file it redirected; wanted\n{idle_branch}\nin\n{bootsuccess}"
        );
        // The REAL pass, held to BOTH halves as the idle one is. Review found it
        // held to only the first: it asserted exit 0 and never looked at what it
        // redirected, and `update` exits 0 printing nothing whenever a channel
        // holds no candidate — so ANY wrong channel here printed the install
        // marker and the boot-success marker with every gate assertion green.
        // That is the silent no-op this whole item is about, reintroduced by the
        // very commit that added the idle pass to catch it.
        //
        // The pair is pinned rather than the channel alone, and that is not
        // belt-and-braces: `VOLUME_CHANNEL_DIR` is a strict PREFIX of
        // `DEPLOY_IDLE_CHANNEL` (`td/incoming` of `td/incoming-idle`), so a bare
        // `contains` on the channel — or a `find` for it — is satisfied by the
        // IDLE pass and says nothing about this one.
        let real_branch = format!(
            "elif ! /bin/td-boot on-volume {update} /run/td-update {volume} {volume}/{channel} \
>{out}; then echo 'td-boot update failed on the channel holding a \
bundle'; healthy=0; elif ! [ -s {out} ]; then echo 'td-boot update installed nothing \
from the channel holding a bundle'; healthy=0; else echo {marker};",
            update = td_boot_protocol::UPDATE_VERB,
            volume = "/run/td-volume",
            channel = td_boot_protocol::VOLUME_CHANNEL_DIR,
            out = "/run/td-installed-id",
            marker = SYSTEM_DEPLOY_INSTALL_MARKER,
        );
        assert!(
            bootsuccess.contains(&real_branch),
            "the real update pass must name the channel, and must \
             require that it INSTALLED something rather than only that it exited 0; \
             wanted\n{real_branch}\nin\n{bootsuccess}"
        );
        // The ROLLBACK pass, §11's third oracle, pinned whole for the reason the
        // other two are: its five branches are only a contract joined, and
        // separating them lets one pass while another does nothing — a rollback
        // whose id is never compared could land anywhere, and a reinstall never
        // compared to what the first install named would leave the volume in a
        // state the boots after this one do not expect and blame on selection.
        //
        // The `success` branch is the one review had to add, and it is the only
        // branch that observes an EFFECT rather than a printed id. A rollback
        // that printed the right id and never rewrote `current` satisfies the
        // comparison above it; the reinstall then finds its own id already
        // current, takes `install_deployment`'s idempotent branch, prints that
        // same id, and satisfies the comparison below it — so the whole pass
        // went green without anything having rolled back. `success` refuses
        // unless the id it is given IS current, so it is the assertion; on a
        // deployment already marked successful it returns before doing anything
        // else, so it is only that.
        let rollback_branch = format!(
            "else echo {install}; if ! /bin/td-boot on-volume rollback /run/td-update \
\"$(/bin/cat {installed})\" \"$deployment\" >{rolled}; then echo 'td-boot rollback failed after the update installed a deployment'; healthy=0; \
elif ! /bin/grep -q -x -F \"$deployment\" {rolled}; then echo 'td-boot rollback did not \
return to the deployment that booted'; healthy=0; elif ! /bin/td-boot on-volume success \
/run/td-update \"$deployment\" >{current}; then echo 'td-boot rollback printed an id \
without making it current'; healthy=0; elif ! /bin/td-boot on-volume {update} \
/run/td-update {volume} {volume}/{channel} >{again}; then echo 'td-boot \
update could not reinstall the deployment after a rollback'; healthy=0; elif ! /bin/grep \
-q -x -F -f {installed} {again}; then echo 'the reinstall after a rollback named a \
different deployment'; healthy=0; else echo {marker}; fi; fi;",
            install = SYSTEM_DEPLOY_INSTALL_MARKER,
            update = td_boot_protocol::UPDATE_VERB,
            volume = "/run/td-volume",
            channel = td_boot_protocol::VOLUME_CHANNEL_DIR,
            rolled = "/run/td-rolled-id",
            current = "/run/td-rolled-current",
            installed = "/run/td-installed-id",
            again = "/run/td-reinstalled-id",
            marker = SYSTEM_DEPLOY_ROLLBACK_MARKER,
        );
        assert!(
            bootsuccess.contains(&rollback_branch),
            "the rollback pass must roll back, require the id it lands on to be the \
             deployment that BOOTED, reinstall, and require that reinstall to name \
             what the first install did; wanted\n{rollback_branch}\nin\n{bootsuccess}"
        );
        assert!(
            bootfail.contains(BOOT_FAIL_TARGET_CMDLINE_TOKEN)
                && bootfail.contains("set -f")
                && bootfail.contains("exec /bin/td-svc reboot >/dev/console 2>&1")
                && !bootfail.contains("/etc/shutdown")
                && bootfail.contains(BOOT_FAIL_PARKED)
                && bootfail.contains("greeter park handshake timed out")
                && bootfail.contains(&format!("wait={BOOT_FAIL_PARK_WAIT_SECS}"))
                && bootfail.contains(BOOT_SUCCESS_WAIT_CMDLINE_PREFIX)
                && bootfail.contains(&format!(
                    "case \"$wait\" in ''|*[!0-9]*|0) wait={BOOT_FAIL_PARK_WAIT_SECS}"
                ))
                && bootfail.contains(&format!(
                    "[ \"$wait\" -gt {BOOT_FAIL_PARK_WAIT_SECS} ] \
                     && wait={BOOT_FAIL_PARK_WAIT_SECS}"
                ))
                && bootfail.contains("while [ \"$n\" -lt \"$wait\" ]")
                && profile.contains("cd /")
                && profile.contains("> /run/td-boot-parked")
                && profile.contains("while :; do /bin/td-util sleep 300; done"),
            "the failed-target injection must park outside /var before its watchdog reboots"
        );
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::CopyTree { from, dest }
                    if from == "{in:td-boot}" && dest == "{root}/real-root{in:td-boot}"
            )) && steps.iter().any(|step| matches!(
                step,
                Step::Symlink { target, link }
                    if target == "{in:td-boot}/bin/td-boot"
                        && link == "{root}/real-root/bin/td-boot"
            )),
            "the immutable root must pack td-boot and expose /bin/td-boot for transactions"
        );
        // Persistent home ownership is stage-1 init's, at creation, so that
        // td-firstboot finds the home owned before rootcheck runs; rootcheck
        // no longer chowns it. Audio's home is the volatile runtime created
        // by td-seatd.
        for u in SYSTEM.users {
            if gets_generic_persistent_home_setup(u) {
                assert!(
                    !rootcheck.contains(&format!("chown {}:{} {}", u.uid, u.gid, u.home)),
                    "rootcheck must not chown {}'s /var-backed home: init owns that",
                    u.name
                );
            }
        }
        let profile = build_profile(&SYSTEM);
        assert!(
            profile.contains(GREETER_MARKER),
            "profile must emit the greeter marker"
        );
        assert!(
            profile.contains("export XDG_RUNTIME_DIR=/run/user/1000")
                && profile.contains(&format!("export WAYLAND_DISPLAY={WAYLAND_SOCKET}")),
            "the graphical login environment must name the seat-owned runtime \
             directory and compositor socket"
        );
        assert!(
            profile.contains(AUTOTEST_CMDLINE_TOKEN)
                && profile.contains("set -f; wait=0")
                && profile.contains("firefox_wait=0")
                && profile.contains(&format!(
                    "[ \"$firefox_wait\" -ge {APPLICATION_GREETER_WAIT_ITERATIONS} ] && break"
                ))
                && profile.contains("exit"),
            "profile must exit on the autotest cmdline token so the headless boot powers off"
        );
        // The root-owned target must prove uutils runs as the unprivileged user before
        // it emits the marker, so a broken runtime closure reds the oracle.
        assert!(
            bootsuccess.contains(UUTILS_RUNTIME_MARKER),
            "the root-owned target must emit the uutils runtime marker"
        );
        assert!(
            bootsuccess.contains("/bin/cat /etc/os-release")
                && bootsuccess.find("/bin/cat /etc/os-release").unwrap()
                    < bootsuccess
                        .find(&format!("echo {UUTILS_RUNTIME_MARKER}"))
                        .unwrap(),
            "the uutils marker must follow a successful unprivileged absolute-path invocation"
        );
        assert!(
            bootsuccess.contains("finish td-boot-failure-v1")
                && bootsuccess.contains("chmod 0644 /run/td-boot-success-ok")
                && profile.contains("td-boot-failure-v1")
                && profile.contains("cat /run/td-boot-success-ok")
                && profile.contains(BOOT_SUCCESS_WAIT_CMDLINE_PREFIX)
                && profile.contains("while [ \"$n\" -lt \"$wait\" ]"),
            "the root-owned completion status must be readable by the headless greeter"
        );

        // Networking: netup brings the link up unconditionally, and under the nettest
        // token self-tests resolve + reach + verified Git HTTPS, printing four net
        // markers. Each marker must be gated on its real operation so a failure drops
        // the marker and reds the native-boot-net oracle rather than false-passing.
        let netup = build_netup();
        assert_eq!(
            netup
                .matches(&format!("{PRIMARY_PROBE_LAUNCHER} /bin/sh -c '"))
                .count(),
            1
        );
        assert!(!netup.contains("tester") && !netup.contains("/bin/su"));
        assert!(
            netup.contains("/bin/td-netd up"),
            "netup must bring the link up via td-netd on every boot"
        );
        assert!(
            netup.contains(NETTEST_CMDLINE_TOKEN),
            "netup must gate its self-test on the nettest cmdline token"
        );
        assert!(
            netup.contains(SYSTEM_NET_UP_MARKER),
            "netup must emit the link-up marker"
        );
        assert!(
            netup.contains(&format!(
                "/bin/td-netd resolve {NETTEST_DEFAULT_HOST} && echo {SYSTEM_NET_RESOLVE_MARKER}"
            )),
            "the resolve marker must be gated on a successful td-netd resolve"
        );
        assert!(
            netup.contains(&format!(
                "/bin/td-netd reach {NETTEST_DEFAULT_HOST} {NETTEST_DEFAULT_PORT} && echo {SYSTEM_NET_REACH_MARKER}"
            )),
            "the reach marker must be gated on a successful td-netd reach"
        );
        assert!(
            netup.contains("GIT_CONFIG_GLOBAL=/dev/null")
                && netup.contains("GIT_TERMINAL_PROMPT=0")
                && !netup.contains("GIT_SSL_NO_VERIFY")
                && netup.contains("GIT_SSL_CAINFO=/etc/ssl/certs/ca-certificates.crt")
                && netup.contains(&format!("/bin/git ls-remote {GIT_HTTPS_TEST_URL} HEAD"))
                && netup.contains(&format!(
                    "/bin/curl -fsSL --proto =https -m 60 -o /dev/null \"{GIT_HTTPS_TEST_URL}/info/refs?service=git-upload-pack\""
                ))
                && netup.contains(&format!("echo {GIT_HTTPS_RUNTIME_MARKER}")),
            "the Git HTTPS marker must follow an isolated, noninteractive, verified upstream query"
        );
    }

    /// Every cpio member `shape_check` demands is one the specs actually emit.
    ///
    /// This is the mismatch nothing else models: `shape_check` runs inside the
    /// BUILD, so a member it requires and the spec no longer writes reds at step
    /// 146 of 146 with every host test green — which is exactly what happened
    /// when `sh` left busybox and three assertions kept asking for
    /// `bin/busybox`. Checking the two texts against each other here turns that
    /// into a cargo-test failure.
    #[test]
    fn shape_check_asks_the_initramfs_for_members_it_actually_packs() {
        let check = shape_check(&TEST_ALLOC, &SYSTEM);
        let specs = [
            (
                "selector",
                build_initramfs_spec("selector-init", Phase::Selector),
            ),
            (
                "deployment",
                build_initramfs_spec("deployment-init", Phase::Deployment),
            ),
        ];
        // The `for m in … ; do` sweep: every name is a cpio member path, and both
        // archives are swept with the same list.
        let marker = "for m in ";
        let start = check
            .find(marker)
            .expect("shape_check sweeps the cpio members");
        let rest = check.get(start + marker.len()..).unwrap_or_default();
        let list = rest.split(';').next().unwrap_or_default();
        // No filter: the top-level members (`init`, `proc`, `run`, `volume`,
        // `sysroot`) have no slash in them and are exactly the ones a
        // slash-requiring filter drops -- five of the eleven, silently.
        let members: Vec<&str> = list.split_whitespace().collect();
        // Bounded EXACTLY, not `>=`: the ban test's count guard was replaced two
        // hunks up because slack keeps a check green while the thing it guards
        // quietly shrinks, and a floor here would do the same for a member
        // shape_check stopped demanding.
        assert_eq!(members.len(), 11, "the member sweep parsed as {members:?}");
        for (phase, spec) in &specs {
            for m in &members {
                // A member is whatever the spec declares it as -- dir, slink,
                // file or nod -- written with a LEADING slash where the cpio
                // lists it without.
                let declared = ["dir", "slink", "file", "nod"]
                    .iter()
                    .any(|kind| spec.contains(&format!("{kind} /{m} ")));
                assert!(
                    declared,
                    "shape_check requires cpio member '{m}', but the {phase} spec \
                     declares no such path - the build would red at shape_check \
                     with every test here green"
                );
            }
        }
        // ...and the store members it greps for by regex, which is how a dangling
        // symlink is caught: the slink can be there while its target is not. The
        // script is one continuous line, so these are found by the PATTERN rather
        // than by scanning lines.
        const PAT: &str = "^td/store/[^/]+/bin/";
        let mut greps = 0usize;
        for (at, _) in check.match_indices(PAT) {
            // `[.]` is the regex's literal dot, as in `td-luks`.
            let name: String = check
                .get(at + PAT.len()..)
                .unwrap_or_default()
                .replace("[.]", ".")
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            greps += 1;
            // WHICH archive is asked is part of the claim: td-kexec is
            // selector-only and mkfs.btrfs deployment-only, so "some spec carries
            // this file" would let a payload sit in the archive that does not
            // need it while the one that does greps for nothing. The phase comes
            // from the list variable the grep reads, which is the same text.
            //
            // The member sweep above does NOT cover this: it pins `bin/<name>`,
            // the /bin SYMLINK, where these are `td/store/…/bin/<name>`, the
            // payload it points at. Different paths, and the dangling case is
            // exactly one present without the other.
            let before = check.get(..at).unwrap_or_default();
            // Bounded to THIS statement. The script is one continuous line, so
            // searching the whole prefix answers about whatever ran earlier: past
            // the `for l in …` sweep every later grep looks like it named both
            // lists, whichever one it actually reads. A statement starts at its
            // own `printf`, which is where the list variable is named.
            let stmt_at = before.rfind("printf").unwrap_or_default();
            let stmt = before.get(stmt_at..).unwrap_or_default();
            // Both halves below read that window, so its premise is pinned rather
            // than assumed: the `printf` found must be THIS statement's. A grep
            // led by anything else (`if echo "$init_list" | grep …`) would inherit
            // the previous statement's window, and for the SENSE that is not a
            // safe direction -- a forbid would be read as a requirement.
            assert!(
                !stmt.contains("; "),
                "the `bin/{name}` store grep is not led by a `printf` of the list it \
                 reads - this scan takes both its archive and its sense from that \
                 one statement"
            );
            let sel = stmt.contains(r#""$selector_list""#);
            let dep = stmt.contains(r#""$init_list""#);
            // Naming NEITHER means the grep is inside the sweep over both, which
            // is required to be exactly that text rather than inferred: a shape
            // this cannot read is the bug the bounding exists to catch, so it
            // fails here instead of guessing at an archive.
            let in_both = !sel
                && !dep
                && before
                    .get(..stmt_at)
                    .unwrap_or_default()
                    .ends_with("for l in \"$selector_list\" \"$init_list\"; do ");
            assert!(
                sel || dep || in_both,
                "the `bin/{name}` store grep names no list variable and is not the \
                 two-list sweep - this scan cannot say which archive it asks about"
            );
            // Some of these greps assert ABSENCE -- `if … grep -q …; then error`
            // is how td-kexec is kept selector-only -- so the sense matters as
            // much as the phase. A negative read as a requirement demands the
            // opposite of what the script says.
            let positive = {
                let stmt = before.rfind("printf");
                let negated = before.rfind("if printf");
                !matches!((stmt, negated), (Some(t), Some(n)) if n + 3 == t)
            };
            let want: &[&str] = if in_both || (sel && dep) {
                &["selector", "deployment"]
            } else if sel {
                &["selector"]
            } else {
                &["deployment"]
            };
            // The `file` KIND is required, not merely the name: `slink /bin/X
            // {in:X}/bin/X …` contains the target's path too, so a substring
            // match is satisfied by the very symlink whose danglingness this is
            // supposed to catch.
            let payload = format!("/bin/{name}");
            for phase in want {
                let packed = specs.iter().any(|(p, spec)| {
                    p == phase
                        && spec.lines().any(|l| {
                            l.strip_prefix("file ")
                                .and_then(|r| r.split_whitespace().next())
                                .is_some_and(|dest| dest.ends_with(&payload))
                        })
                });
                assert_eq!(
                    packed,
                    positive,
                    "shape_check {} the {phase} initramfs to carry a `bin/{name}` store \
                     member and that spec {} - the build would red at shape_check with \
                     every test here green",
                    if positive { "requires" } else { "forbids" },
                    if packed { "packs one" } else { "packs none" }
                );
            }
        }
        // Exact for the same reason: a floor stays green while shape_check quietly
        // stops asking one archive for a payload the other still gets checked for.
        assert_eq!(
            greps, 14,
            "{greps} store-member greps found - the scan has gone stale"
        );
    }

    /// The td-term terminfo entry ships at `0444`, the mode td-jail's terminal
    /// grant requires of the file it binds: the packed copy is made writable
    /// by its owner when it is staged, so the mode-fixing step restores the
    /// mode before the packer runs, and the root-tree check refuses an image
    /// where it did not. Pinned to the path td-term installs the entry
    /// at, the mode the jail reads, the step's place before the packer, and
    /// the applets the step and the check run under, because a drift in any
    /// of them is a boot whose every terminal window closes on a refusal, or
    /// an image build refused for a mode it could not read.
    #[test]
    fn the_terminfo_entry_is_packed_at_the_mode_the_jail_admits() {
        let terminfo = include_str!("../../../td-widgets/src/vt_terminfo.rs");
        assert!(
            terminfo.contains("const INSTALL_PATH: &str = \"share/terminfo/t/td-term\";"),
            "td-term installs its entry somewhere else"
        );
        assert!(TERMINFO_ENTRY.ends_with("/share/terminfo/t/td-term"));
        // The rule is looked for in the readback's own body, not anywhere
        // in a file that checks many modes.
        let transition = include_str!("../../../td-jail/src/transition.rs");
        let readback = transition
            .split_once("fn require_bound_terminfo_at(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .expect("td-jail has the terminfo readback");
        assert!(
            readback.contains("require_mode(&entry, 0o444)?;"),
            "td-jail admits the bound entry at a different mode"
        );
        // The chmod, and its place: the shape check reads the staged tree,
        // so a chmod after the packer would leave the check green and the
        // image wrong.
        let steps = recipe().steps.expect("system recipe steps");
        let chmod = format!("chmod 0444 '{TERMINFO_ENTRY}'");
        let restored = steps
            .iter()
            .position(|step| {
                matches!(
                    step,
                    Step::Run { argv, .. } if argv.iter().any(|arg| arg.contains(&chmod))
                )
            })
            .expect("no step restores the entry's mode");
        let packed = steps
            .iter()
            .position(|step| matches!(step, Step::PackErofs { .. }))
            .expect("the image is packed");
        assert!(
            restored < packed,
            "the mode is restored after the packer read the tree"
        );
        // `ls -ld` and `cut`, because the check runs under the post-Rust tool
        // farm, which links no `stat`: a check that named `stat` would
        // refuse every image build.
        let check = shape_check(&TEST_ALLOC, &SYSTEM);
        assert!(
            check.contains(&format!(
                "[ \"$(ls -ld \"{TERMINFO_ENTRY}\" | cut -c1-10)\" = -r--r--r-- ]"
            )),
            "the root-tree check does not pin the entry's mode"
        );
        let farm: Vec<&str> = steps
            .iter()
            .filter_map(|step| match step {
                Step::ToolFarm { links } => Some(links),
                _ => None,
            })
            .flatten()
            .map(|(name, _)| name.as_str())
            .collect();
        for applet in ["ls", "cut", "chmod"] {
            assert!(
                farm.contains(&applet),
                "{applet} is not in the recipe's tool farm, so the step or check could not run"
            );
        }
        assert!(
            !farm.contains(&"stat"),
            "the farm links stat now; see above"
        );
    }

    #[test]
    fn find_is_a_target_link_to_the_existing_multicall() {
        for sys in [&SYSTEM, &SERVER] {
            assert!(build_bootsuccess(sys)
                .contains("/bin/find /etc/os-release -maxdepth 0 >/dev/null 2>&1 || u=0;"));
        }
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::Symlink {link,target}
            if link == "{root}/real-root/bin/find" && target == "{in:td-util}/bin/td-util")));
        assert!(applet_table(include_str!("../../../td-util/src/main.rs"))
            .iter()
            .any(|a| a == "find"));
        let packed = packed_bin_names();
        assert!(packed.iter().any(|name| name == "fd"));
        assert!(!packed.iter().any(|name| name == "xargs"));
    }

    /// NOTHING on this image is busybox — not the archives, and since `getty`
    /// moved to td-init, not the real root either. This is the property the
    /// retirement is FOR, and nothing else asserts it: the ban test covers the
    /// CALL SITES and the member sweeps cover what each archive is required to
    /// pack, but a busybox reintroduced BESIDE td's own binaries trips neither —
    /// every script would still say `/bin/sh`, `/bin/sh` would still be td-sh,
    /// and the multicall would simply be back with nothing red.
    ///
    /// The real-root leg is the one that changed, so it is the one worth being
    /// precise about: it scans the STEPS, which is where a `CopyTree` of the
    /// package or a `/bin/busybox` symlink would have to appear. `shape_check`
    /// then re-proves the symlink half against the staged tree at build time,
    /// because a step list is what this file intends and the tree is what the
    /// image gets; the package half holds because it is no input at all.
    #[test]
    fn nothing_on_the_image_is_busybox() {
        for (phase, spec) in [
            (
                "selector",
                build_initramfs_spec("selector-init", Phase::Selector),
            ),
            (
                "deployment",
                build_initramfs_spec("deployment-init", Phase::Deployment),
            ),
        ] {
            assert!(
                !spec.contains("busybox"),
                "the {phase} initramfs spec names busybox - the multicall is back in \
                 the boot archives. Nothing else here would have said so"
            );
        }
        // Every string a real-root step can carry a store path in. Spelled out
        // per variant rather than read off a `Debug` render, which `Step` does
        // not derive. The wildcard below is a runtime backstop, NOT a
        // compile-time one: a new variant compiles fine here and fails only if
        // `real_root_steps` emits it — which is the moment it would matter.
        for step in real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap() {
            let paths: Vec<String> = match step {
                Step::Symlink { target, link } => vec![target, link],
                Step::CopyTree { from, dest } => vec![from, dest],
                Step::Require { paths, .. } => paths,
                Step::CopyFiles { files, dest } => {
                    files.into_iter().chain(std::iter::once(dest)).collect()
                }
                Step::StageRuntimeClosure { roots, dest } => {
                    roots.into_iter().chain(std::iter::once(dest)).collect()
                }
                Step::CompileApplicationTables {
                    names,
                    packages,
                    runtimes,
                    registry,
                    launcher,
                } => names
                    .into_iter()
                    .chain(packages)
                    .chain(runtimes)
                    .chain([registry, launcher])
                    .collect(),
                Step::MkDir { path } => vec![path],
                Step::WriteFile { path, content, .. } => vec![path, content],
                Step::Run { argv, env, dir } => argv
                    .into_iter()
                    .chain(env.into_iter().flat_map(|(key, value)| [key, value]))
                    .chain(std::iter::once(dir))
                    .collect(),
                // Not a variant real_root_steps emits today. Failing beats
                // skipping: an unmodelled variant is one this scan cannot see
                // into, which is exactly how a repacked binary would get past.
                _ => panic!("real_root_steps emits a step variant this scan does not model"),
            };
            for path in paths {
                assert!(
                    !path.contains("busybox"),
                    "a real-root step names busybox - the multicall left this image \
                     with its last applet, and packing it again is a decision, not a \
                     step: {path}"
                );
            }
        }
        // The staged-tree half of the argument, pinned like its neighbours. The
        // Rust scan above walks ONE function; a `/bin/busybox` packed by any
        // other route — etc_files, a new step producer, a CopyTree added to the
        // top-level steps() — is caught only by shape_check, and a check nothing
        // pins can be weakened while every test here stays green. `-L` is quoted
        // with the rest because a symlink to a target the build tree does not
        // hold is DANGLING, which `-e` alone reads as absent: exactly how a
        // repacked multiplexer entry would slip through.
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        for leg in [r#"if [ -e "$root/bin/busybox" ] || [ -L "$root/bin/busybox" ]; then"#] {
            assert!(
                shape.contains(leg),
                "shape_check no longer proves this against the STAGED tree, and the \
                 scan above only reads real_root_steps: {leg}"
            );
        }
        // BusyBox is not even a build tool here: the steps run under td-sh
        // and shape_check parses both archives with td-util's cpio, a reader
        // separate from the packer's writer. Undeclared, its
        // store path is outside the image's staging paths, which take only
        // declared inputs (StageRuntimeClosure refuses any other reference).
        assert!(
            shape_check(&TEST_ALLOC, &SYSTEM).contains("\"$tu\" cpio -t"),
            "shape_check no longer parses the archives with td-util's cpio"
        );
        assert!(
            !super::recipe()
                .native_inputs
                .unwrap_or_default()
                .iter()
                .any(|input| input == "busybox-x86-64"),
            "system-x86-64 declares busybox again"
        );
    }

    /// TOKEN-LOGIN.md, "Deployments": the marker lists exactly the record
    /// versions td-secret's codec reads, in the marker's grammar, and only
    /// the deployment phase packs it, read-only and root's.
    #[test]
    fn the_login_tier_marker_lists_exactly_the_codecs_record_versions() {
        const CODEC: &str = include_str!("../../../td-secret/src/login_record.rs");
        let constant = |name: &str, kind: &str| {
            let prefix = format!("pub(super) const {name}: {kind} = ");
            let lines: Vec<&str> = CODEC
                .lines()
                .filter_map(|line| line.strip_prefix(prefix.as_str())?.strip_suffix(';'))
                .collect();
            assert_eq!(lines.len(), 1, "{name}");
            lines[0]
        };
        // `READS` names each version by literal or as `VERSION`.
        let version = constant("VERSION", "u8");
        let reads = constant("READS", "&[u8]");
        let listed = reads
            .strip_prefix("&[")
            .and_then(|list| list.strip_suffix(']'))
            .unwrap();
        let versions: Vec<u8> = listed
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| if entry == "VERSION" { version } else { entry })
            .map(|entry| {
                assert!(!entry.starts_with('0'), "{entry}");
                entry.parse().unwrap()
            })
            .collect();
        assert!(!versions.is_empty());
        assert!(versions.windows(2).all(|pair| pair[0] < pair[1]));
        let fields: String = versions.iter().map(|v| format!(" {v}")).collect();
        assert_eq!(LOGIN_TIER_MARKER, format!("td-login-tier-v1{fields}\n"));
        assert_eq!(LOGIN_TIER_MARKER, "td-login-tier-v1 1\n");
        assert!(LOGIN_TIER_MARKER.len() <= 256);
        // Only the deployment phase packs it, beside its /etc.
        let deployment = build_initramfs_spec("deployment-init", Phase::Deployment);
        let selector = build_initramfs_spec("selector-init", Phase::Selector);
        let entry = "file /etc/td-login-tier {root}/td-login-tier 0444 0 0";
        let lines: Vec<&str> = deployment.lines().collect();
        let at = |wanted: &str| {
            let found: Vec<usize> = (0..lines.len()).filter(|i| lines[*i] == wanted).collect();
            assert_eq!(found.len(), 1, "{wanted}");
            found[0]
        };
        assert!(at("dir /etc 0755 0 0") < at(entry));
        assert_eq!(deployment.matches("td-login-tier").count(), 2);
        assert!(!selector.contains("td-login-tier") && !selector.contains("dir /etc "));
        // The recipe writes those bytes, and no others, before it packs.
        let steps = recipe().steps.unwrap();
        let written: Vec<usize> = (0..steps.len())
            .filter(|i| {
                matches!(&steps[*i], Step::WriteFile { path, content, exec: false }
                    if path == LOGIN_TIER_SOURCE && content == LOGIN_TIER_MARKER)
            })
            .collect();
        assert_eq!(written.len(), 1);
        let packed = steps
            .iter()
            .position(|step| {
                matches!(step, Step::Run { argv, .. }
                    if argv.iter().any(|arg| arg.contains("'{root}/deployment.spec'")))
            })
            .unwrap();
        assert!(written[0] < packed);
        // The build's own listing of both archives agrees.
        let check = shape_check(&TEST_ALLOC, &SYSTEM);
        assert!(
            check.contains("printf '%s\\n' \"$init_list\" | grep -q -x -F etc/td-login-tier || {")
        );
        assert!(check.contains(
            "if printf '%s\\n' \"$selector_list\" | grep -q -x -F etc/td-login-tier; then"
        ));
    }

    /// The selector's FIDO2 worker (td-boot's `fido-worker` verb, td-fido's
    /// root admission) takes its operation lock under `/run`, which must be
    /// root's and mode 0755, and starts itself as `/proc/self/exe`, so
    /// `/proc` stays mounted while td-boot runs: /init mounts it and
    /// `exec`s td-boot without unmounting it, and nothing mounts over
    /// `/run`.
    #[test]
    fn the_selector_holds_what_the_fido_worker_needs() {
        let selector = build_initramfs_spec("selector-init", Phase::Selector);
        assert!(selector.contains("dir /run 0755 0 0"));
        assert!(selector.contains("dir /proc 0755 0 0"));
        let init = build_selector_init();
        let proc = init
            .find("#!/bin/td-boot initramfs")
            .expect("API filesystem entry");
        let boot = init.find("exec /bin/td-boot").expect("td-boot");
        assert!(proc < boot);
        assert!(!init.contains("umount"), "{init}");
        assert!(!init.contains(" /run"), "{init}");
        let lock = include_str!("../../../td-fido/src/fido_device.rs");
        assert!(lock.contains(
            "        (Admission::Root, None) => (\n            \"/run\",\n            Owner {\n                uid: 0,\n                gid: Some(0),\n            },\n            0o755,"
        ));
        let worker = include_str!("../../../td-boot/src/fido.rs");
        assert!(worker.contains("const PATH: &'static str = \"/proc/self/exe\";"));
    }

    #[test]
    fn initramfs_packs_the_verified_boot_chain() {
        let selector = build_initramfs_spec("selector-init", Phase::Selector);
        let deployment = build_initramfs_spec("deployment-init", Phase::Deployment);
        for entry in [
            "file {in:td-boot}/bin/td-boot {in:td-boot}/bin/td-boot 0755 0 0",
            "slink /bin/td-boot {in:td-boot}/bin/td-boot 0777 0 0",
            // The shell, in BOTH phases: every line of both /init scripts is
            // interpreted by it, so the `file` entry is as load-bearing as the
            // symlink -- a slink to a member the cpio does not carry is a
            // dangling /bin/sh and a kernel that cannot run /init at all.
            "file {in:td-sh}/bin/td-sh {in:td-sh}/bin/td-sh 0755 0 0",
            "slink /bin/sh {in:td-sh}/bin/td-sh 0777 0 0",
            "dir /volume 0700 0 0",
            "dir /proc 0755 0 0",
            "dir /run 0755 0 0",
            "dir /sys 0755 0 0",
        ] {
            assert!(
                selector.contains(entry) && deployment.contains(entry),
                "both initramfs specs need boot-chain entry {entry}"
            );
        }
        assert!(
            selector
                .contains("file {in:td-kexec}/bin/td-kexec {in:td-kexec}/bin/td-kexec 0755 0 0")
                && selector.contains("slink /bin/td-kexec {in:td-kexec}/bin/td-kexec 0777 0 0")
                && !deployment.contains("{in:td-kexec}"),
            "only the selector initramfs may carry td-kexec"
        );
        // The mirror image is a NAME, not a payload. Both phases pack td-init (both mount
        // devtmpfs and proc before anything else), so the capability line is drawn at the
        // `/bin/switch_root` symlink: the selector has no branch that enters a root and must
        // not carry the applet that would.
        for (phase, spec) in [("selector", &selector), ("deployment", &deployment)] {
            assert!(
                spec.contains("file {in:td-init}/bin/td-init {in:td-init}/bin/td-init 0755 0 0")
                    && spec.contains("slink /bin/mount {in:td-init}/bin/td-init 0777 0 0")
                    && spec.contains("slink /bin/umount {in:td-init}/bin/td-init 0777 0 0"),
                "the {phase} initramfs must pack td-init and expose its mount pair - its \
                 /init mounts devtmpfs and proc before it does anything else"
            );
        }
        // The read-back that makes the root loop's read-only status a CHECKED fact
        // rather than an assumed one reads /sys/dev/block/<maj>:<min>/ro, so sysfs
        // has to be mounted before `td-boot root-loop` runs. Asserted here because
        // the symptom otherwise is an ENOENT that stops the boot, a layer away from
        // this decision. Both phases also require sysfs for UUID discovery.
        assert!(
            deployment.contains("dir /sys 0755 0 0"),
            "the deployment initramfs has no /sys for sysfs to be mounted on"
        );
        for spec in [&selector, &deployment] {
            assert!(spec.contains("nod /dev/kmsg 0600 0 0 c 1 11\n"));
        }
        let init = build_deployment_init(&SYSTEM);
        assert!(init.starts_with("#!/bin/td-boot initramfs\n"));
        let mknod = init.find("/bin/mknod ").unwrap();
        assert!(mknod < init.find("/bin/td-boot root-loop").unwrap());
        // ...and released before the pivot, with /dev. switch_root MOVES whatever of
        // the API mounts it finds, so leaving this one behind stacks a second sysfs
        // under the one sysinit mounts on the real root. /proc is the one it is meant
        // to find: it frees the initramfs through it, and sysinit does not mount it.
        let released = |m: &str| {
            init.match_indices(&format!("/bin/umount {m}"))
                .next()
                .map(|(at, _)| at)
        };
        assert_eq!(released("/proc"), None);
        for api in ["/dev", "/sys"] {
            let at = released(api);
            assert!(
                at.is_some() && at < init.match_indices("switch_root").next().map(|(p, _)| p),
                "the deployment /init must umount {api} before it pivots"
            );
        }
        assert!(
            build_selector_init().starts_with("#!/bin/td-boot initramfs\n"),
            "the selector needs sysfs for UUID volume discovery"
        );
        assert!(
            deployment.contains("slink /bin/switch_root {in:td-init}/bin/td-init 0777 0 0")
                && !selector.contains("switch_root"),
            "only the deployment initramfs may expose the pivot as /bin/switch_root"
        );
        // td-boot calls mount/umount/losetup by their /bin names, so each must be a
        // td-init farm entry AND actually linked into the cpio of every phase that
        // runs it: `td-boot root-loop` binds the deployment's root, and the
        // installed selector's staged-update commit binds `current`'s root.erofs,
        // each creating /dev/loop0 with `mknod` when devtmpfs has none.
        let td_init = td_init_applets();
        for applet in td_boot_protocol::REQUIRED_TD_INIT_APPLETS {
            assert!(
                td_init.contains(applet),
                "td-boot invokes /bin/{applet}, which the td-init farm does not serve"
            );
        }
        for applet in [
            td_boot_protocol::MOUNT_APPLET,
            td_boot_protocol::UMOUNT_APPLET,
            td_boot_protocol::LOSETUP_APPLET,
            "mknod",
        ] {
            for (phase, spec) in [("selector", &selector), ("deployment", &deployment)] {
                assert!(
                    spec.contains(&format!("slink /bin/{applet} ")),
                    "the {phase} initramfs does not link /bin/{applet}, which td-boot runs there"
                );
            }
        }
        // The recovery flow's console reader: td-boot runs /bin/secret-line in
        // the installed selector, so td-init must serve it and the selector
        // link it; no other phase and no root farm has a recovery flow.
        let secret_line = td_boot_protocol::SECRET_LINE_APPLET;
        assert_eq!(secret_line, "secret-line");
        assert!(
            applet_table(include_str!("../../../td-init/src/main.rs"))
                .iter()
                .any(|applet| applet == secret_line),
            "td-boot runs /bin/{secret_line}, which td-init does not serve"
        );
        assert!(
            selector.contains(&format!(
                "slink /bin/{secret_line} {{in:td-init}}/bin/td-init 0777 0 0\n"
            )) && !deployment.contains(secret_line),
            "only the selector initramfs may link /bin/{secret_line}"
        );
        assert!(
            !td_init_applets().contains(&secret_line),
            "no root farm links /bin/{secret_line}"
        );
        // td-boot reads the applet's statuses and line bound as td-init
        // states them.
        let applet = include_str!("../../../td-init/src/secretline.rs");
        let reader = include_str!("../../../td-boot/src/selector_release.rs");
        for (theirs, ours) in [
            (
                "pub const LINE_MAX: usize = 256;",
                "pub(crate) const ENTRY_MAX: usize = 256;",
            ),
            ("pub const EXIT_EOF: u8 = 3;", "const EXIT_EOF: i32 = 3;"),
            (
                "pub const EXIT_REFUSED: u8 = 4;",
                "const EXIT_REFUSED: i32 = 4;",
            ),
        ] {
            assert!(
                applet.contains(theirs) && reader.contains(ours),
                "secret-line and td-boot disagree: {theirs} / {ours}"
            );
        }
        // The selector update's restart: td-init serves `reboot`, and only
        // the selector initramfs links it.
        let reboot = td_boot_protocol::REBOOT_APPLET;
        assert_eq!(reboot, "reboot");
        assert!(
            applet_table(include_str!("../../../td-init/src/main.rs"))
                .iter()
                .any(|applet| applet == reboot),
            "td-boot runs /bin/{reboot}, which td-init does not serve"
        );
        assert!(
            selector.contains(&format!(
                "slink /bin/{reboot} {{in:td-init}}/bin/td-init 0777 0 0\n"
            )) && !deployment.contains(&format!("slink /bin/{reboot} ")),
            "only the selector initramfs may link /bin/{reboot}"
        );
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        for leg in [
            "grep -q -x -F 'bin/reboot -> {in:td-init}/bin/td-init'",
            "printf '%s\\n' \"$init_list\" | grep -q -x -F bin/reboot; then",
            "grep -q -x -F 'bin/secret-line -> {in:td-init}/bin/td-init'",
            "printf '%s\\n' \"$init_list\" | grep -q -x -F bin/secret-line; then",
            "[ -e \"$root/bin/secret-line\" ] || [ -L \"$root/bin/secret-line\" ]",
        ] {
            assert!(
                shape.contains(leg),
                "shape_check lost its secret-line leg: {leg}"
            );
        }
    }

    /// td-txt is packed, serves both /bin names, and each is exercised by the greeter — the
    /// same three-part contract td-util's test below states, with one addition that is the
    /// point of this farm: the grep probe must be DISCRIMINATING. `/etc/rootcheck` decides
    /// the boot is healthy with `/bin/grep -Eq`, so a grep that selected every line would
    /// pass a "did it exit 0" probe while calling a writable root read-only. The probe
    /// therefore asserts a match AND a non-match, and this test pins both halves.
    #[test]
    fn td_txt_serves_its_farm_and_the_grep_probe_discriminates() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-txt}" && dest == "{root}/real-root{in:td-txt}"
            )),
            "td-txt must be CopyTree'd into the real root (static, empty closure)"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-txt}/bin/td-txt"
                        && link == "{root}/real-root/bin/td-txt"
            )),
            "/bin/td-txt must symlink into the store td-txt package"
        );
        assert!(
            !TD_TXT_APPLETS.is_empty(),
            "an empty farm would make every assertion below, and shape_check's own farm \
             loop, silently vacuous"
        );
        // Exactly one claimant per link, for the reason spelled out in the td-util test.
        for applet in TD_TXT_APPLETS {
            let link = format!("{{root}}/real-root/bin/{applet}");
            let targets: Vec<&str> = steps
                .iter()
                .filter_map(|s| match s {
                    Step::Symlink { target, link: l } if *l == link => Some(target.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                targets.as_slice(),
                ["{in:td-txt}/bin/td-txt"],
                "/bin/{applet} must resolve to the staged td-txt multicall, and to nothing else"
            );
        }
        // Match the WHOLE generated invocation, not just the name: every diagnostic
        // below also says `/bin/grep`, so a name-only assertion is satisfied by the
        // `echo` alone — delete the command, keep the message, and the test still
        // passes. The td-init test documents the same trap.
        let probes = build_td_txt_probes();
        for invocation in [
            r#"/bin/grep -Eq "^[^ ]+ / erofs ro[, ]" /proc/mounts ||"#,
            r#"s=$(/bin/sed -n "s/^ID=//p" /etc/os-release) ||"#,
            r#"n=$(/bin/sed -n "2p" /etc/os-release) ||"#,
        ] {
            assert!(
                probes.contains(invocation),
                "the greeter never runs `{invocation}`, so that applet's symlink and \
                 argv[0] dispatch would ship unexercised"
            );
        }
        for applet in TD_TXT_APPLETS {
            assert!(
                probes.contains(&format!("/bin/{applet} ")),
                "no probe names /bin/{applet} at all"
            );
        }
        // The negative leg. Without it the probe is satisfied by a grep that matches
        // everything — precisely the failure that would let rootcheck pass a rw root.
        assert!(
            probes.contains(r#"if /bin/grep -Eq "^[^ ]+ / erofs rw[, ]" /proc/mounts; then"#),
            "the grep probe must also assert a NON-match; a match-only probe cannot tell a \
             working grep from one that selects every line"
        );
        // Both legs must be able to fail the marker, or the probe is decoration.
        assert_eq!(
            probes.matches("t=0").count(),
            6,
            "each probe leg needs its own `t=0': a leg that cannot clear the flag reports \
             success no matter what the applet did"
        );
        let bootsuccess = build_bootsuccess(&SYSTEM);
        assert!(
            bootsuccess.contains(&format!("echo {TD_TXT_RUNTIME_MARKER}")),
            "the greeter must print the td-txt marker the boot oracle waits for"
        );
    }

    /// The health target wraps the probes in `exec-primary -- /bin/sh -c '\u{2026}'`, so a single quote
    /// anywhere in them closes that argument and scatters the rest into the OUTER shell
    /// as stray words: `grep -Eq "^[^ ]+ / erofs ro[, ]"` becomes `grep -Eq ^[^` plus
    /// five loose arguments, `$t` is set in the wrong shell, and the marker can never be
    /// earned. The result still PARSES, so `sh -n` greens it and only the qemu boot
    /// oracle — a whole-image check — would ever notice. Hence a unit test.
    ///
    /// Two halves, and both are needed: the probes carry no single quote, and they sit
    /// immediately after the opening quote of the `/bin/sh -c` argument. The second is what
    /// makes the first a proof rather than a convention about a wrapper nothing pins.
    #[test]
    fn td_txt_probes_survive_the_greeters_quoting() {
        let probes = build_td_txt_probes();
        assert!(
            !probes.contains('\''),
            "a single quote in the td-txt probes would close the health target's `sh -c` \
             argument: {probes}"
        );
        assert!(
            build_bootsuccess(&SYSTEM).contains(&format!("-c '{probes}")),
            "the health target must run the td-txt probes verbatim inside its `sh -c` argument"
        );
    }

    /// The kernel recipe's own source, read so the runtime probes can be tied to the
    /// pins they exist to observe. These are two different files that must agree, and
    /// nothing but a test can make them.
    const LINUX_RECIPE: &str = include_str!("linux-x86-64.rs");
    const LINUX_LOCK: &str = include_str!("linux-x86-64.config");

    /// The kernel recipe's `CONFIG` decisions, without its test tables.
    fn config_table() -> &'static str {
        LINUX_RECIPE
            .split("const CONFIG: &[&str] = &[")
            .nth(1)
            .and_then(|rest| rest.split("];").next())
            .filter(|table| !table.trim().is_empty())
            .expect("the kernel recipe declares its CONFIG table")
    }

    /// The kernel's resolved config lock names this exact line.
    fn linux_locked(line: &str) -> bool {
        LINUX_LOCK.lines().any(|held| held == line)
    }

    /// Every kernel symbol applications/kernel-prerequisite.md turns on for the application tier,
    /// plus the one it deliberately does NOT turn on by hand.
    ///
    /// Listed here rather than derived from the probe tables so the two can disagree:
    /// a symbol that gains a pin but no probe, or a probe naming a symbol nothing pins,
    /// fails below. What this roster cannot catch is a pin added to the kernel recipe
    /// and to nothing else — the recipe's resolved-config lock is what covers that, and
    /// it fails the producer build rather than this test.
    const SANDBOX_SYMBOLS: &[&str] = &[
        "CONFIG_USER_NS",
        "CONFIG_PID_NS",
        "CONFIG_UTS_NS",
        "CONFIG_IPC_NS",
        "CONFIG_SYSVIPC",
        "CONFIG_NET_NS",
        "CONFIG_SECCOMP",
        "CONFIG_SECCOMP_FILTER",
        "CONFIG_INOTIFY_USER",
        "CONFIG_CGROUPS",
        "CONFIG_CGROUP_SCHED",
        "CONFIG_FAIR_GROUP_SCHED",
        "CONFIG_CFS_BANDWIDTH",
        "CONFIG_MEMCG",
        "CONFIG_CGROUP_PIDS",
    ];

    /// The symbols this rung pins but cannot witness at runtime, each with the reason.
    ///
    /// An exception list rather than a silent gap: a symbol that is merely missing from
    /// the probes looks identical to one nobody got round to, and this is the difference
    /// between the two.
    const SANDBOX_SYMBOLS_WITHOUT_A_RUNTIME_WITNESS: &[(&str, &str)] = &[];

    /// Each pinned symbol is observed at RUNTIME by a probe that names it, and each
    /// probed symbol is one the kernel recipe actually pins. A pin with no probe ships a
    /// feature nothing on the image ever confirms; a probe with no pin waits for a
    /// feature nobody asked the kernel for.
    ///
    /// The symbol is matched as `({symbol} off` — the diagnostic's own spelling — and
    /// never as a bare substring, because `CONFIG_SECCOMP` occurs inside
    /// `CONFIG_SECCOMP_FILTER`: deleting the whole `Seccomp:` leg would otherwise leave
    /// this green on the strength of the leg below it. Matching the message is only half
    /// the test, and `every_sandbox_probe_runs_a_command_not_just_an_echo` is the other:
    /// a symbol name appears in this string ONLY inside an `echo`, so this assertion
    /// alone is satisfied by a probe whose command tests the wrong path entirely.
    #[test]
    fn every_sandbox_symbol_is_both_pinned_and_probed() {
        let probes = build_sandbox_kernel_probes();
        for &symbol in SANDBOX_SYMBOLS {
            let excused = SANDBOX_SYMBOLS_WITHOUT_A_RUNTIME_WITNESS
                .iter()
                .any(|(excused, _)| *excused == symbol);
            assert_eq!(
                probes.contains(&format!("({symbol} off")),
                !excused,
                "{symbol}: a pinned symbol is probed at runtime, or it is on the \
                 exception list with a reason — never neither, and never both"
            );
            assert!(
                linux_locked(&format!("{symbol}=y")),
                "the kernel's resolved config lock does not hold {symbol}"
            );
        }
        let mut probed: Vec<&str> = SANDBOX_KERNEL_NODES
            .iter()
            .chain(SANDBOX_KERNEL_STATUS_FIELDS.iter())
            .chain(SANDBOX_KERNEL_CONTROLLERS.iter())
            .chain(SANDBOX_KERNEL_CGROUP2_CONTROLLERS.iter())
            .map(|(_, symbol, _)| *symbol)
            .collect();
        probed.extend(
            SANDBOX_KERNEL_CGROUP2_NODES
                .iter()
                .map(|(_, _, symbol, _)| *symbol),
        );
        probed.extend(
            SANDBOX_KERNEL_CGROUP2_ROWS
                .iter()
                .map(|(_, _, _, symbol, _)| *symbol),
        );
        for symbol in &probed {
            assert!(
                SANDBOX_SYMBOLS.contains(symbol),
                "{symbol} is probed but is not one of the symbols applications/kernel-prerequisite.md pins"
            );
        }
        assert!(
            config_table().contains("\"# CONFIG_RT_GROUP_SCHED is not set\""),
            "the kernel must keep real-time group scheduling outside the delegated CPU contract"
        );
        assert!(
            !linux_locked("CONFIG_RT_GROUP_SCHED=y"),
            "the resolved kernel config must reject real-time group scheduling"
        );
    }

    /// Every leg actually TESTS something, and tests the thing its diagnostic names.
    ///
    /// This is the test `every_sandbox_symbol_is_both_pinned_and_probed` cannot be: the
    /// symbol names live only inside `echo` strings, so renaming `/proc/self/ns/user` to
    /// a path that does not exist leaves that one green while the farm asserts nothing
    /// — the probe would simply always fail, which on this image means the boot never
    /// greens and nobody learns why from a unit test. Matching whole invocations rather
    /// than message fragments is the same discipline
    /// `td_txt_probes_survive_the_greeters_quoting` applies next door.
    #[test]
    fn every_sandbox_probe_runs_a_command_not_just_an_echo() {
        let probes = build_sandbox_kernel_probes();
        for (path, _, _) in SANDBOX_KERNEL_NODES {
            assert!(
                probes.contains(&format!("[ -e {path} ] ||")),
                "no leg tests {path} for existence"
            );
        }
        for (field, _, _) in SANDBOX_KERNEL_STATUS_FIELDS {
            assert!(
                probes.contains(&format!("\"^{field}\" /proc/self/status ||")),
                "no leg greps /proc/self/status for {field}"
            );
        }
        for (controller, _, _) in SANDBOX_KERNEL_CONTROLLERS {
            assert!(
                probes.contains(&format!(
                    "\"^{controller}[[:space:]].*[[:space:]]1$\" /proc/cgroups ||"
                )),
                "no leg greps /proc/cgroups for {controller} with its enabled column"
            );
        }
        for (controller, _, _) in SANDBOX_KERNEL_CGROUP2_CONTROLLERS {
            assert!(probes.contains(&format!(
                "\"(^|[[:space:]]){controller}([[:space:]]|$)\" /sys/fs/cgroup/cgroup.controllers ||"
            )));
        }
        for (directory, node, _, _) in SANDBOX_KERNEL_CGROUP2_NODES {
            let path = format!("{directory}/{node}");
            assert!(
                probes.contains(&format!("[ -e {path} ] ||")),
                "no leg tests {path} for existence"
            );
        }
        for (directory, node, row, _, _) in SANDBOX_KERNEL_CGROUP2_ROWS {
            let path = format!("{directory}/{node}");
            assert!(
                probes.contains(&format!(
                    "/bin/grep -Eq \"^{row}[[:space:]][0-9]+$\" {path} ||"
                )),
                "no leg tests {path} for {row}"
            );
        }
        for (limit, clone_flag) in SANDBOX_KERNEL_UCOUNTS {
            assert!(
                probes.contains(&format!("/proc/sys/user/{limit} 2>/dev/null")),
                "no leg reads /proc/sys/user/{limit}"
            );
            assert!(
                probes.contains(&format!("unshare({clone_flag}) fails ENOSPC")),
                "the {limit} leg does not say which unshare a zero would break"
            );
        }
    }

    /// SECCOMP is pinned and SECCOMP_FILTER is NOT, and the asymmetry is the whole
    /// reason this test exists. SECCOMP carries an explicit `prompt` above its
    /// `def_bool y`, so allnoconfig can answer it `n` and a pin is what restores it.
    /// SECCOMP_FILTER has no prompt at all — kconfig computes it from `SECCOMP && NET`
    /// — so a line naming it in the pin list would be silently dropped by olddefconfig
    /// and would read, to anyone auditing the list, as a guarantee that was never made.
    ///
    /// Verified against the pinned linux-7.3.1 by resolving the config: with SECCOMP
    /// pinned and SECCOMP_FILTER absent from the pin list, the resolved `.config`
    /// carries `CONFIG_SECCOMP_FILTER=y`.
    #[test]
    fn seccomp_filter_is_guarded_but_never_pinned() {
        assert!(
            config_table().contains("\"CONFIG_SECCOMP=y\""),
            "SECCOMP is prompted, so it must be pinned or allnoconfig answers it n"
        );
        assert!(
            !config_table().contains("\"CONFIG_SECCOMP_FILTER=y\""),
            "SECCOMP_FILTER must not appear in the pin list: it is unprompted, so the \
             line would be dropped by olddefconfig while looking like a pin that took"
        );
        assert!(
            linux_locked("CONFIG_SECCOMP_FILTER=y"),
            "a derived symbol can only be observed after resolution, so it must be guarded"
        );
    }

    #[test]
    fn sysv_ipc_is_namespaced_and_fuse_remains_deferred() {
        for symbol in ["CONFIG_SYSVIPC=y", "CONFIG_IPC_NS=y"] {
            assert!(linux_locked(symbol));
            assert!(config_table().contains(symbol));
        }
        assert!(!config_table().contains("\"CONFIG_FUSE_FS=y\""));
    }

    /// Every probe leg can clear the flag, and the farm is quoted so the greeter's
    /// `/bin/sh -c '…'` survives it — `td_txt_probes_survive_the_greeters_quoting`'s argument,
    /// which applies verbatim to any farm added beside it.
    #[test]
    fn sandbox_kernel_probes_can_fail_and_survive_the_greeters_quoting() {
        let probes = build_sandbox_kernel_probes();
        assert!(
            !probes.contains('\''),
            "a single quote in the kernel probes would close the health target's `sh -c` \
             argument: {probes}"
        );
        assert!(
            build_bootsuccess(&SYSTEM).contains(&format!("-c '{probes}")),
            "the health target must run the kernel probes verbatim inside its `sh -c` argument"
        );
        // One `k=0` per table entry, and THREE per ucount limit — unreadable, not a
        // number, zero — since each is a distinct way for one file to fail to answer.
        // A leg that cannot clear `k` reports success whatever the kernel did, which is
        // the failure this farm exists to make impossible.
        let legs = SANDBOX_KERNEL_NODES.len()
            + SANDBOX_KERNEL_STATUS_FIELDS.len()
            + SANDBOX_KERNEL_CONTROLLERS.len()
            + SANDBOX_KERNEL_CGROUP2_CONTROLLERS.len()
            + SANDBOX_KERNEL_CGROUP2_NODES.len()
            + SANDBOX_KERNEL_CGROUP2_ROWS.len()
            + SANDBOX_KERNEL_UCOUNTS.len() * 3;
        assert_eq!(
            probes.matches("k=0").count(),
            legs,
            "each probe leg needs its own `k=0'"
        );
        assert!(
            build_bootsuccess(&SYSTEM).contains(&format!("echo {TD_SANDBOX_KERNEL_MARKER}")),
            "the greeter must print the sandbox-kernel marker the boot oracle waits for"
        );
    }

    #[test]
    fn td_jail_is_packed_and_its_target_probe_gates_boot_success() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyTree { from, dest }
                if from == "{in:td-jail}" && dest == "{root}/real-root{in:td-jail}"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Symlink { target, link }
                if target == "{in:td-jail}/bin/td-jail"
                    && link == "{root}/real-root/bin/td-jail"
        )));
        assert!(recipe()
            .native_inputs
            .as_ref()
            .is_some_and(|inputs| inputs.contains(&"td-jail".to_string())));

        let bootsuccess = build_bootsuccess(&SYSTEM);
        let probe = bootsuccess
            .find("/bin/td-jail --probe-transition")
            .expect("target transition probe missing");
        let leaked_fd = bootsuccess
            .find("TD_JAIL_TEST_LEAK_FD=1 /bin/td-jail")
            .expect("target transition descriptor-leak control missing");
        let gate = bootsuccess
            .find("[ \"$mtj\" = 1 ] || healthy=0")
            .expect("target transition health gate missing");
        let seccomp = bootsuccess
            .find("/run/td-jail-seccomp-probe/probe ")
            .expect("target seccomp behavior probe missing");
        let seccomp_gate = bootsuccess
            .find("[ \"$mts\" = 1 ] || healthy=0")
            .expect("target seccomp behavior health gate missing");
        assert!(
            !bootsuccess.contains("probe failed: $p")
                && !bootsuccess.contains("unexpected output: $p"),
            "a failing target probe must not reflect a success marker into console evidence"
        );
        assert!(
            !bootsuccess.contains(TD_FIREFOX_BOOT_MARKER),
            "mutable application state must not control deployment boot success"
        );
        assert!(
            !bootsuccess.contains(TD_FIREFOX_CONTENT_MARKER),
            "browser content evidence must not control deployment boot success"
        );
        assert!(
            !bootsuccess.contains(TD_FIREFOX_SUPPORT_MARKER),
            "browser support evidence must not control deployment boot success"
        );
        let services = build_td_svc_conf(&SYSTEM);
        let evidence_probe = services
            .find(&format!(
                "/bin/td-compositor probe-application {FIREFOX_WINDOW_READY_SOCKET} \
                 {FIREFOX_APP_ID} {FIREFOX_CONTENT_RGB_A} \
                 {FIREFOX_CONTENT_RGB_B} 2>/dev/null"
            ))
            .expect("Firefox content evidence probe missing");
        let process_probe = services
            .find(&format!(
                "/bin/td-jail --probe-process-token {FIREFOX_NAME} -contentproc 2>/dev/null"
            ))
            .expect("Firefox content-process evidence probe missing");
        let firefox_marker = services
            .find(&format!("/bin/echo {TD_FIREFOX_BOOT_MARKER}"))
            .expect("Firefox evidence marker missing");
        let content_marker = services
            .find(&format!("/bin/echo {TD_FIREFOX_CONTENT_MARKER}"))
            .expect("Firefox content marker missing");
        let evidence_publish = services
            .find(&format!(
                "/bin/mv {FIREFOX_EVIDENCE_TMP_PATH} {FIREFOX_EVIDENCE_PATH}"
            ))
            .expect("Firefox evidence publication missing");
        let completion_publish = services
            .find(&format!(
                "/bin/mv {FIREFOX_COMPLETION_TMP_PATH} {FIREFOX_COMPLETION_PATH}"
            ))
            .expect("Firefox evidence completion publication missing");
        let success = bootsuccess
            .find(&format!("echo {SYSTEM_BOOT_SUCCESS_MARKER}"))
            .expect("boot success marker missing");
        assert!(
            leaked_fd < probe
                && probe < seccomp
                && seccomp < gate
                && gate < seccomp_gate
                && seccomp_gate < success
                && evidence_probe < process_probe
                && process_probe < evidence_publish
                && evidence_publish < firefox_marker
                && firefox_marker < content_marker
                && content_marker < completion_publish,
            "target transition must close a leaked descriptor, run the optional target filter \
             oracle, gate boot success, and keep Firefox evidence independent"
        );
    }

    /// td-util is packed, serves its whole /bin farm, and every one of those names is
    /// exercised by the greeter on the image. All three must hold together: a farm whose
    /// binary is not packed dangles, and a farm no probe runs is a cutover asserted only by
    /// symlink text — `shape_check` compares link targets and cannot execute an applet.
    #[test]
    fn td_util_serves_its_farm_and_every_name_is_probed() {
        assert!(TD_UTIL_APPLETS.contains(&"diff"));
        assert_eq!(
            td_util_probe_command("diff"),
            "/bin/diff /etc/os-release /etc/os-release"
        );
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-util}" && dest == "{root}/real-root{in:td-util}"
            )),
            "td-util must be CopyTree'd into the real root (static, empty closure)"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-util}/bin/td-util"
                        && link == "{root}/real-root/bin/td-util"
            )),
            "/bin/td-util must symlink into the store td-util package"
        );
        // Collect every step claiming each link, not the first: Step::Symlink is
        // last-writer-wins (build.rs unlinks before creating), so a name left in two farms
        // would ship whichever loop ran last while a first-match probe still found the
        // other and passed. Requiring exactly one claimant closes that and the general
        // duplicate-name hole; applet_farms_are_disjoint_... checks the same thing from the
        // list side.
        for applet in TD_UTIL_APPLETS {
            let link = format!("{{root}}/real-root/bin/{applet}");
            let targets: Vec<&str> = steps
                .iter()
                .filter_map(|s| match s {
                    Step::Symlink { target, link: l } if *l == link => Some(target.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                targets.len(),
                1,
                "exactly one Symlink step may claim /bin/{applet}, found {}: a later step \
                 silently overwrites an earlier one, so a second claimant re-points the name \
                 with nothing else noticing",
                targets.len()
            );
            assert_eq!(
                targets.first().copied(),
                Some("{in:td-util}/bin/td-util"),
                "/bin/{applet} must resolve to the staged td-util multicall"
            );
        }
        let bootsuccess = build_bootsuccess(&SYSTEM);
        // Every farm name must be probed BY ITS /bin PATH: that is what exercises the
        // shipped symlink and argv[0] dispatch. A probe over a subset would green-light
        // names it never ran.
        assert!(
            !TD_UTIL_APPLETS.is_empty(),
            "an empty farm would make every per-applet assertion below, and shape_check's \
             own farm loop, silently vacuous"
        );
        assert_eq!(
            td_util_probe_args("flock"),
            " -n -s /etc/os-release /bin/true"
        );
        for applet in TD_UTIL_APPLETS {
            // Match the WHOLE generated segment, failure branch included. Matching the name
            // alone is satisfied by the diagnostic `echo`, which also contains it — the
            // command could be deleted and this would pass. And matching everything except
            // `u=0` leaves the gate defeatable: drop that one assignment and the marker
            // prints unconditionally, so the oracle greens with a broken applet.
            let command = td_util_probe_command(applet);
            assert!(
                bootsuccess.contains(&format!(
                    "{command} >/dev/null 2>&1 || {{ echo \"td-util: /bin/{applet} \
                     failed\"; u=0; }}"
                )),
                "the health target must RUN /bin/{applet} by its literal /bin path AND clear the \
                 marker gate on failure - without the u=0 the marker is unconditional and \
                 the oracle passes a broken applet"
            );
        }
        assert!(bootsuccess.contains(
            "td_dmesg=$(/bin/dmesg) && case \"$td_dmesg\" in \
             *TD-DMESG-INCOMPLETE*) false;; *) :;; esac"
        ));
        // sha256sum with no operand reads stdin too: its probe feeds one, and
        // checks the known answer, not merely the exit status.
        assert!(bootsuccess.contains(
            "td_sha=$(printf abc | /bin/sha256sum) && [ \"$td_sha\" = \
             \"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  -\" ]"
        ));
        assert!(bootsuccess.contains(
            "td_sha=$(printf abc | /bin/sha512sum) && [ \"$td_sha\" = \
             \"ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f  -\" ]"
        ));
        // A pager with no operand reads stdin. Deriving the args above means the
        // assertion follows whatever the generator does, so state the one property
        // the derivation cannot: that `less` is given something to page.
        assert!(
            !td_util_probe_args("less").trim().is_empty(),
            "the less probe must carry an operand: with none it reads STDIN, and the \
             probe would then pass or hang depending on what td-svc happens to wire \
             /dev/stdin to for a unit with no tty"
        );
        // The marker is emitted by THIS leg, so match the whole gate: the `else healthy=0`
        // keeps a failure out of the deployment transaction, and the marker echo sits inside
        // the success branch, which is what makes an absent TD-UTIL-RUN-OK mean td-util
        // rather than "some component upstream of it failed".
        assert!(
            bootsuccess.contains(&format!(
                "[ \"$u\" = 1 ]'; then [ \"$mtu\" = 1 ] || {{ echo {TD_UTIL_RUNTIME_MARKER}; \
                 mtu=1; }}; else healthy=0; fi"
            )),
            "the health target must gate td-util health on every probed applet exiting 0, and \
             emit the td-util marker from that leg alone"
        );
    }

    /// td-init is packed, is /init and the pivot, serves its whole /bin farm, and every one
    /// of those names is exercised by the health target on the image.
    ///
    /// This farm differs from td-util's in what a mistake COSTS. A dead diagnostics symlink
    /// prints an error to somebody's terminal; a dead `/init` or `switch_root` is an image
    /// that does not boot, which the oracle reports as a 300s timeout with no cause attached.
    /// So the assertions here are about keeping every failure NAMED: one Symlink claimant per
    /// link, a probe per farm name, and — in shape_check — the shipped inittab driven through
    /// the real parser at build time.
    #[test]
    fn td_init_serves_its_farm_and_every_name_is_probed() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-init}" && dest == "{root}/real-root{in:td-init}"
            )),
            "td-init must be CopyTree'd into the real root (static, empty closure)"
        );
        // /init is the one that cannot merely dangle: the kernel's exec of it IS the boot.
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-init}/bin/td-init"
                        && link == "{root}/real-root/init"
            )),
            "/init must symlink into the store td-init package - it is PID 1"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-init}/bin/td-init"
                        && link == "{root}/real-root/bin/td-init"
            )),
            "/bin/td-init must symlink into the store td-init package"
        );
        // Collect every step claiming each link, not the first: Step::Symlink is
        // last-writer-wins, so a name left in two farms would ship whichever loop ran last
        // while a first-match probe still found the other and passed.
        for applet in td_init_applets() {
            let link = format!("{{root}}/real-root/bin/{applet}");
            let targets: Vec<&str> = steps
                .iter()
                .filter_map(|s| match s {
                    Step::Symlink { target, link: l } if *l == link => Some(target.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                targets.len(),
                1,
                "exactly one Symlink step may claim /bin/{applet}, found {}: a later step \
                 silently overwrites an earlier one, so a second claimant re-points the name \
                 with nothing else noticing",
                targets.len()
            );
            assert_eq!(
                targets.first().copied(),
                Some("{in:td-init}/bin/td-init"),
                "/bin/{applet} must resolve to the staged td-init multicall"
            );
        }
        let bootsuccess = build_bootsuccess(&SYSTEM);
        assert!(
            !TD_INIT_FARM.is_empty(),
            "an empty farm would make every per-applet assertion below, and shape_check's \
             own farm loop, silently vacuous"
        );
        // The segments are pasted inside the health target's single-quoted `sh -c '…'`
        // argument, so ONE `'` anywhere in them ends it and hands the rest to the wrong
        // shell. The rule is stated at `td_init_probe`; this is what holds it.
        for (applet, probe) in TD_INIT_FARM {
            let segment = td_init_probe(applet, probe);
            assert!(
                !segment.contains('\''),
                "the probe segment for /bin/{applet} contains a single quote, which would \
                 terminate the health target's `sh -c '...'` argument: {segment}"
            );
        }
        // Match the WHOLE generated segment, failure branch included: matching the applet
        // name alone is satisfied by the diagnostic `echo`, which also contains it, so the
        // invocation itself could be deleted and this would still pass. And matching
        // everything except the `i=0` leaves the gate defeatable — drop that one assignment
        // and the marker prints unconditionally.
        for (applet, probe) in TD_INIT_FARM {
            let segment = td_init_probe(applet, probe);
            assert!(
                bootsuccess.contains(&segment),
                "the health target must probe /bin/{applet} by its literal /bin path AND clear the \
                 marker gate on failure; expected segment:\n{segment}"
            );
            assert!(
                segment.contains("i=0"),
                "the probe for /bin/{applet} does not clear the marker gate, so the marker \
                 would print even when the applet misbehaved"
            );
        }
        // The irreversible three are probed by REFUSAL, never by invocation: a probe that
        // simply ran `/bin/reboot` would end the boot before the marker it gates.
        for applet in ["reboot", "poweroff", "halt"] {
            let probe = TD_INIT_FARM
                .iter()
                .find(|(name, _)| *name == applet)
                .map(|(_, probe)| probe);
            assert!(
                matches!(probe, Some(Probe::Refuses(_, _))),
                "/bin/{applet} must be probed through its REFUSAL - running it successfully \
                 ends the boot, so an invocation probe could never reach the marker it gates"
            );
        }
        // Same shape as td-util's: the marker belongs to THIS leg, so an absent
        // TD-INIT-RUN-OK localizes to the boot glue instead of being one of several markers
        // withheld together by whichever component happened to fail.
        assert!(
            bootsuccess.contains(&format!(
                "[ \"$i\" = 1 ]'; then [ \"$mti\" = 1 ] || {{ echo {TD_INIT_RUNTIME_MARKER}; \
                 mti=1; }}; else healthy=0; fi"
            )),
            "the health target must gate td-init health on every probe passing AND emit the \
             td-init marker from that leg alone, so an absent marker names the boot glue"
        );
        // The build-time half. These two legs are the only thing that turns "PID 1 rejects a
        // line of the shipped inittab" and "the pivot's fail-early refusal is gone" into a
        // named per-change failure instead of an image that does not come up; they run in the
        // recipe-checks tier, so nothing else here would notice their deletion.
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        assert!(
            shape.contains("init --dry-run -f \"$root/etc/inittab\""),
            "shape_check must dry-run the image's OWN /etc/inittab through the packed td-init \
             - without it an inittab line PID 1 rejects ships as an unbootable image whose \
             only symptom is the boot oracle timing out"
        );
        // Assert the two DISCRIMINATING pieces, not the phrase "not a mount point": that
        // phrase also occurs in the leg's own failure `echo`, so an assertion on it survives
        // deleting either the NEWROOT construction or the diagnostic test — the exact trap
        // this test warns about for the probe segments above.
        assert!(
            shape.contains("cp \"$tdi\" '{root}/pivot-probe/init'"),
            "shape_check must build a NEWROOT that HOLDS an init, so switch_root's earlier \
             init-resolution check cannot be what refuses - without it the mount-point guard \
             is never reached and could be deleted with this check still green"
        );
        assert!(
            shape.contains("case \"$tdipiv\" in *'not a mount point'*"),
            "shape_check must assert switch_root refused for the MOUNT-POINT reason, not merely \
             that it exited non-zero - that guard is what stands between a bad pivot and a \
             panicked kernel, and every other failure also exits non-zero"
        );
        // …and the farm loop is fed the whole farm, expanded — a placeholder left unreplaced
        // would iterate over the literal token and verify nothing.
        assert!(
            shape.contains(&format!("for a in {}; do", td_init_applets().join(" "))),
            "shape_check must loop over the EXPANDED td-init farm, verifying each /bin symlink \
             against the packed binary's own --list"
        );
    }

    /// td-login is packed, owns `/bin/login`, and the credential switch it performs is
    /// VERIFIED on the image rather than assumed.
    ///
    /// The stock console and health probes exercise the session machinery;
    /// unit tests cover login's basename route and the shape check pins its link.
    /// The readback catches a working session with unexpected credentials, which
    /// an ordinary successful boot cannot detect.
    #[test]
    fn td_login_serves_its_farm_and_the_credential_switch_is_verified() {
        // td-login/threat-model/privilege-drop.md says td-login is never installed setuid-root, and
        // creds::apply refuses to switch unless all four uid columns are 0 so that a
        // setuid exec cannot reach the switch. This is the other half: the shipped
        // artifact is inspected, because the crate's own tests can only see modes
        // td-login itself constructs, never the one the packer left on the file.
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        assert!(
            shape.contains("*[sS]*)") && shape.contains("setuid/setgid bit"),
            "the shape check must refuse a packed td-login carrying a setuid or \
             setgid bit"
        );

        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-login}" && dest == "{root}/real-root{in:td-login}"
            )),
            "td-login must be CopyTree'd into the real root (static, empty closure)"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-login}/bin/td-login"
                        && link == "{root}/real-root/bin/td-login"
            )),
            "/bin/td-login must symlink into the store td-login package - the health target \
             runs `td-login verify-credentials` by that path"
        );
        // Exactly one Symlink step per farm name: Step::Symlink is last-writer-wins, so a
        // name left in two farms would ship whichever loop ran last while a first-match probe
        // still found the other and passed.
        assert!(
            !TD_LOGIN_APPLETS.is_empty(),
            "an empty farm makes this vacuous"
        );
        for applet in TD_LOGIN_APPLETS {
            let link = format!("{{root}}/real-root/bin/{applet}");
            let targets: Vec<&str> = steps
                .iter()
                .filter_map(|s| match s {
                    Step::Symlink { target, link: l } if *l == link => Some(target.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                targets.len(),
                1,
                "exactly one Symlink step may claim /bin/{applet}, found {}",
                targets.len()
            );
            assert_eq!(
                targets.first().copied(),
                Some("{in:td-login}/bin/td-login"),
                "/bin/{applet} must resolve to the staged td-login multicall"
            );
        }
        // No subcommand gets a /bin name: none is an applet, and a farm-less /bin
        // entry is one no list in this file accounts for and no shape check verifies.
        // Roster hygiene rather than a boundary — `/bin/td-login` is a shipped symlink,
        // so the subcommand is reachable either way; `creds::may_switch` is the gate.
        for subcommand in ["verify-credentials", "exec-as", "exec-service-as"] {
            assert!(
                !packed_bin_names().iter().any(|n| n == subcommand),
                "{subcommand} is a subcommand, not an applet; it must not be packed into /bin"
            );
        }
        // No `su` at all
        // (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch):
        // no farm serves it, nothing packs it, and the shape check refuses one in the packed tree.
        assert!(!packed_bin_names().iter().any(|n| n == "su"));
        assert!(steps.iter().all(|s| !matches!(
            s,
            Step::Symlink { link, .. } if link == "{root}/real-root/bin/su"
        )));
        assert!(shape.contains(
            "{ [ -e \"$root/bin/su\" ] || [ -L \"$root/bin/su\" ]; } && { echo 'root tree: /bin/su is packed"
        ));

        // The health target must RUN the readback through exec-primary — the shipped
        // credential switch — and clear the marker gate when it disagrees.
        let bootsuccess = build_bootsuccess(&SYSTEM);
        let user = SYSTEM
            .users
            .iter()
            .find(|user| user.name == SYSTEM.autologin)
            .expect("the autologin user resolves");
        let groups: Vec<String> = supplementary_gids(&SYSTEM, user.name)
            .iter()
            .map(|gid| gid.to_string())
            .collect();
        assert!(
            bootsuccess.contains(&format!("{PRIMARY_PROBE_LAUNCHER} /bin/sh -c 'l=1;")),
            "the td-login leg must run THROUGH exec-primary as the login user: that IS the \
             credential switch under test, and a leg run as root would verify nothing"
        );
        assert!(
            bootsuccess.contains(&format!(
                "/bin/td-login verify-credentials --uid {} --gid {} --groups \"{}\"",
                user.uid,
                user.gid,
                groups.join(",")
            )),
            "the health target must read the switched process's credentials back with the \
             uid, gid and supplementary set the shipped /etc/passwd and /etc/group imply, \
             and must QUOTE the group list: a user with no supplementary groups yields an \
             empty value that an unquoted --groups drops from the argv entirely, so the \
             probe errors and the marker is withheld on a healthy image"
        );
        // The EMPTY case, which the stock SYSTEM never exercises because tester is in
        // wheel — and which is the whole reason the value is quoted. An unquoted empty
        // list vanishes from the argv, `--groups` then has no argument, and the probe
        // errors on a healthy image.
        const LONE: &[User] = &[User {
            name: "solo",
            uid: 1001,
            gid: 1001,
            gecos: "No Groups",
            home: "/home/solo",
            shell: "/bin/sh",
            groups: &[],
            passwordless: true,
            service_only: false,
        }];
        let lone = SystemDef {
            autologin: "solo",
            users: LONE,
            ..SYSTEM
        };
        assert!(supplementary_gids(&lone, "solo").is_empty());
        assert!(
            td_login_probe(&lone).contains("--groups \"\" ||"),
            "a user with no supplementary groups must still produce a well-formed, \
             QUOTED empty --groups value: {}",
            td_login_probe(&lone)
        );
        // A SystemDef whose autologin user does not resolve must produce a probe that
        // FAILS, never an empty one: `sh -c ''` exits 0 and would print the marker
        // unconditionally.
        assert!(
            td_login_probe(&SystemDef {
                autologin: "nobody-here",
                ..SYSTEM
            })
            .contains("false"),
            "an unresolvable autologin user must yield a failing probe, not an empty one"
        );
        // The gate, not just the command: without `l=0` on the failure branch the marker is
        // unconditional and the oracle greens a switch that left a residual group attached.
        assert!(
            bootsuccess.contains("l=0; }; [ \"$l\" = 1 ]"),
            "a failed readback must clear the marker gate"
        );
        // Both halves gate the ONE marker: the unprivileged readback through `exec-primary`, and
        // the root-side `exec-as` that starts a session of its own. They are `&&`ed
        // rather than given a marker each because they prove the same thing — that this
        // crate's credential switch produced the credentials it named — through the two
        // front ends a supervised image actually uses.
        assert!(
            bootsuccess.contains(&format!(
                "[ \"$l\" = 1 ]' && {}; then [ \"$mtl\" = 1 ] || {{ echo \
                 {TD_LOGIN_RUNTIME_MARKER}; mtl=1; }}; else healthy=0; fi",
                td_login_exec_as_probe(&SYSTEM)
            )),
            "the health target must emit the td-login marker from that leg alone, so an \
             absent TD-LOGIN-RUN-OK names the credential switch rather than some component \
             upstream of it"
        );
        // The fixture uses `exec-as`, while this independent health leg verifies
        // its credential readback. Its ROOT placement is already pinned by the
        // whole-leg assertion above, so nothing here repeats that.
        let exec_as = td_login_exec_as_probe(&SYSTEM);
        assert!(
            exec_as.contains(
                "/bin/td-login exec-as \"$health_user\" -- /bin/td-login verify-credentials"
            ),
            "the exec-as leg must point exec-as at the readback, so the process reporting \
             the switch is the one exec-as started: {exec_as}"
        );
        // The empty supplementary set, for `td_login_probe`'s reason and against this
        // probe's own independent copy of the formatting: an unquoted empty value
        // vanishes from the argv, leaving `--groups` with no argument, and td-audio's
        // `audio` uid is exactly the account that will have none.
        assert!(
            td_login_exec_as_probe(&lone).contains("--groups \"\" ||"),
            "exec-as must quote an empty group list too: {}",
            td_login_exec_as_probe(&lone)
        );
        // Fail-closed, asserted on the DIAGNOSTIC rather than on `false`: the success
        // path ends `…; false; }; }` too, so a `contains("false")` here would be
        // satisfied by either branch and would green a probe that resolved a
        // non-existent user to the ordinary text.
        let unresolvable = td_login_exec_as_probe(&SystemDef {
            autologin: "nobody-here",
            ..SYSTEM
        });
        assert!(
            unresolvable.contains("no autologin user to exec-as")
                && !unresolvable.contains("exec-as nobody-here"),
            "an unresolvable autologin user must yield a failing exec-as leg that says \
             so, not an empty one and not an ordinary one: {unresolvable}"
        );
        // ...and the group set must be DERIVED from the generated /etc/group, not a constant
        // that quietly stops matching it. wheel is the membership the stock SYSTEM grants.
        // The primary also observes its services, on the desktop as on a
        // server.
        for sys in [&SERVER, &SYSTEM] {
            assert_eq!(supplementary_gids(sys, "tester"), vec![10, SVC_LOG_GID]);
            assert_eq!(
                build_group(sys)
                    .lines()
                    .filter(|line| line.starts_with("svc-log:"))
                    .collect::<Vec<_>>(),
                ["svc-log:x:988:tester"]
            );
        }
        assert_eq!(
            supplementary_gids(&SYSTEM, "tester"),
            vec![10, SVC_LOG_GID],
            "the shipped /etc/group grants tester wheel(10) and svc-log and nothing else; if \
             that changed deliberately, the probe follows it automatically and this line \
             records the new expectation"
        );
        assert!(
            supplementary_gids(&SYSTEM, "root").is_empty(),
            "a user's PRIMARY group must not appear in the supplementary set: build_group \
             writes those lines with an empty member field, and td-login folds the primary \
             gid in itself"
        );
    }

    /// The account-name grammar this recipe enforces is the one td-login enforces.
    ///
    /// Two different graders would be worse than one: a name this accepted but
    /// `login` refused would ship an image whose auto-login user cannot log in, and a
    /// name td-login accepted but this refused would block a legitimate tailoring.
    /// The charset is copied across a crate boundary, so it is pinned to the source
    /// it came from — and the injection cases are asserted here rather than left to
    /// the reader to believe.
    #[test]
    fn the_account_grammar_matches_the_one_td_login_uses() {
        let source =
            super::super::td_login::source("login").expect("the recipe embeds src/login.rs");
        assert!(
            source.contains("b'.' | b'_' | b'-'"),
            "td-login's plausible_name no longer uses this charset; re-derive \
             valid_account_name from it"
        );
        for good in ["root", "tester", "td.user", "a_b-c"] {
            assert!(
                valid_account_name(good),
                "{good} should be a legal account name"
            );
        }
        // Each of these reaches a ROOT shell unquoted through /etc/rootcheck,
        // /etc/bootsuccess or /etc/autologin, or restructures /etc/passwd.
        for bad in [
            "",
            "$(id)",
            "`id`",
            "a b",
            "a;id",
            "a:x:0:0::/root:/bin/sh",
            "a\nroot",
            "a$IFS",
            "*",
            "verylongnameverylongnameverylongnameverylong",
        ] {
            assert!(
                !valid_account_name(bad),
                "{bad:?} must be refused: it is embedded unquoted in generated root shell"
            );
        }
        // ...and the shipped definition passes its own guard.
        for user in SYSTEM.users {
            assert!(valid_account_name(user.name));
        }
    }

    /// The flags the health probe spells out must be flags td-login actually parses.
    ///
    /// `verify-credentials --uid/--gid/--groups` is copied by hand across a crate boundary,
    /// exactly like td-init's refusal diagnostics. Rename one and the probe fails on a
    /// HEALTHY image: TD-LOGIN-RUN-OK is withheld, and the only thing that would have caught
    /// it is a manual qemu-boot-system run. The recipe already embeds the source via
    /// `include_str!`, so the link costs nothing.
    #[test]
    fn the_credential_readback_probe_uses_flags_td_login_parses() {
        let source =
            super::super::td_login::source("main").expect("the td-login recipe embeds src/main.rs");
        for spelling in ["verify-credentials", "--uid", "--gid", "--groups"] {
            assert!(
                source.contains(spelling),
                "the health probe spells {spelling:?}, which does not appear in \
                 td-login/src/main.rs - the readback would fail on a healthy image and \
                 withhold TD-LOGIN-RUN-OK"
            );
        }
        // ...and the probe the recipe generates is built from exactly those.
        let probe = td_login_probe(&SYSTEM);
        assert!(probe.contains("verify-credentials"), "probe: {probe}");
        assert!(probe.starts_with("l=1;"), "probe: {probe}");
    }

    /// Every diagnostic a refusal probe waits for must exist in the applet that emits it.
    ///
    /// `Probe::Refuses` asserts on td-init's own words — "unrecognised argument", "refusing to
    /// switch", "usage: cttyhack" — copied by hand across a crate boundary. Americanise one
    /// spelling or reword one refusal and the probe stops matching: the marker is withheld on
    /// a HEALTHY image, and the only thing that would have caught it is a manual
    /// qemu-boot-system run, which no gate runs. The recipe already
    /// embeds every applet source via `include_str!`, so the link costs nothing.
    #[test]
    fn every_expected_refusal_is_a_string_the_applet_actually_emits() {
        // applet -> the module that implements it (reboot/poweroff/halt are one module, and
        // so are mount/umount — they share the mount-table reading).
        fn module(applet: &str) -> &str {
            match applet {
                "reboot" | "poweroff" | "halt" => "halt",
                "switch_root" => "switchroot",
                "umount" => "mount",
                "zram-swap" => "zramswap",
                other => other,
            }
        }
        let mut checked = 0;
        for (applet, probe) in TD_INIT_FARM {
            let Probe::Refuses(_, says) = probe else {
                continue;
            };
            let name = module(applet);
            let source = super::super::td_init::module_source(name)
                .unwrap_or_else(|| panic!("td-init embeds no module `{name}` for /bin/{applet}"));
            assert!(
                source.contains(says),
                "the probe for /bin/{applet} waits for {says:?}, which does not appear in \
                 td-init/src/{name}.rs - the applet was reworded and the probe now withholds \
                 TD-INIT-RUN-OK on a healthy image"
            );
            checked += 1;
        }
        assert!(
            checked >= 5,
            "expected every refusal probe to be pinned, checked only {checked}"
        );
    }

    /// The desktop's swap is proven on the booted image inside the td-init leg, so an
    /// absent TD-INIT-RUN-OK names it; the server has no swap and no such probe.
    #[test]
    fn only_the_desktop_health_target_proves_its_zram_swap() {
        assert!(!ZRAM_SWAP_PROBE.contains('\''));
        assert!(ZRAM_SWAP_PROBE.contains("i=0"));
        assert!(
            build_bootsuccess(&SYSTEM).contains(&format!("{ZRAM_SWAP_PROBE}[ \"$i\" = 1 ]'; then"))
        );
        assert!(!build_bootsuccess(&SERVER).contains("/dev/zram0"));
        assert!(build_desktop_td_svc_conf().contains("[zram]\ntype=oneshot\nexec=/bin/zram-swap\n"));
        assert!(build_desktop_td_svc_conf().contains(
            "[oom-watch]\ntype=daemon\nexec=/bin/td-svc oom-watch\nafter=td-firstboot\n\
             restart=always\nlog=/var/log/svc/oom-watch.log\nconsole=yes\n\n"
        ));
        assert!(!build_server_td_svc_conf().contains("oom-watch"));
    }

    /// Every script that decides to end the boot must go through td-svc.
    ///
    /// Under busybox `/bin/reboot` signalled PID 1 into `::shutdown:/etc/shutdown`. td-init
    /// supervises with NO signals, so that action does not exist and nothing catches a bare
    /// `exec /bin/reboot`: services stay running, /var stays mounted (unclean Btrfs) and the
    /// shutdown marker never prints. The rule used to be "run /etc/shutdown first", which each
    /// initiator satisfied by inlining the teardown; that stopped being enough once td-svc had
    /// units to stop, because the teardown is now a SEQUENCE (stop every unit in reverse
    /// dependency order, then /etc/shutdown, then the power applet) and only td-svc knows it.
    /// So the invariant tightened: the power applets belong to td-svc alone, and a generated
    /// script asks for one by NAMING it to td-svc.
    ///
    /// Scanning every generated /etc file, not the one initiator that existed when the rule was
    /// written: `/etc/bootfail` became a second one while an earlier branch was in review, and
    /// a per-file assertion would not have noticed.
    #[test]
    fn reboots_run_the_teardown_first() {
        assert_eq!(
            power_initiators(&SYSTEM),
            2,
            "expected exactly the two known power initiators (tty-session, bootfail), each \
             asking td-svc; a new one must ask it too, and a vanished one means this stopped \
             covering it"
        );
        assert_eq!(
            power_initiators(&SERVER),
            1,
            "a server's one power initiator is healthwatch"
        );
    }

    /// Every generated /etc file of `sys` asks td-svc for a power transition
    /// rather than running an applet or the teardown itself; the count of
    /// such requests.
    fn power_initiators(sys: &SystemDef) -> usize {
        // The refusal PROBES name the applets on purpose — with a bogus argument they must
        // refuse — so strip the generated probe segments first; they are the one invocation
        // that does not end a boot.
        // All three applets, not just reboot: poweroff and halt end a boot identically, so a
        // script switched to either would escape a reboot-only scan while the count still held.
        const POWER: &[&str] = &["reboot", "poweroff", "halt"];
        let mut initiators = 0;
        for (name, body, _) in etc_files(sys).unwrap() {
            let mut body = body;
            for (applet, probe) in TD_INIT_FARM {
                body = body.replace(&td_init_probe(applet, probe), "");
            }
            for applet in POWER {
                // Match `/bin/reboot`, not `exec /bin/reboot`: a caller that drops the `exec`
                // still reboots, and still skips the teardown, so keying on the `exec` would
                // let exactly that edit through (Agy review).
                assert!(
                    !body.contains(&format!("/bin/{applet}")),
                    "/etc/{name} runs /bin/{applet} directly - the power applets belong to \
                     td-svc, which stops every unit in reverse dependency order and runs \
                     /etc/shutdown before exec'ing one; calling it here resets the machine \
                     with services still running and no marker printed"
                );
                initiators += body.matches(&format!("/bin/td-svc {applet}")).count();
            }
            // The teardown script is td-svc's to run, at the point in the sequence where every
            // unit is already down. An initiator that also runs it directly runs it twice, the
            // first time against a live system.
            assert!(
                !body.contains("/etc/shutdown"),
                "/etc/{name} runs /etc/shutdown itself - td-svc runs it, after the units are \
                 stopped; running it here unmounts /var out from under them"
            );
        }
        initiators
    }

    /// td-netd must be packed and symlinked into /bin, and resolv.conf/hosts must be
    /// /etc symlinks into writable /run so the daemon can (re)write them under the
    /// read-only erofs root. A refactor that drops the CopyTree, the /bin symlink, or
    /// reverts the /etc files to plain writes would silently break network bring-up.
    #[test]
    fn td_netd_is_packed_and_etc_is_run_backed() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-netd}" && dest == "{root}/real-root{in:td-netd}"
            )),
            "td-netd package must be CopyTree'd into the real root (static, empty closure)"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-netd}/bin/td-netd"
                        && link == "{root}/real-root/bin/td-netd"
            )),
            "/bin/td-netd must symlink into the store td-netd package"
        );
        for name in ["resolv.conf", "hosts"] {
            let link = format!("{{root}}/real-root/etc/{name}");
            let target = format!("/run/{name}");
            assert!(
                steps.iter().any(|s| matches!(
                    s,
                    Step::Symlink { target: t, link: l } if *t == target && *l == link
                )),
                "/etc/{name} must be a symlink into /run (writable under the read-only /etc)"
            );
            // And NOT also written as a plain file (a WriteFile would shadow the symlink).
            assert!(
                steps.iter().all(|s| !matches!(
                    s,
                    Step::WriteFile { path, .. } if *path == link
                )),
                "/etc/{name} must be a /run symlink only, never a plain WriteFile"
            );
        }
    }

    /// No `@PLACEHOLDER@` survives into the shipped shape check.
    ///
    /// The script is built by `.replace`-ing tokens into a literal, so a token added to
    /// the text and not to the replace chain stays in the shell verbatim. That does not
    /// fail loudly: `for f in ... @TD_SVC_CONF_NAME@ ...` iterates over the literal token
    /// and asserts a file by that name exists, and `check -f "$root@TD_SVC_CONF@"` reads a
    /// path that cannot exist. Both would red the build, but for a reason that names the
    /// token rather than the check, and a token in a position the shell simply ignores
    /// would verify nothing at all and stay green. Cheaper to assert none survive.
    #[test]
    fn the_shape_check_ships_no_unreplaced_placeholders() {
        let shape = shape_check(&TEST_ALLOC, &SYSTEM);
        let mut left: Vec<String> = Vec::new();
        let mut rest = shape.as_str();
        while let Some(open) = rest.find('@') {
            let after = rest.get(open.saturating_add(1)..).unwrap_or_default();
            match after.find('@') {
                Some(close) => {
                    let token = after.get(..close).unwrap_or_default();
                    if !token.is_empty()
                        && token
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
                    {
                        left.push(format!("@{token}@"));
                    }
                    rest = after.get(close.saturating_add(1)..).unwrap_or_default();
                }
                None => break,
            }
        }
        assert!(
            left.is_empty(),
            "shape_check still contains {left:?}; add each to the .replace chain, or the \
             shipped script tests a literal token instead of what it names"
        );
    }

    /// One path, three consumers, and nothing that lets them drift.
    ///
    /// The doc on TD_SVC_CONF used to claim this and it was not true: `etc_files` spelled
    /// "td-svc.conf" literally and shape_check spelled "$root/etc/td-svc.conf" literally,
    /// so only the inittab used the const. Moving TD_SVC_CONF left every test green — the
    /// inittab assertion builds its expected line from the same const, so it is a
    /// tautology — while the image shipped PID 1 naming a file nothing generated.
    ///
    /// That failure is silent AND terminal: td-svc handed a missing table prints one line
    /// and idles forever with zero units, and since it has no exit path PID 1 never
    /// respawns it. No console, no sshd, no network, no diagnostic after the first line.
    /// So the relationship gets a test rather than a comment.
    #[test]
    fn the_unit_table_path_has_exactly_one_source_of_truth() {
        assert!(
            TD_SVC_CONF.starts_with("/etc/"),
            "TD_SVC_CONF must live under /etc: etc_files is what generates it, and \
             td_svc_conf_etc_name derives the filename by stripping that prefix"
        );
        let name = td_svc_conf_etc_name();
        assert_eq!(
            format!("/etc/{name}"),
            TD_SVC_CONF,
            "the generated /etc entry and the path PID 1 names must be the same file"
        );
        assert!(
            !name.contains('/'),
            "TD_SVC_CONF must sit directly in /etc: etc_files writes a flat name, so a \
             nested path would generate nothing and PID 1 would name a missing file"
        );
        // The inittab's -f, spelled out rather than rebuilt from the const, so this is
        // not the tautology it replaces.
        assert!(
            build_inittab(&SYSTEM).contains("/bin/td-svc run -f /etc/td-svc.conf"),
            "PID 1's only respawn line must name the generated table literally"
        );
        // And the file really is generated at that name.
        assert!(
            etc_files(&SYSTEM)
                .unwrap()
                .iter()
                .any(|(n, _, _)| *n == name),
            "no etc_files entry generates {name}, so PID 1 would exec td-svc against a \
             path that does not exist"
        );
    }

    /// td-sh must be PACKED into the real root, not merely symlinked and listed
    /// as an input — the same rent td-svc pays below, for the same reason.
    ///
    /// This one is the shell, so the blast radius is everything: with the
    /// `CopyTree` gone the real root's `/bin/sh` is a symlink to nothing, which
    /// takes out getty -> login -> the operator's session, `/etc/rootcheck`,
    /// `/etc/bootsuccess`, `/etc/autologin` and every td-svc job, since each is
    /// a script this binary interprets. Confirmed by deleting the step: the
    /// whole host suite stayed green, and only `shape_check` — the last of 146
    /// steps, in the recipe-checks tier — would have said so. That is precisely
    /// the failure class this commit closed for the cpio half, left open for
    /// the real-root half of its own new binary.
    #[test]
    fn td_sh_is_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-sh}" && dest == "{root}/real-root{in:td-sh}"
            )),
            "td-sh must be CopyTree'd into the real root (static, empty closure) - a \
             symlink alone dangles on the image and /bin/sh interprets every script \
             the boot runs"
        );
        // Both names, because `ash` is not decoration: a script spelling it must
        // reach the same binary `sh` does or the two are a difference nothing
        // tests, and the farm is what makes them one.
        for applet in TD_SH_APPLETS {
            assert!(
                steps.iter().any(|s| matches!(
                    s,
                    Step::Symlink { target, link }
                        if target == "{in:td-sh}/bin/td-sh"
                            && link == &format!("{{root}}/real-root/bin/{applet}")
                )),
                "/bin/{applet} must symlink into the store td-sh package"
            );
        }
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        assert!(
            native_inputs.iter().any(|i| i == "td-sh"),
            "td-sh must be a declared native input, or {{in:td-sh}} does not resolve"
        );
    }

    /// td-svc must be PACKED, not merely symlinked and listed as an input.
    ///
    /// This test exists because its absence was the bug: the cutover added the /bin/td-svc
    /// symlink and the native_inputs entry and stopped there, and nothing on the host
    /// noticed. A store item reaches the erofs root by CopyTree (static) or
    /// StageRuntimeClosure (dynamic); being a recipe INPUT only makes the path resolvable
    /// at build time. So the symlink resolved in the recipe text and dangled on the image,
    /// and since PID 1's only respawn line execs it, the machine would have come up with
    /// no identity, no network, no sshd and no console — the shape check says exactly
    /// that, but shape_check runs in the recipe-checks tier, which needs the loop
    /// toolchain. Every other packed binary here has a test of this shape; this one is td-svc
    /// paying the same rent.
    #[test]
    fn td_svc_is_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-svc}" && dest == "{root}/real-root{in:td-svc}"
            )),
            "td-svc must be CopyTree'd into the real root (static, empty closure) - a \
             symlink alone dangles on the image and PID 1's only respawn line execs nothing"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-svc}/bin/td-svc"
                        && link == "{root}/real-root/bin/td-svc"
            )),
            "/bin/td-svc must symlink into the store td-svc package"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        assert!(
            native_inputs.iter().any(|i| i == "td-svc"),
            "td-svc must be a declared native input, or {{in:td-svc}} does not resolve"
        );
    }

    /// td-busd must be PACKED, not merely symlinked and listed as an input.
    ///
    /// The same rent td-svc pays above, for the same reason and with one extra
    /// one. Being a recipe INPUT makes `{in:td-busd}` resolve at build time and
    /// puts nothing on the image; only a CopyTree (static) or a
    /// StageRuntimeClosure (dynamic) does that. So a symlink alone resolves in
    /// the recipe text and dangles on the erofs root.
    ///
    /// The extra reason is that this one would be quiet. td-svc dangling means
    /// PID 1 execs nothing and the machine has no userland; a dangling
    /// /bin/td-busd means one daemon fails to start, td-svc restarts it for
    /// ever, and the only thing that notices is the health probe — which runs
    /// in `shape_check`'s tier, needs the loop toolchain, and so is exactly the
    /// tier a host-side change cannot reach. This test is what makes the
    /// mistake visible where the change is made.
    #[test]
    fn td_busd_is_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-busd}" && dest == "{root}/real-root{in:td-busd}"
            )),
            "td-busd must be CopyTree'd into the real root (static, empty closure) - a \
             symlink alone dangles on the image and the busd unit execs nothing"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-busd}/bin/td-busd"
                        && link == "{root}/real-root/bin/td-busd"
            )),
            "/bin/td-busd must symlink into the store td-busd package - the busd \
             unit names it in full, in both its exec and its ready line"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        assert!(
            native_inputs.iter().any(|i| i == "td-busd"),
            "td-busd must be a declared native input, or {{in:td-busd}} does not resolve"
        );
    }

    /// td-busd's rent again, for the fetch service: `{in:td-net}` resolves at
    /// build time because td-net is an input, and only the CopyTree puts the
    /// package on the image. A dangling /bin/td-fetchd is quiet in the same
    /// way — the fetchd unit never becomes ready, td-svc restarts it for
    /// ever, and mail, news and the fetch evidence, which require it, are
    /// skipped — so the mistake is made visible here, and in the root-tree
    /// shape check that names the link and the packed binary behind it.
    #[test]
    fn td_net_is_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        for applet in ["td-feed", "td-app"] {
            assert!(
                steps.iter().any(|step| matches!(step,
                    Step::Symlink { target, link }
                        if target == "{in:td-net}/bin/td-net"
                            && link == &format!("{{root}}/real-root/bin/{applet}")
                )),
                "the installed control-plane applet must be available: {applet}"
            );
        }
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::CopyTree { from, dest }
                    if from == "{in:td-net}" && dest == "{root}/real-root{in:td-net}"
            )),
            "td-net must be CopyTree'd into the real root (static, empty closure) - a \
             symlink alone dangles on the image and the fetchd unit execs nothing"
        );
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Symlink { target, link }
                    if target == "{in:td-net}/bin/td-net"
                        && link == "{root}/real-root/bin/td-fetchd"
            )),
            "/bin/td-fetchd must symlink to the store td-net multicall - the fetchd \
             unit names it in full, in its exec, ready and evidence lines"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        assert!(
            native_inputs.iter().any(|i| i == "td-net"),
            "td-net must be a declared native input, or {{in:td-net}} does not resolve"
        );
    }

    #[test]
    fn td_taskmgr_is_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::CopyTree { from, dest }
                    if from == "{in:td-taskmgr}"
                        && dest == "{root}/real-root{in:td-taskmgr}"
            )),
            "td-taskmgr must be CopyTree'd into the immutable root"
        );
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::Symlink { target, link }
                    if target == "{in:td-taskmgr}/bin/td-taskmgr"
                        && link == "{root}/real-root/bin/td-taskmgr"
            )),
            "/bin/td-taskmgr must name the staged static package"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        assert!(
            native_inputs.iter().any(|input| input == "td-taskmgr"),
            "td-taskmgr must be a declared native input"
        );
    }

    #[test]
    fn td_agent_is_packed_beside_its_jail_its_tools_and_its_relay() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::CopyTree { from, dest }
                    if from == "{in:td-agent}"
                        && dest == "{root}/real-root{in:td-agent}"
            )),
            "td-agent must be CopyTree'd into the immutable root"
        );
        for (target, link) in [
            ("{in:td-agent}/bin/td-agent", "/bin/td-agent"),
            ("{in:td-jail}/bin/td-jail", "/bin/td-jail"),
            ("{in:td-txt}/bin/td-txt", "/bin/td-txt"),
            ("{in:td-net}/bin/td-net", "/bin/td-egressd"),
        ] {
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::Symlink { target: t, link: l }
                        if t == target && *l == format!("{{root}}/real-root{link}")
                )),
                "{link} must name {target}"
            );
        }
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        for input in ["td-agent", "td-jail", "td-txt", "td-net", "git-x86-64"] {
            assert!(
                native_inputs.iter().any(|i| i == input),
                "{input} must be a declared native input: td-agent runs it"
            );
        }
        // The relay where td-agent looks for it, under the UI user's runtime
        // directory, as the fetch service's socket is.
        assert_eq!(
            unit_key("egressd", "exec").as_deref(),
            Some(
                "/bin/td-login exec-primary -- /bin/td-egressd run --socket /run/user/1000/td-egress/socket"
            )
        );
        assert_eq!(
            unit_key("egressd", "ready").as_deref(),
            Some("/bin/td-login exec-primary -- /bin/td-egressd probe /run/user/1000/td-egress/socket")
        );
        assert_eq!(unit_key("egressd", "requires").as_deref(), Some("seat"));
        assert_eq!(unit_key("egressd", "restart").as_deref(), Some("always"));
    }

    #[test]
    fn td_review_is_packed_beside_the_images_git() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::CopyTree { from, dest }
                    if from == "{in:td-review}"
                        && dest == "{root}/real-root{in:td-review}"
            )),
            "td-review must be CopyTree'd into the immutable root"
        );
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::Symlink { target, link }
                    if target == "{in:td-review}/bin/td-review"
                        && link == "{root}/real-root/bin/td-review"
            )),
            "/bin/td-review must name the staged static package"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        for input in ["td-review", "git-x86-64"] {
            assert!(
                native_inputs.iter().any(|i| i == input),
                "{input} must be a declared native input: td-review runs git"
            );
        }
    }

    #[test]
    fn the_static_desktop_programs_are_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        for name in [
            "td-photo",
            "td-editor",
            "td-pass",
            "td-desktop",
            "td-dua",
            "td-software",
            "td-mixer",
            "td-sandbox",
        ] {
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::CopyTree { from, dest }
                        if from == &format!("{{in:{name}}}")
                            && dest == &format!("{{root}}/real-root{{in:{name}}}")
                )),
                "{name} must be CopyTree'd into the immutable root"
            );
            assert!(
                steps.iter().any(|step| matches!(
                    step,
                    Step::Symlink { target, link }
                        if target == &format!("{{in:{name}}}/bin/{name}")
                            && link == &format!("{{root}}/real-root/bin/{name}")
                )),
                "/bin/{name} must name the staged static package"
            );
            assert!(
                native_inputs.iter().any(|input| input == name),
                "{name} must be a declared native input"
            );
        }
    }

    #[test]
    fn td_portal_is_packed_and_not_merely_symlinked() {
        let steps = real_root_steps(&TEST_ALLOC, &SYSTEM).unwrap();
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::CopyTree { from, dest }
                    if from == "{in:td-portal}"
                        && dest == "{root}/real-root{in:td-portal}"
            )),
            "td-portal must be CopyTree'd into the immutable root"
        );
        assert!(
            steps.iter().any(|step| matches!(
                step,
                Step::Symlink { target, link }
                    if target == "{in:td-portal}/bin/td-portal"
                        && link == "{root}/real-root/bin/td-portal"
            )),
            "/bin/td-portal must name the staged static package"
        );
        let native_inputs = recipe().native_inputs.expect("system native inputs");
        assert!(
            native_inputs.iter().any(|input| input == "td-portal"),
            "td-portal must be a declared native input"
        );
    }
}

#[cfg(test)]
#[path = "../../../td-firstboot/src/principals.rs"]
#[allow(dead_code)]
mod principal_schema;

#[cfg(test)]
mod principal_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn installer_primary_name_preflight_checks_the_generated_account_tables() {
        let registry = principal_schema::Registry::parse(&build_principals(&SYSTEM)).unwrap();
        let passwd = build_passwd(&SYSTEM);
        let group = build_group(&SYSTEM);
        for name in [UI_USER, "alice", "user_2"] {
            registry.check_primary_name(&passwd, &group, name).unwrap();
        }
        for name in [
            "root",
            "profiler",
            "wheel",
            "tty",
            "profiler-read",
            "tdc1000",
            "tdb1000",
            "tdp1000",
            "tda65536",
            "tdw98304",
        ] {
            assert!(
                registry.check_primary_name(&passwd, &group, name).is_err(),
                "accepted {name}"
            );
        }
    }

    /// The image's principal table reserves the session's accounts and no
    /// application, and its passwd and group name no application account:
    /// those are the workload account ledger's rows.
    #[test]
    fn deployment_principals_parse_and_cannot_alias_system_credentials() {
        let registry = principal_schema::Registry::parse(&build_principals(&SYSTEM)).unwrap();
        registry
            .verify_accounts(&build_passwd(&SYSTEM), &build_group(&SYSTEM))
            .unwrap();
        let session = registry.session(UI_UID).unwrap();
        assert_eq!(
            (session.compositor, session.broker, session.portal),
            (993, 992, 991)
        );
        assert_eq!(registry.applications().count(), 0);
        for uid in [65536, 65537, 65538, 65539, 65540] {
            assert!(!build_passwd(&SYSTEM).contains(&format!(":{uid}:")));
            assert!(!build_group(&SYSTEM).contains(&format!(":{uid}:")));
        }
        // Claude Code shipped as 65539 until it left td. An install enrolled
        // then keeps that reservation in its retained table, and firstboot
        // imports it into the ledger: the union still enrolls and verifies
        // against accounts that do not name it, and no later deployment can
        // reuse the UID.
        let prior = principal_schema::Registry::parse(&format!(
            "{}application\t1000\tclaude\t65539\napplication\t1000\tfirefox\t65536\n",
            build_principals(&SYSTEM)
        ))
        .unwrap();
        let retained = prior.enroll(&registry).unwrap();
        assert_eq!(retained.application(UI_UID, "claude").unwrap().uid, 65539);
        retained
            .verify_accounts(&build_passwd(&SYSTEM), &build_group(&SYSTEM))
            .unwrap();
        assert!(build_td_svc_conf(&SYSTEM).contains("--application-primary --enroll-principals\n"));
        assert!(etc_files(&SYSTEM)
            .unwrap()
            .iter()
            .any(|(name, contents, exec)| *name == "td-principals.tsv"
                && *contents == build_principals(&SYSTEM)
                && !exec));
    }

    /// td-firstboot seeds the workload account ledger with its carried rows
    /// and the retained reservations, and the image build's
    /// `check-principals` refuses an application the image ships without a
    /// carried row. Every shipped application's uid constant is its carried
    /// row.
    #[test]
    fn the_account_ledger_carries_every_shipped_application_uid() {
        use td_engine::workload_accounts::{Kind, Ledger};
        let registry = principal_schema::Registry::parse(&build_principals(&SYSTEM)).unwrap();
        let carried = Ledger::default().seed([]).unwrap();
        let seeded = carried
            .seed(
                registry
                    .applications()
                    .map(|application| (application.name.as_str(), application.uid)),
            )
            .unwrap();
        assert_eq!(seeded, carried);
        for application in SHIPPED_APPLICATIONS {
            assert!(
                carried
                    .uid_of(Kind::Application, application.name)
                    .is_some(),
                "{}",
                application.name
            );
        }
        assert_eq!(
            carried.uid_of(Kind::Application, TD_WEB_NAME),
            Some(WEB_UID)
        );
    }

    /// Every application account a unit or oracle spells out by uid
    /// (`exec-service-as tda65536`, Firefox's autotest and input probes) is
    /// the carried ledger row of the application it drives: td-login
    /// resolves the name from the ledger alone.
    #[test]
    fn every_spelled_application_account_is_a_carried_ledger_row() {
        use td_engine::workload_accounts::{Kind, Ledger};
        let carried = Ledger::default().seed([]).unwrap();
        const SPELLING: &str = concat!("exec-service-as ", "tda");
        let spelled = |text: &str| -> Vec<u32> {
            text.split(SPELLING)
                .skip(1)
                .filter_map(|after| {
                    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                    digits.parse().ok()
                })
                .collect()
        };
        let source = include_str!("system-x86-64.rs");
        let in_source = spelled(source);
        assert!(in_source.len() >= 10, "{in_source:?}");
        for uid in in_source {
            assert_eq!(carried.name(Kind::Application, uid), Some(FIREFOX_NAME));
        }
        let rendered = spelled(&build_td_svc_conf(&SYSTEM));
        assert!(rendered.contains(&65536) && rendered.contains(&WEB_UID));
        for uid in rendered {
            assert!(carried.name(Kind::Application, uid).is_some(), "{uid}");
        }
    }

    /// The image build checks a desktop's declarations against the carried
    /// rows and requires a server to declare nothing.
    #[test]
    fn the_image_check_names_whether_the_deployment_declares_applications() {
        let argv = |sys: &SystemDef| -> Vec<String> {
            system_recipe(&TEST_ALLOC, sys)
                .steps
                .unwrap_or_default()
                .into_iter()
                .find_map(|step| match step {
                    Step::Run { argv, .. } if argv.iter().any(|a| a == "check-principals") => {
                        Some(argv)
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(argv(&SYSTEM).last().unwrap(), "--applications");
        assert_eq!(argv(&SERVER).last().unwrap(), "{root}/real-root");
    }

    /// The declarations are sorted by name, whatever the deployment's
    /// order: an application's uid follows its name in the ledger.
    #[test]
    fn declarations_do_not_depend_on_the_application_order() {
        const REVERSED: &[ShippedApplication] = &[
            ShippedApplication {
                name: "news",
                package: "news",
                package_recipe: super::super::news::recipe,
                class: Class::Service,
                runtime: "empty-runtime",
                runtime_recipe: Some(super::super::empty_runtime::recipe),
            },
            ShippedApplication {
                name: "mail",
                package: "mail",
                package_recipe: super::super::mail::recipe,
                class: Class::Service,
                runtime: "empty-runtime",
                runtime_recipe: Some(super::super::empty_runtime::recipe),
            },
        ];
        let sys = SystemDef {
            applications: REVERSED,
            ..SYSTEM
        };
        assert_eq!(
            build_bus_application_policy(&sys).unwrap(),
            "td-bus-applications-v2\t1000\nmail\tservice\t\nnews\tservice\t\n"
        );
        assert!(!build_principals(&sys).contains("application\t"));
    }
    #[test]
    fn boot_menu_is_packed_only_in_the_selector() {
        let selector = build_initramfs_spec("", Phase::Selector);
        let deployment = build_initramfs_spec("", Phase::Deployment);
        let link = format!(
            "slink /bin/{} {{in:td-init}}/bin/td-init 0777 0 0",
            td_boot_protocol::BOOT_MENU_APPLET
        );
        assert!(selector.contains(&link));
        assert!(!deployment.contains(&link));
        assert!(!td_init_applets().contains(&td_boot_protocol::BOOT_MENU_APPLET));
    }
}

#[cfg(test)]
mod server_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn value<'a>(keys: &'a [(String, String)], key: &str) -> Option<&'a str> {
        keys.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn except(keys: &[(String, String)], changed: &[&str]) -> Vec<(String, String)> {
        keys.iter()
            .filter(|(key, _)| !changed.contains(&key.as_str()))
            .cloned()
            .collect()
    }

    /// Every server unit is the desktop's stanza key for key, but the two a
    /// server changes on purpose, so a fix to a shared unit reaches both
    /// profiles or neither.
    #[test]
    fn server_units_are_the_desktops_stanzas() {
        let desktop = tests::parse_table(&build_td_svc_conf(&SYSTEM));
        let server = tests::parse_table(&build_td_svc_conf(&SERVER));
        let names: Vec<&str> = server.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, SERVER_TD_SVC_UNITS);
        for (name, keys) in &server {
            // The server's own units: instance metadata, which the saved
            // hostname waits for, and the reboot a greeter's park would own.
            if name == "server-setup" {
                assert_eq!(value(keys, "exec"), Some("/bin/td-authd server-setup"));
                assert_eq!(value(keys, "restart"), Some("never"));
                assert_eq!(value(keys, "requires"), Some("rootcheck"));
                assert!(!desktop.iter().any(|(unit, _)| unit == name));
                continue;
            }
            if name == "metadata" {
                assert_eq!(value(keys, "type"), Some("oneshot"));
                assert_eq!(value(keys, "exec"), Some("/bin/td-firstboot metadata"));
                assert_eq!(value(keys, "after"), None);
                assert_eq!(value(keys, "requires"), None);
                assert!(!desktop.iter().any(|(unit, _)| unit == name));
                continue;
            }
            if name == "cloud-metadata" {
                assert_eq!(value(keys, "type"), Some("oneshot"));
                assert_eq!(
                    value(keys, "exec"),
                    Some("/bin/td-firstboot cloud-metadata")
                );
                assert_eq!(value(keys, "after"), Some("netup"));
                assert_eq!(value(keys, "requires"), None);
                assert!(!desktop.iter().any(|(unit, _)| unit == name));
                continue;
            }
            if name == "healthwatch" {
                assert_eq!(value(keys, "type"), Some("oneshot"));
                assert_eq!(value(keys, "exec"), Some("/etc/healthwatch"));
                assert_eq!(value(keys, "after"), Some("bootsuccess"));
                assert_eq!(value(keys, "requires"), None);
                assert!(!desktop.iter().any(|(unit, _)| unit == name));
                continue;
            }
            let stock = desktop
                .iter()
                .find(|(unit, _)| unit == name)
                .map(|(_, keys)| keys)
                .unwrap_or_else(|| panic!("{name} is not a desktop unit"));
            match name.as_str() {
                "hostname" => {
                    assert_eq!(value(keys, "after"), Some("metadata"));
                    assert_eq!(except(keys, &["after"]), except(stock, &["after"]));
                }
                "td-firstboot" => {
                    assert_eq!(value(keys, "exec"), Some("/bin/td-firstboot provision"));
                    assert_eq!(except(keys, &["exec"]), except(stock, &["exec"]));
                }
                "bootsuccess" => {
                    assert_eq!(value(keys, "requires"), Some("sshd,hostname"));
                    assert_eq!(
                        value(keys, "after"),
                        Some(
                            "hostname,td-firstboot,rootcheck,netup,profiler-evidence,sshd,\
                             cloud-metadata"
                        )
                    );
                    assert_eq!(
                        except(keys, &["after", "requires"]),
                        except(stock, &["after", "requires"])
                    );
                }
                _ => assert_eq!(keys, stock, "{name}"),
            }
        }
    }

    #[test]
    fn only_a_deployment_carries_microcode_at_the_early_loaders_names() {
        for sys in [&SYSTEM, &SERVER] {
            let deployment = deployment_spec(sys);
            for file in ["GenuineIntel.bin", "AuthenticAMD.bin"] {
                assert_eq!(
                    deployment
                        .matches(&format!(
                            "file /kernel/x86/microcode/{file} \
                             {{in:cpu-microcode}}/kernel/x86/microcode/{file} 0444 0 0\n"
                        ))
                        .count(),
                    1,
                    "{file}"
                );
            }
        }
        assert!(!build_initramfs_spec("init", Phase::Selector).contains("microcode"));
    }

    /// newc: a 110-byte header and the NUL-terminated name, padded to 4, then the
    /// data. td-util's gen_init_cpio drops a name's leading slash.
    #[test]
    fn intels_microcode_is_sixteen_byte_aligned_in_the_archive() {
        let mut offset = 0usize;
        let mut data = None;
        for line in deployment_spec(&SYSTEM).lines() {
            let mut fields = line.split(' ');
            let kind = fields.next().unwrap();
            let name = fields.next().unwrap().trim_start_matches('/');
            offset = (offset + 110 + name.len() + 1 + 3) & !3;
            if name == "kernel/x86/microcode/GenuineIntel.bin" {
                data = Some(offset);
                break;
            }
            assert_eq!(kind, "dir", "only directories may come first: {line}");
        }
        assert_eq!(data, Some(640));
        assert_eq!(data.unwrap() % 16, 0);
    }

    #[test]
    fn only_a_desktop_deployment_carries_device_firmware() {
        let spec = |sys: &SystemDef| -> String {
            system_recipe(&TEST_ALLOC, sys)
                .steps
                .unwrap_or_default()
                .into_iter()
                .find_map(|step| match step {
                    Step::WriteFile { path, content, .. } if path == "{root}/deployment.spec" => {
                        Some(content)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| unreachable!("no deployment spec"))
        };
        let desktop = spec(&SYSTEM);
        for (_, name) in super::super::device_firmware::FIRMWARE {
            assert_eq!(
                desktop
                    .matches(&format!(
                        "file /lib/firmware/{name} {{in:device-firmware}}/lib/firmware/{name} 0444 0 0\n"
                    ))
                    .count(),
                1,
                "{name}"
            );
        }
        assert!(desktop.contains("dir /lib/firmware/ath11k/WCN6855/hw2.0 0755 0 0\n"));
        assert!(!spec(&SERVER).contains("device-firmware"));
        for phase in [Phase::Selector, Phase::Deployment] {
            assert!(!build_initramfs_spec("init", phase).contains("firmware"));
        }
    }

    /// The server declares and stages none of the desktop's packages, and
    /// `DESKTOP_INPUTS` names only packages the desktop really declares.
    #[test]
    fn the_server_packs_nothing_graphical() {
        let server = server_recipe();
        let desktop = recipe();
        let server_inputs = server.native_inputs.clone().unwrap_or_default();
        let desktop_inputs = desktop.native_inputs.clone().unwrap_or_default();
        let canonical = server.to_json().to_canonical();
        for input in DESKTOP_INPUTS {
            assert!(desktop_inputs.iter().any(|name| name == input), "{input}");
            assert!(!server_inputs.iter().any(|name| name == input), "{input}");
            assert!(!canonical.contains(&format!("{{in:{input}}}")), "{input}");
        }
        assert_eq!(server.name, "server-x86-64");
        assert!(server.payload_inputs.is_none());
        assert!(!canonical.contains("{payload:"));
        for kept in ["td-ssh", "td-svc", "td-netd", "td-jail", "td-term-terminfo"] {
            assert!(server_inputs.iter().any(|name| name == kept), "{kept}");
        }
        assert_eq!(
            desktop_inputs.len() - DESKTOP_INPUTS.len(),
            server_inputs.len()
        );
        // An allowlist over the denylist above: a package newly added to
        // the shared inputs reaches the server only by being named here.
        let mut sorted = server_inputs.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            [
                "ca-certificates",
                "cpu-microcode",
                "fd",
                "gcc-runtime",
                "git-x86-64",
                "glibc-x86-64",
                "linux-x86-64",
                "ripgrep",
                "td-authd",
                "td-awk",
                "td-boot",
                "td-btrfs",
                "td-firstboot",
                "td-init",
                "td-install",
                "td-jail",
                "td-kexec",
                "td-link-runtime",
                "td-login",
                "td-luks",
                "td-net",
                "td-netd",
                "td-profiler",
                "td-secret",
                "td-setup",
                "td-sh",
                "td-ssh",
                "td-svc",
                "td-term-terminfo",
                "td-txt",
                "td-update",
                "td-util",
                "tzdata",
                "uutils",
                "zlib-x86-64",
            ]
        );
    }

    /// The shape check's absent sweep is the desktop's `/bin` roster minus
    /// the server's, so every desktop program is covered by construction.
    #[test]
    fn the_server_sweeps_every_desktop_only_bin_name() {
        let names = desktop_only_bin(&TEST_ALLOC).unwrap();
        for name in [
            "td-seatd",
            "td-compositor",
            "td-ctl",
            "td-busd",
            "td-portal",
            "td-vm-guest",
            "td-term",
            "td-taskmgr",
            "td-time",
            "td-disks",
            "td-review",
            "td-agent",
            "td-sandbox",
            "td-photo",
            "td-pass",
            "td-desktop",
            "td-dua",
            "td-software",
            "td-mixer",
            "td-editor",
            "td-fetchd",
            "td-app",
            "td-test-https",
        ] {
            assert!(names.iter().any(|packed| packed == name), "{name}");
        }
        let server = real_root_steps(&TEST_ALLOC, &SERVER).unwrap();
        for step in &server {
            if let Step::Symlink { link, .. } = step {
                assert!(
                    !names
                        .iter()
                        .any(|name| *link == format!("{{root}}/real-root/bin/{name}")),
                    "{link}"
                );
            }
        }
        assert!(shape_check(&TEST_ALLOC, &SERVER).contains("td-taskmgr"));
    }

    #[test]
    fn profile_sections_keep_one_profile_and_strip_every_marker() {
        let text = "a; @DESKTOP{@d; @}DESKTOP@b; @SERVER{@s; @}SERVER@c";
        assert_eq!(profile_sections(Profile::Desktop, text), "a; d; b; c");
        assert_eq!(profile_sections(Profile::Server, text), "a; b; s; c");
        // An unmatched marker stays where the shell will refuse to run it.
        assert_eq!(
            profile_sections(Profile::Server, "a; @DESKTOP{@b"),
            "a; @DESKTOP{@b"
        );
        for sys in [&SYSTEM, &SERVER] {
            let check = shape_check(&TEST_ALLOC, sys);
            for marker in [DESKTOP_OPEN, DESKTOP_CLOSE, SERVER_OPEN, SERVER_CLOSE] {
                assert!(!check.contains(marker), "{:?}: {marker}", sys.profile);
            }
            let placeholder = check.split('@').skip(1).step_by(2).find(|word| {
                !word.is_empty()
                    && word
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
            });
            assert_eq!(placeholder, None, "{:?}", sys.profile);
        }
        let server = shape_check(&TEST_ALLOC, &SERVER);
        assert!(server.contains("a server packs no graphical"));
        assert!(!server.contains("{in:td-seatd}"));
        assert!(!shape_check(&TEST_ALLOC, &SYSTEM).contains("a server packs no graphical"));
    }

    #[test]
    fn no_console_logs_anyone_into_a_server() {
        let files = etc_files(&SERVER).unwrap();
        let names: Vec<&str> = files.iter().map(|(name, _, _)| *name).collect();
        for absent in [
            "autologin",
            "tty-session",
            "bootfail",
            "firefox-tls-setup",
            application_etc_name(ELEVATION_TABLE),
            application_etc_name(BUS_APPLICATION_POLICY),
            td_portal_settings_etc_name(),
        ] {
            assert!(!names.contains(&absent), "{absent}");
        }
        // td-jail ships, so its product configuration does too.
        assert!(names.contains(&application_etc_name(APPLICATION_CONFIG)));
        let healthwatch = build_healthwatch();
        assert!(healthwatch.contains("exec /bin/td-svc reboot"));
        assert!(healthwatch.contains(SERVER_HEALTH_REBOOT_MARKER));
        assert!(healthwatch.contains(&format!(
            "= {HEALTH_RECORD_SUCCESS} ]; then echo {SERVER_HEALTH_STEADY_MARKER}; exit 0; fi"
        )));
        assert!(
            build_bootsuccess(&SERVER).contains(&format!("finish {HEALTH_RECORD_SUCCESS}; exit 0"))
        );
        assert!(healthwatch.contains(HEALTH_RECORD));
        // A failure reboots a server, so its token-free health retries for
        // the whole ceiling; the desktop keeps its shorter default.
        for (sys, retry) in [
            (&SERVER, BOOT_SUCCESS_RETRY_MAX_SECS),
            (&SYSTEM, BOOT_SUCCESS_RETRY_SECS),
        ] {
            let script = build_bootsuccess(sys);
            assert!(script.contains(&format!("wait={retry}; refusal_fixture=0")));
            assert!(script.contains(&format!("0) wait={retry};; esac")));
        }
        for required in shape_etc_files(&SERVER) {
            assert!(names.contains(&required), "{required}");
        }
        // The account preflight needs the primary session's reservations;
        // a server reserves no application.
        let principals = files
            .iter()
            .find(|(name, _, _)| *name == application_etc_name(PRINCIPALS_PATH))
            .map(|(_, contents, _)| contents.as_str());
        assert_eq!(principals, Some(build_principals(&SERVER).as_str()));
        assert!(!build_principals(&SERVER).contains("application\t"));
        let table = build_td_svc_conf(&SERVER);
        assert!(!table.contains("tty="));
        assert!(!table.contains("login-primary"));
        assert!(!table.contains("--enroll-principals"));
        let profile = build_profile(&SERVER);
        assert!(!profile.contains(GREETER_MARKER));
        assert!(!profile.contains("WAYLAND_DISPLAY"));
        assert!(profile.contains(SERVER.motd));
        assert!(!build_bootsuccess(&SERVER).contains("td-busd"));
        assert!(build_bootsuccess(&SYSTEM).contains("/bin/td-busd probe"));
        assert!(!build_shutdown(&SERVER).contains("td-authd"));
        assert!(!build_deployment_init(&SERVER).contains("Downloads"));
        assert!(build_deployment_init(&SYSTEM).contains("Downloads"));
    }

    #[test]
    fn a_server_has_no_desktop_service_account() {
        let passwd = build_passwd(&SERVER);
        for user in [
            COMPOSITOR_USER,
            BROKER_USER,
            PORTAL_USER,
            AUDIO_USER,
            NOTEBOOK_USER,
        ] {
            assert!(!passwd.contains(&format!("{user}:")), "{user}");
        }
        // The image build's `td-firstboot check-principals`: the table must
        // verify against the server's own accounts, so it carries no
        // notebook row for an account the server does not ship.
        let registry = principal_schema::Registry::parse(&build_principals(&SERVER)).unwrap();
        registry
            .verify_accounts(&build_passwd(&SERVER), &build_group(&SERVER))
            .unwrap();
        assert_eq!(registry.notebooks().count(), 0);
        let desktop = principal_schema::Registry::parse(&build_principals(&SYSTEM)).unwrap();
        assert_eq!(
            desktop.notebooks().collect::<Vec<_>>(),
            [(UI_UID, NOTEBOOK_RESERVED_UID)]
        );
        let primary = SERVER
            .users
            .iter()
            .find(|user| user.name == SERVER.autologin)
            .unwrap();
        assert_eq!(primary.uid, UI_UID);
        assert!(passwd.contains(&format!("{SSHD_PRIVSEP_USER}:")));
        assert!(build_passwd(&SERVER).contains(ROOT_PASSWD_LINE));
    }

    /// A server's one SSH policy render also admits the provisioned keys;
    /// the desktop's is unchanged.
    #[test]
    fn only_the_servers_render_admits_provisioned_keys() {
        for (sys, step) in [
            (
                &SYSTEM,
                "/bin/td-firstboot render-primary-sshd /sysroot || exit 1",
            ),
            (
                &SERVER,
                "/bin/td-firstboot render-primary-sshd --provisioned-keys /sysroot || exit 1",
            ),
        ] {
            let init = build_deployment_init(sys);
            assert_eq!(init.matches("render-primary-sshd").count(), 1);
            assert_eq!(init.lines().filter(|line| line.trim() == step).count(), 1);
        }
        let policy = ssh_policy::config(
            "alice",
            ssh_policy::Form::Ordinary,
            ssh_policy::Provisioned::Server,
        );
        assert!(policy.contains(&format!(
            "{SSHD_SELFTEST_AUTHORIZED_KEYS} {} {}",
            ssh_policy::SSHD_PROVISIONED_AUTHORIZED_KEYS,
            ssh_policy::SSHD_METADATA_AUTHORIZED_KEYS
        )));
        // The flag td-firstboot parses is the one the init passes.
        assert!(include_str!("../../../td-firstboot/src/main.rs")
            .contains("const PROVISIONED_KEYS_FLAG: &str = \"--provisioned-keys\";"));
    }

    /// The account invariants `system_def_is_self_consistent` holds for the
    /// desktop that do not depend on a seat or a console login.
    #[test]
    fn the_servers_accounts_are_self_consistent() {
        let users = SERVER.users;
        for user in users {
            for (what, same) in [
                ("name", users.iter().filter(|u| u.name == user.name).count()),
                ("uid", users.iter().filter(|u| u.uid == user.uid).count()),
                ("gid", users.iter().filter(|u| u.gid == user.gid).count()),
            ] {
                assert_eq!(same, 1, "{} has a shared {what}", user.name);
            }
            assert!(!(user.passwordless && user.service_only), "{}", user.name);
            assert!(
                !(user.uid == 0 && (user.passwordless || user.service_only)),
                "root must stay locked"
            );
            if user.service_only {
                assert_eq!(user.shell, "/bin/false", "{}", user.name);
            }
            assert_ne!(user.uid, SSHD_PRIVSEP_UID, "{}", user.name);
            assert_ne!(user.gid, SSHD_PRIVSEP_GID, "{}", user.name);
            assert!(valid_account_name(user.name), "{}", user.name);
            assert!(valid_home(user.uid, user.home), "{}", user.name);
            assert!(
                (user.uid == ADMIN_ACCOUNT.uid && user.shell == "/bin/td-admin")
                    || user
                        .shell
                        .strip_prefix("/bin/")
                        .is_some_and(|a| TD_SH_APPLETS.contains(&a) || UUTILS_APPLETS.contains(&a)),
                "{}",
                user.name
            );
        }
        // `exec-primary`, which every health probe runs through, resolves
        // the primary from passwd and refuses a locked account.
        let primary = crate::primary_account::parse(&build_passwd(&SERVER)).unwrap();
        assert_eq!(primary.name(), SERVER.autologin);
        assert!(users
            .iter()
            .any(|user| user.name == SERVER.autologin && user.passwordless && user.uid != 0));
        let groups = build_group(&SERVER);
        let gids: Vec<&str> = groups
            .lines()
            .filter_map(|line| line.split(':').nth(2))
            .collect();
        for gid in &gids {
            assert_eq!(
                gids.iter().filter(|other| other == &gid).count(),
                1,
                "{gid}"
            );
        }
    }
}
