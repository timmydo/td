//! Boot tests for td-built kernels, filesystems and system images.
//! Native probes run the selected artifacts on td-vmm with KVM. The
//! remaining QEMU tests use a host executable outside the recipe sandbox.
pub(crate) mod build_iso;
pub(crate) mod efi;
pub(crate) mod encrypted;
pub(crate) mod encrypted_boot;
mod feed;
pub(crate) mod guest_screens;
pub(crate) mod install;
pub(crate) mod live;
pub(crate) mod media;
mod native_console;
mod native_input;
mod native_live;
pub(crate) mod native_server;
mod nocloud;
pub(crate) mod recovery_screen;
mod release_delivery;
pub(crate) mod secret;
pub(crate) mod serial_shell;
pub(crate) mod server;
pub(crate) mod server_image;
pub(crate) mod setup_input;
pub(crate) mod test_iso;
pub(crate) mod update;

use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use td_engine::allocation::Alloc;

use crate::check_runner::{is_executable, RecipeCheckRunner};

use td_recipe::td_boot_protocol;

/// The initramfs /init prints this exact line on ttyS0 once the kernel has reached
/// userspace and executed its static td-sh. Sourced from the SHARED
/// `shared::USERLAND_MARKER` const so the /init script (linux-x86-64.rs), the cpio
/// shape check (shared.rs), and this boot oracle can never disagree on the string.
const MARKER: &str = td_recipe::shared::USERLAND_MARKER;

/// The line the guest `/init` prints once it has mounted the attached virtio-blk
/// disk as READ-ONLY erofs and read the sentinel back (re #549). The sole success
/// criterion of the `native-boot-erofs` mode — seeing it proves the source-built
/// kernel's EROFS_FS + VIRTIO_BLK config can mount a td-written erofs image
/// read-only. Shared with the /init script and the shape check via `td_recipe::shared`.
const EROFS_MARKER: &str = td_recipe::shared::EROFS_MARKER;

/// The sentinel file the probe erofs image carries and the guest `/init` reads back;
/// shared so the image the oracle builds and the path the /init reads never desync.
const EROFS_PROBE_SENTINEL: &str = td_recipe::shared::EROFS_PROBE_SENTINEL;

/// The exact token the probe sentinel holds. The guest `/init` reads the file back
/// with `cat` and string-COMPARES it (not merely `test -f`), so a green result
/// proves the erofs DATA block is readable, not just that the inode exists. Shared so
/// the bytes the oracle writes and the token the /init expects can never desync.
const EROFS_PROBE_CONTENT: &str = td_recipe::shared::EROFS_PROBE_CONTENT;

/// The greeter line the real-root login shell prints via `/etc/profile` once the
/// two-stage boot (#550) has switch_root'ed into the erofs root and reached an
/// interactive auto-login shell — the primary success criterion of `qemu-boot-system`.
/// Shared with the recipe (system-x86-64.rs) via `td_recipe::shared` so the printed
/// line and the oracle key can never desync.
const GREETER_MARKER: &str = td_recipe::shared::GREETER_MARKER;

/// Printed after unprivileged uutils behavior probes pass; shape checks cover only static closure.
const UUTILS_RUNTIME_MARKER: &str = td_recipe::shared::UUTILS_RUNTIME_MARKER;

/// Printed after unprivileged ripgrep and fd searches return exact expected results.
const RIPGREP_FD_RUNTIME_MARKER: &str = td_recipe::shared::RIPGREP_FD_RUNTIME_MARKER;

/// Printed after the installed Git client completes an unprivileged local
/// clone/commit/push/reclone workflow and reads its pinned CA bundle.
const GIT_RUNTIME_MARKER: &str = td_recipe::shared::GIT_RUNTIME_MARKER;

/// Printed by the root-owned health target after an unprivileged SSH loopback self-test.
const SSHD_MARKER: &str = td_recipe::shared::SSHD_MARKER;

/// Printed under the autotest token once root's field reads `!` and the seeded root
/// key's SSH login is refused
/// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch).
const ROOT_SSH_REFUSED_MARKER: &str = td_recipe::shared::ROOT_SSH_REFUSED_MARKER;

/// Printed under the autotest token from the running daemon's `/proc`: a live pre-auth
/// worker holds the `sshd` uid, `Seccomp: 2` and `NoNewPrivs: 1`.
const SSHD_JAIL_MARKER: &str = td_recipe::shared::SSHD_JAIL_MARKER;

/// Printed beside it once a listing of `/bin` holds `sh` and no `su`.
const SU_ABSENT_MARKER: &str = td_recipe::shared::SU_ABSENT_MARKER;

/// Printed by the root-owned health target after every td-util farm name runs unprivileged.
const TD_UTIL_RUNTIME_MARKER: &str = td_recipe::shared::TD_UTIL_RUNTIME_MARKER;
/// Printed by the root-owned health target once `/bin/grep` and `/bin/sed` — td-txt — gave
/// the RIGHT answers over the live `/proc` and `/etc`, not merely exited 0.
const TD_TXT_RUNTIME_MARKER: &str = td_recipe::shared::TD_TXT_RUNTIME_MARKER;
/// Printed by the greeter once every `/bin` name the static td-init boot-glue multicall
/// serves has been exercised — the reversible ones by running, the irreversible ones
/// (`reboot`/`poweroff`/`halt`/`switch_root`) by refusing a bad argument with a diagnostic.
const TD_INIT_RUNTIME_MARKER: &str = td_recipe::shared::TD_INIT_RUNTIME_MARKER;
/// Printed by the root-owned health target after `td-login exec-primary` switched to the
/// unprivileged login user AND the switched process read its own credentials back out of
/// `/proc/self/status` and they matched exactly. This is the only marker that asserts the
/// RESULT of a credential change rather than that something ran.
const TD_LOGIN_RUNTIME_MARKER: &str = td_recipe::shared::TD_LOGIN_RUNTIME_MARKER;
/// Printed by the root-owned health target once a real client, as the unprivileged
/// login user, completed the `EXTERNAL` handshake against the session bus td-svc
/// started and read back a well-formed `OK <guid>`. The broker's own tests bind a
/// socket inside one process; this is the only place the UNIT, the uid it runs as
/// and the broker-owned runtime firstboot published are exercised at once.
const TD_BUSD_RUNTIME_MARKER: &str = td_recipe::shared::TD_BUSD_RUNTIME_MARKER;
/// Printed by the unprivileged live portal probe after a routed Properties.Get
/// and Settings.ReadAll return the exact immutable session policy.
const TD_PORTAL_RUNTIME_MARKER: &str = td_recipe::shared::TD_PORTAL_RUNTIME_MARKER;
const TD_SECRET_CONSOLE_MARKER: &str = "portal: TD-NOTEBOOK-WITHHELD app=mail name=main";
const TD_PORTAL_CONSOLE_MARKER: &str =
    "portal-evidence: TD-PORTAL-READY namespaces=2 settings=11 version=1";
const TD_PORTAL_REQUEST_RUNTIME_MARKER: &str = td_recipe::shared::TD_PORTAL_REQUEST_RUNTIME_MARKER;
const TD_PORTAL_REQUEST_CONSOLE_MARKER: &str =
    "portal-evidence: TD-PORTAL-REQUEST-READY response=2";
const TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER: &str =
    td_recipe::shared::TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER;
const TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER: &str =
    "portal-evidence: TD-PORTAL-UNAVAILABLE-READY interfaces=5 error=UnknownInterface";
/// Printed by the greeter's kernel-capability farm, as the unprivileged login user,
/// once the RUNNING kernel has been observed to carry the sandbox features
/// applications/kernel-prerequisite.md pins that can be witnessed from `/proc` — every one but
/// `CONFIG_MEMCG`, which needs a mounted cgroup2 and so waits for td-svc's delegation. The producer
/// already greps the resolved `.config`; this is what makes a kernel regression red the IMAGE
/// rather than the first application to be jailed.
const TD_SANDBOX_KERNEL_MARKER: &str = td_recipe::shared::TD_SANDBOX_KERNEL_MARKER;
const TD_COMPOSITOR_KMS_MARKER: &str = td_recipe::shared::TD_COMPOSITOR_KMS_MARKER;
const TD_COMPOSITOR_FLIP_MARKER: &str = td_recipe::shared::TD_COMPOSITOR_FLIP_MARKER;

/// The longest DRM report this will read back, past which the line is not one
/// this check understands.
///
/// It exists to bound the rescan overlap: `drain_console` re-presents the tail
/// of the previous read so a marker split across two reads is still seen, and
/// an unbounded line would make that overlap unbounded too.
///
/// The headroom is real but not generous, and an earlier comment here claimed
/// it was. Past the bound a line is SKIPPED, and the boot then fails with "the
/// marker was absent", which reads as a broken card rather than as a report
/// nobody would print — the known unhelpful failure of this bound rather than a
/// residual risk.
///
/// A virtio-gpu KMS line is about 200 bytes, and a driver with a long name
/// carrying a mode whose name fills `DRM_DISPLAY_MODE_LEN` can spend more. The
/// number is chosen against the report's own worst case rather than against
/// today's measurement: 640 leaves room for a full 32-byte mode name, a
/// driver name at the same scale, and a `planes=` list of six amdgpu planes
/// (a primary, up to three overlays, a cursor). It costs a longer rescan
/// overlap and nothing else, and that overlap is bytes retained between two
/// reads of a console log.
const DRM_REPORT_MAX: usize = 640;
const TD_JAIL_TRANSITION_MARKER: &str = td_recipe::shared::TD_JAIL_TRANSITION_MARKER;
const TD_JAIL_SECCOMP_PROBE_MARKER: &str = td_recipe::shared::TD_JAIL_SECCOMP_PROBE_MARKER;
/// applications/testing.md stage-1 teardown check. What it attests is stated once, on
/// `td_recipe::shared::TD_JAIL_KILL_REAPS_MARKER`; read it there.
const TD_JAIL_KILL_REAPS_MARKER: &str = td_recipe::shared::TD_JAIL_KILL_REAPS_MARKER;
const TD_FIREFOX_BOOT_MARKER: &str = td_recipe::shared::TD_FIREFOX_BOOT_MARKER;
const TD_FIREFOX_CONTENT_MARKER: &str = td_recipe::shared::TD_FIREFOX_CONTENT_MARKER;
const TD_FIREFOX_SUPPORT_MARKER: &str = td_recipe::shared::TD_FIREFOX_SUPPORT_MARKER;
const TD_TERMINAL_AUTHORITY_ARMED_MARKER: &str =
    td_recipe::shared::TD_TERMINAL_AUTHORITY_ARMED_MARKER;
const TD_TERMINAL_AUTHORITY_READY_MARKER: &str =
    td_recipe::shared::TD_TERMINAL_AUTHORITY_READY_MARKER;
const TD_TERMINAL_AUTHORITY_MARKER: &str = td_recipe::shared::TD_TERMINAL_AUTHORITY_MARKER;
const TD_FIREFOX_INPUT_ARMED_MARKER: &str = td_recipe::shared::TD_FIREFOX_INPUT_ARMED_MARKER;
const TD_FIREFOX_INPUT_FOCUSED_MARKER: &str = td_recipe::shared::TD_FIREFOX_INPUT_FOCUSED_MARKER;
const TD_FIREFOX_INPUT_MENU_MARKER: &str = td_recipe::shared::TD_FIREFOX_INPUT_MENU_MARKER;
const TD_FIREFOX_INPUT_MARKER: &str = td_recipe::shared::TD_FIREFOX_INPUT_MARKER;
const TD_FIREFOX_SOAK_MARKER: &str = td_recipe::shared::TD_FIREFOX_SOAK_MARKER;
const TD_FIREFOX_SECCOMP_AUDIT_MARKER: &str = td_recipe::shared::TD_FIREFOX_SECCOMP_AUDIT_MARKER;
const TD_TERM_CLIPBOARD_FOCUS_PREFIX: &str = td_recipe::shared::TD_TERM_CLIPBOARD_FOCUS_PREFIX;
const SETUP_INPUT_CMDLINE_TOKEN: &str = td_recipe::shared::SETUP_INPUT_CMDLINE_TOKEN;
const TD_SETUP_SHOWN_PREFIX: &str = td_recipe::shared::TD_SETUP_SHOWN_PREFIX;
/// More page states than any wizard script waits through.
const MAX_SETUP_SHOWN: usize = 512;
const TD_TERM_CLIPBOARD_TARGET_PREFIX: &str = td_recipe::shared::TD_TERM_CLIPBOARD_TARGET_PREFIX;
const TD_TERM_CLIPBOARD_SELECTION_MARKER: &str =
    td_recipe::shared::TD_TERM_CLIPBOARD_SELECTION_MARKER;
const TD_TERM_CLIPBOARD_MARKER: &str = td_recipe::shared::TD_TERM_CLIPBOARD_MARKER;
const TD_TERM_CLIPBOARD_SENT_MARKER: &str = td_recipe::shared::TD_TERM_CLIPBOARD_SENT_MARKER;
const TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER;
const TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER;
const TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER;
const TD_FIREFOX_INPUT_FAILED_MARKER: &str = td_recipe::shared::TD_FIREFOX_INPUT_FAILED_MARKER;
const TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER;
const TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER;
const TD_FIREFOX_CLIPBOARD_ARMED_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_ARMED_MARKER;
const TD_FIREFOX_CLIPBOARD_RETRY_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_CLIPBOARD_RETRY_MARKER;
const TD_FIREFOX_CLIPBOARD_MARKER: &str = td_recipe::shared::TD_FIREFOX_CLIPBOARD_MARKER;
const TD_FIREFOX_DOWNLOAD_ARMED_MARKER: &str = td_recipe::shared::TD_FIREFOX_DOWNLOAD_ARMED_MARKER;
const TD_FIREFOX_DOWNLOAD_MARKER: &str = td_recipe::shared::TD_FIREFOX_DOWNLOAD_MARKER;
const TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER;
const TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER;
const TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER: &str =
    td_recipe::shared::TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER;
const TD_FIREFOX_FILE_CHOOSER_MARKER: &str = td_recipe::shared::TD_FIREFOX_FILE_CHOOSER_MARKER;
const TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX: &str = "portal: TD-PORTAL-FILE-CHOOSER-PRESENTED ";
#[cfg(test)]
const TD_PORTAL_FILE_CHOOSER_COMPLETED_MARKER: &str = "TD-PORTAL-FILE-CHOOSER-COMPLETED";
const TD_APPLICATION_CURSOR_PREFIX: &str =
    "TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox ";
/// The compositor's console line for each volume-down step, from unity: the
/// controller presses the next only once the last was applied, because the
/// compositor's key queue drops what outruns its round trips.
const TD_VOLUME_STEPS_FROM_UNITY: [&str; FIREFOX_AUDIO_VOLUME_STEPS] = [
    "TD-VOLUME level=95 muted=no",
    "TD-VOLUME level=90 muted=no",
    "TD-VOLUME level=85 muted=no",
    "TD-VOLUME level=80 muted=no",
];
/// The same presses from the level the unity steps leave, as td-audio keeps
/// it across a restart.
const TD_VOLUME_STEPS_FROM_KEPT: [&str; FIREFOX_AUDIO_VOLUME_STEPS] = [
    "TD-VOLUME level=75 muted=no",
    "TD-VOLUME level=70 muted=no",
    "TD-VOLUME level=65 muted=no",
    "TD-VOLUME level=60 muted=no",
];

/// What td-audio's output level is when a physical-input boot's first
/// volume key lands, which its steps count down from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VolumeFrom {
    /// A volume no level was kept on: the output starts at unity.
    #[default]
    Unity,
    /// The level an earlier physical-input boot's keys left on the same
    /// volume, which td-audio keeps in `/var/lib/td-audio/state` across the
    /// restart (applications/audio.md#reaching-the-hardware, "Kept across restarts").
    Kept,
}

impl VolumeFrom {
    /// What a wrong level from here may mean beyond the key itself.
    fn why(self) -> &'static str {
        match self {
            Self::Unity => "",
            Self::Kept => {
                " (this boot follows the install boot on the same volume: td-audio was to \
                 keep its 80% in /var/lib/td-audio/state)"
            }
        }
    }

    fn steps(self) -> &'static [&'static str; FIREFOX_AUDIO_VOLUME_STEPS] {
        match self {
            Self::Unity => &TD_VOLUME_STEPS_FROM_UNITY,
            Self::Kept => &TD_VOLUME_STEPS_FROM_KEPT,
        }
    }
}
/// A volume key that found no audio: the compositor was not admitted to
/// td-audio, or the daemon is gone. The tone would play at unity.
const TD_VOLUME_UNAVAILABLE_MARKER: &str = "TD-VOLUME unavailable";
/// What begins every one of the compositor's volume lines.
const TD_VOLUME_LEVEL_PREFIX: &str = "TD-VOLUME level=";
/// How long the four presses may take, from the first: well inside the
/// guest's 20 s for the tone and menu that follow, so a key that never
/// lands is named here rather than as Firefox's input giving up.
const TD_VOLUME_KEYS_TIMEOUT: Duration = Duration::from_secs(12);
/// td-svc's console copy of a line from the `[wayland]` unit, which logs
/// td-authd's and td-compositor's output to /var/log/svc/wayland.log and
/// copies each line here behind its name, as every `console=yes` unit's.
const WAYLAND_CONSOLE_PREFIX: &str = "wayland: ";
const FIREFOX_INPUT_CMDLINE_TOKEN: &str = td_recipe::shared::FIREFOX_INPUT_CMDLINE_TOKEN;
const FIREFOX_AUDIT_CMDLINE_TOKEN: &str = td_recipe::shared::FIREFOX_AUDIT_CMDLINE_TOKEN;
const KERNEL_AUDIT_CMDLINE_TOKEN: &str = td_recipe::shared::KERNEL_AUDIT_CMDLINE_TOKEN;
const KERNEL_AUDIT_OFF_CMDLINE_TOKEN: &str = td_recipe::shared::KERNEL_AUDIT_OFF_CMDLINE_TOKEN;
const FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN: &str =
    td_recipe::shared::FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN;
const FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN: &str =
    td_recipe::shared::FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN;
const TD_PROFILER_ATTRIBUTION_MARKER: &str = td_recipe::td_profiler_contract::ATTRIBUTION_MARKER;
const TD_PROFILER_EVIDENCE_CONSOLE_PREFIX: &str = "profiler-evidence: ";
const TD_JAIL_SECCOMP_PROBE_PATH: &str = "@var/lib/td-test/td-jail-seccomp-probe";
const ROOT_SSH_REFUSAL_PRIVATE_KEY_PATH: &str = "@var/lib/td-test/root-ssh-refusal-key";
const ROOT_SSH_REFUSAL_AUTHORIZED_KEYS_PATH: &str = "@var/lib/td/ssh/authorized_keys";
const ROOT_SSH_REFUSAL_PRIVATE_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACCtLl5XhYEe4+YSA83i38MHbvIrKkW1UZAo6nM8oUPqdwAAAJigHuSMoB7k\n\
jAAAAAtzc2gtZWQyNTUxOQAAACCtLl5XhYEe4+YSA83i38MHbvIrKkW1UZAo6nM8oUPqdw\n\
AAAEBHFZTEuNzFLCLFfjH5IEcRuyr4XsTVQVPTU0UJZ3n2aa0uXleFgR7j5hIDzeLfwwdu\n\
8isqRbVRkCjqczyhQ+p3AAAAFHRkLXFlbXUtcm9vdC1yZWZ1c2FsAQ==\n\
-----END OPENSSH PRIVATE KEY-----\n";
const ROOT_SSH_REFUSAL_AUTHORIZATION: &str = "restrict,from=\"127.0.0.1\" ssh-ed25519 \
AAAAC3NzaC1lZDI1NTE5AAAAIK0uXleFgR7j5hIDzeLfwwdu8isqRbVRkCjqczyhQ+p3 \
td-qemu-root-refusal\n";

/// Printed by switch_root once the old root has been emptied. Its failure costs
/// no boot, so nothing else notices: td-init's FREED.
const INITRAMFS_FREED_MARKER: &str = "switch_root: freed the initramfs";
/// Printed after the unprivileged software compositor paints and listens.
const TD_WAYLAND_RUNTIME_MARKER: &str = td_recipe::shared::TD_WAYLAND_RUNTIME_MARKER;

/// Printed by the compositor for a device that answered `EVIOCGABS` with a span
/// on both axes. Attached headless the tablet delivers no motion, so what this
/// proves is enumeration and the ANSWER — which is the half no unit test can
/// reach, the gate machine having no absolute device.
const TD_POINTER_ABSOLUTE_MARKER: &str = td_recipe::shared::TD_POINTER_ABSOLUTE_MARKER;
/// Printed by the FIRST client the machine now starts: the terminal, after a frame
/// at a compositor-chosen size and a PTY the kernel agrees is that grid.
const TD_TERM_RUNTIME_MARKER: &str = td_recipe::shared::TD_TERM_RUNTIME_MARKER;
// Printed by the `mail-evidence` and `news-evidence` units under the autotest
// token: td-jail found the client itself, by the program its entry runs as,
// still in its jail instance a few seconds after its td-term window reported
// ready, so the program started on the configuration td-firstboot provisioned
// and did not exit on it.
const TD_MAIL_BOOT_MARKER: &str = td_recipe::shared::TD_MAIL_BOOT_MARKER;
const TD_FETCH_BOOT_MARKER: &str = td_recipe::shared::TD_FETCH_BOOT_MARKER;
// td-software's request path: the control socket's install and status,
// through the compositor's private request and root's application-cache
// operation (td-software/DESIGN.md §6.4).
const TD_SOFTWARE_INSTALL_MARKER: &str = td_recipe::shared::TD_SOFTWARE_INSTALL_MARKER;
// The grant request path: the control socket's grant, Firefox's launch
// publishing it, and its revoke (td-authd/DESIGN.md, "Grant requests").
const TD_GRANT_REQUEST_MARKER: &str = td_recipe::shared::TD_GRANT_REQUEST_MARKER;
// A sandbox created, granted, run as its own account and deleted through
// root's workspace intake (td-authd/DESIGN.md, "Workspace launch intake").
const TD_AGENT_WORKSPACE_MARKER: &str = td_engine::workload_accounts::WORKSPACE_ORACLE_MARKER;
const TD_SANDBOX_ACCOUNT_MARKER: &str = td_recipe::shared::TD_SANDBOX_ACCOUNT_MARKER;
const TD_NEWS_BOOT_MARKER: &str = td_recipe::shared::TD_NEWS_BOOT_MARKER;
// Printed by the `web-evidence` unit as mail's and news's are, td-jail asked as
// td-web's own account, whose cgroup holds the jail.
const TD_WEB_BOOT_MARKER: &str = td_recipe::shared::TD_WEB_BOOT_MARKER;
// Printed by the `web-link-evidence` unit once the portal handed td-web a
// link the human's own process asked td-web for, and td-web showed it.
const TD_WEB_LINK_MARKER: &str = td_recipe::shared::TD_WEB_LINK_MARKER;
const TD_PDF_BOOT_MARKER: &str = td_recipe::shared::TD_PDF_BOOT_MARKER;
const TD_PDF_CARD_READY_MARKER: &str = td_recipe::shared::TD_PDF_CARD_READY_MARKER;
const TD_PDF_OPENED_MARKER: &str = td_recipe::shared::TD_PDF_OPENED_MARKER;
const PDF_OPEN_CMDLINE_TOKEN: &str = td_recipe::shared::PDF_OPEN_CMDLINE_TOKEN;
const TD_APPLICATIONS_PLACED_MARKER: &str = td_recipe::shared::TD_APPLICATIONS_PLACED_MARKER;

/// The line `/etc/rootcheck` prints once it has confirmed `/` is a READ-ONLY erofs
/// mount (re #550). `qemu-boot-system` asserts it to prove the switched-into root is
/// the immutable erofs image, not a writable copy.
const SYSTEM_ROOT_RO_MARKER: &str = td_recipe::shared::SYSTEM_ROOT_RO_MARKER;

/// Printed after root fails to create a probe below deployment-owned `/etc`.
const SYSTEM_ETC_RO_MARKER: &str = td_recipe::shared::SYSTEM_ETC_RO_MARKER;

/// Printed after `/var` is proven to be writable Btrfs, `/run` and `/tmp` are
/// writable tmpfs mounts, and the immutable `/home` and `/root` links resolve
/// into writable `/var` state.
const SYSTEM_STATE_WRITABLE_MARKER: &str = td_recipe::shared::SYSTEM_STATE_WRITABLE_MARKER;
const SYSTEM_STATE_OWNER_MARKER: &str = td_recipe::shared::SYSTEM_STATE_OWNER_MARKER;
const SYSTEM_ETC_MUTABLE_MARKER: &str = td_recipe::shared::SYSTEM_ETC_MUTABLE_MARKER;
const SYSTEM_LOGIN_DIRECTORY_MARKER: &str = td_recipe::shared::SYSTEM_LOGIN_DIRECTORY_MARKER;
const TD_FIRSTBOOT_NEW_MARKER: &str = td_recipe::shared::TD_FIRSTBOOT_NEW_MARKER;
const TD_FIRSTBOOT_STABLE_MARKER: &str = td_recipe::shared::TD_FIRSTBOOT_STABLE_MARKER;
const TD_COMPOSITOR_DEVICES_PRIVATE_MARKER: &str =
    td_recipe::shared::TD_COMPOSITOR_DEVICES_PRIVATE_MARKER;
const TD_PRINCIPALS_MARKER: &str = td_recipe::shared::TD_PRINCIPALS_MARKER;
const TD_FIRSTBOOT_HOST_KEY_PREFIX: &str = td_recipe::shared::TD_FIRSTBOOT_HOST_KEY_PREFIX;
const SYSTEM_PERSIST_WRITE_MARKER: &str = td_recipe::shared::SYSTEM_PERSIST_WRITE_MARKER;
const SYSTEM_PERSIST_READ_MARKER: &str = td_recipe::shared::SYSTEM_PERSIST_READ_MARKER;
const SYSTEM_BOOT_SUCCESS_MARKER: &str = td_recipe::shared::SYSTEM_BOOT_SUCCESS_MARKER;
const SYSTEM_DEPLOY_INSTALL_MARKER: &str = td_recipe::shared::SYSTEM_DEPLOY_INSTALL_MARKER;
const SYSTEM_DEPLOY_ROLLBACK_MARKER: &str = td_recipe::shared::SYSTEM_DEPLOY_ROLLBACK_MARKER;
const SYSTEM_SHUTDOWN_MARKER: &str = td_recipe::shared::SYSTEM_SHUTDOWN_MARKER;
const BOOKKEEPING_UNAVAILABLE_MARKER: &str = td_boot_protocol::BOOKKEEPING_UNAVAILABLE_MARKER;

/// The kernel-cmdline token `qemu-boot-system` appends so the greeter self-exits and
/// the VM powers off — a headless "exit powers off" proof with no terminal to type
/// into. Shared with the recipe's `/etc/profile` autotest gate via `td_recipe::shared`.
const AUTOTEST_CMDLINE_TOKEN: &str = td_recipe::shared::AUTOTEST_CMDLINE_TOKEN;
const PERSIST_WRITE_CMDLINE_TOKEN: &str = td_recipe::shared::PERSIST_WRITE_CMDLINE_TOKEN;
const PERSIST_READ_CMDLINE_TOKEN: &str = td_recipe::shared::PERSIST_READ_CMDLINE_TOKEN;
const DEPLOY_INSTALL_CMDLINE_TOKEN: &str = td_recipe::shared::DEPLOY_INSTALL_CMDLINE_TOKEN;
const BOOT_FAIL_TARGET_CMDLINE_TOKEN: &str = td_recipe::shared::BOOT_FAIL_TARGET_CMDLINE_TOKEN;

/// The networking markers trusted target units print under the nettest token: the
/// link came up + DHCP applied, td-netd resolved and reached the test host, Git read
/// an upstream HEAD over verified HTTPS, and Firefox loaded a public HTTPS document.
/// `qemu-boot-net` asserts all five. Shared with the recipe via `td_recipe::shared`.
const SYSTEM_NET_UP_MARKER: &str = td_recipe::shared::SYSTEM_NET_UP_MARKER;
const SYSTEM_NET_RESOLVE_MARKER: &str = td_recipe::shared::SYSTEM_NET_RESOLVE_MARKER;
const SYSTEM_NET_REACH_MARKER: &str = td_recipe::shared::SYSTEM_NET_REACH_MARKER;
const GIT_HTTPS_RUNTIME_MARKER: &str = td_recipe::shared::GIT_HTTPS_RUNTIME_MARKER;
const FIREFOX_NETWORK_RUNTIME_MARKER: &str = td_recipe::shared::FIREFOX_NETWORK_RUNTIME_MARKER;
const GIT_HTTPS_TEST_URL: &str = td_recipe::shared::GIT_HTTPS_TEST_URL;
const FIREFOX_NETWORK_TEST_URL: &str = td_recipe::shared::FIREFOX_NETWORK_TEST_URL;

/// The kernel-cmdline token `qemu-boot-net` appends so `/etc/netup` runs its
/// four-marker resolve+reach+Git HTTPS self-test and Firefox evidence adds the
/// fifth marker. Shared via `td_recipe::shared` with both recipe gates.
const NETTEST_CMDLINE_TOKEN: &str = td_recipe::shared::NETTEST_CMDLINE_TOKEN;

/// The OUTER /init prints this on ttyS0 before it execs td-kexec — stage-1 reached
/// userspace. `native-boot-kexec` asserts it as a diagnostic that the second boot came
/// from our helper. Shared with the kexec-spike-x86-64 recipe via `td_recipe::shared`.
const KEXEC_STAGE1_MARKER: &str = td_recipe::shared::KEXEC_STAGE1_MARKER;

/// The kexec'd INNER /init prints this on ttyS0 once the SECOND kernel reaches
/// userspace — the `native-boot-kexec` success criterion, unreachable without a working
/// kexec_file_load(2) + reboot(LINUX_REBOOT_CMD_KEXEC). Shared via `td_recipe::shared`.
const KEXEC_STAGE2_MARKER: &str = td_recipe::shared::KEXEC_STAGE2_MARKER;

/// Default wall-clock ceiling — declared in `ladder` rather than here so the guest
/// side can assert it outlasts the loop it is waiting for; see there.
const DEFAULT_BOOT_TIMEOUT_SECS: u64 = td_recipe::shared::DEFAULT_BOOT_TIMEOUT_SECS;
const GUEST_WAIT_MARGIN_SECS: u64 = td_recipe::shared::QEMU_GUEST_WAIT_MARGIN_SECS;
// The dynamic Firefox jail may use 1.75 GiB while the compositor, terminal and
// next kexec kernel remain live: its memory-max is the larger of that floor and
// 35% of the machine, and 35% of this guest is under the floor. Keep the guest
// above that enforced application ceiling rather than making host memory
// pressure look like a browser failure; its 1 GiB memory-high (the larger of
// that and a quarter of the guest) throttles it well before the narrower margin
// matters.
pub(crate) const SYSTEM_GUEST_MEMORY_MIB: &str = "2048";
pub(crate) const QEMU_USER_NETDEV: &str = "user,id=net0";
pub(crate) const QEMU_USER_NET_DEVICE: &str = "virtio-net-pci,netdev=net0";
const POLL: Duration = Duration::from_millis(200);
/// A power-cut boot's poll: the kill should land as close after its
/// marker as the host allows, since the guest keeps committing meanwhile.
/// Metadata-only td-luks commits can complete between 5 ms polls.
const CUT_POLL: Duration = Duration::from_micros(100);
const WATCH_POLL: Duration = Duration::from_millis(5);
/// One QMP exchange's bound, which only a hung QEMU should reach. QEMU
/// answers its monitor from the main loop that also scans the display out,
/// so on a loaded host a full-frame screendump, or an input event queued
/// behind one, can take several seconds.
const QMP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_QMP_LINE_BYTES: usize = 64 * 1024;
const MAX_QMP_RESPONSE_LINES: usize = 32;
const QMP_ABSOLUTE_EXTENT: u32 = 32_768;
const QMP_OUTPUT_WIDTH: u32 = 1_280;
const FIREFOX_AUDIO_RATE: u32 = 48_000;
const FIREFOX_AUDIO_CHANNELS: u16 = 2;
#[cfg(test)]
const FIREFOX_AUDIO_HZ: f64 = 440.0;
const FIREFOX_AUDIO_MIN_HZ: f64 = 435.0;
const FIREFOX_AUDIO_MAX_HZ: f64 = 445.0;
const FIREFOX_AUDIO_HZ_STEP: f64 = 0.25;
const FIREFOX_AUDIO_MIN_ACTIVE_MS: u64 = 900;
const FIREFOX_AUDIO_MAX_ACTIVE_MS: u64 = 1_300;
const FIREFOX_AUDIO_ACTIVE_MS: (u64, u64) =
    (FIREFOX_AUDIO_MIN_ACTIVE_MS, FIREFOX_AUDIO_MAX_ACTIVE_MS);
const FIREFOX_AUDIO_ACTIVE_FLOOR: i32 = 256;
const FIREFOX_AUDIO_MAX_INTERNAL_QUIET_FRAMES: usize = 64;
const FIREFOX_AUDIO_FIT_WINDOW_FRAMES: usize = 4_800;
const FIREFOX_AUDIO_FIT_STRIDE_FRAMES: usize = FIREFOX_AUDIO_FIT_WINDOW_FRAMES / 2;
const FIREFOX_AUDIO_MIN_PEAK: i32 = 1_000;
const FIREFOX_AUDIO_MIN_AC_RMS: f64 = 1_000.0;
const FIREFOX_AUDIO_MIN_MEAN_CORRELATION: f64 = 0.85;
const FIREFOX_AUDIO_MIN_WINDOW_CORRELATION: f64 = 0.9;
const FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS: usize = 7;
const FIREFOX_AUDIO_MAX_TRANSIENT_RUNS: usize = 2;
const FIREFOX_AUDIO_CAPTURE_MARGIN_SECS: u64 = 2;
/// The volume-down presses the input boot makes before Firefox's tone,
/// each one five percent of td-audio's output from unity, so the tone is
/// recorded at 80% (td-compositor/DESIGN.md, "VOLUME").
const FIREFOX_AUDIO_VOLUME_STEPS: usize = 4;
/// The output level those presses leave, as a fraction of unity.
const FIREFOX_AUDIO_KEYED_LEVEL: f64 = 0.80;
/// The quarter-gain full-scale sine's AC RMS at unity, 0.25 * 32767 / sqrt 2:
/// what the rung-27h landing run measured (5,792.4) before the keys.
const FIREFOX_AUDIO_UNITY_AC_RMS: f64 = 5_792.4;
/// How far each channel's AC RMS may sit from the keyed level's. One step
/// either side is 17% or more away, so the band says which level played.
const FIREFOX_AUDIO_KEYED_RMS_TOLERANCE: f64 = 0.08;
/// At 48 kHz stereo S16, the physical-input boot's host timeout remains below
/// the 768 MiB absolute capture ceiling: the applications' fetch
/// (applications/updates.md#flathub-applications) took the timeout past the 640 MiB one, and the
/// unit test below pins that the default timeout fits. QEMU records leading/trailing silence too,
/// so the disk ceiling covers that whole bound while verification streams it.
const MAX_AUDIO_CAPTURE_BYTES: u64 = 768 * 1024 * 1024;
const QMP_OUTPUT_HEIGHT: u32 = 800;
// The file chooser's client rectangle, by td-compositor's
// `portal_dialog_placement`: a frame three quarters of the output wide and of
// the height below the 24-row bar, centred there, less its 20-row title band.
// The portal reports its size; the origin it cannot report, so it is derived.
const PORTAL_BAR_HEIGHT: usize = 24;
const PORTAL_TITLE_HEIGHT: usize = 20;
const PORTAL_USABLE_HEIGHT: usize = QMP_OUTPUT_HEIGHT as usize - PORTAL_BAR_HEIGHT;
const PORTAL_FRAME_WIDTH: usize = QMP_OUTPUT_WIDTH as usize * 3 / 4;
const PORTAL_FRAME_HEIGHT: usize = PORTAL_USABLE_HEIGHT * 3 / 4;
const PORTAL_CLIENT_X: usize = (QMP_OUTPUT_WIDTH as usize - PORTAL_FRAME_WIDTH) / 2;
const PORTAL_CLIENT_Y: usize =
    PORTAL_BAR_HEIGHT + (PORTAL_USABLE_HEIGHT - PORTAL_FRAME_HEIGHT) / 2 + PORTAL_TITLE_HEIGHT;
const PORTAL_CLIENT_WIDTH: usize = PORTAL_FRAME_WIDTH;
const PORTAL_CLIENT_HEIGHT: usize = PORTAL_FRAME_HEIGHT - PORTAL_TITLE_HEIGHT;
/// Where the pointer waits while the chooser is captured: the output's last
/// row, inside the gap below the tiles, at the first column of the divider
/// between the two, outside the chooser and any window.
const PORTAL_POINTER_PARK: (u32, u32) = (TILE_GAP + TERMINAL_TILE_WIDTH, QMP_OUTPUT_HEIGHT - 1);
// The file chooser renders on td-ui's light palette (increment 7c): a chrome
// ground, the filter field on paper, and the selected list row highlighted.
// These are `td_ui::raster::{CHROME, PAPER}` and `td_ui::chrome::SELECTED_ROW`
// in the screenshot's RGB order; the source cross-check test pins them to the
// toolkit constants so a palette change reaches this scanner.
const PORTAL_GROUND_RGB: [u8; 3] = [0xe1, 0xdb, 0xcf];
const PORTAL_FIELD_RGB: [u8; 3] = [0xee, 0xe8, 0xdc];
const PORTAL_SELECTED_RGB: [u8; 3] = [0xc9, 0xc1, 0xb2];
const MAX_SCREENSHOT_HEADER_BYTES: usize = 4096;
const MAX_SCREENSHOT_BYTES: usize =
    QMP_OUTPUT_WIDTH as usize * QMP_OUTPUT_HEIGHT as usize * 3 + MAX_SCREENSHOT_HEADER_BYTES;
// td-compositor's tile gap, which its outer inset and the divider between
// two tiles both are. The terminal is the left of two tiles on the first
// workspace, and a split's remainder pixel goes to its first child.
const TILE_GAP: u32 = 2;
const TERMINAL_TILE_WIDTH: u32 = (QMP_OUTPUT_WIDTH - 3 * TILE_GAP).div_ceil(2);
const TERMINAL_CONTENT_X: u32 = TILE_GAP;
const TERMINAL_CONTENT_Y: u32 = PORTAL_BAR_HEIGHT as u32 + TILE_GAP + PORTAL_TITLE_HEIGHT as u32;
const TERMINAL_CONTENT_HEIGHT: u32 = QMP_OUTPUT_HEIGHT - TERMINAL_CONTENT_Y - TILE_GAP;
const TERMINAL_CELL_WIDTH: u32 = 8;
const TERMINAL_CELL_HEIGHT: u32 = 16;
const TERMINAL_ROWS: u16 = (TERMINAL_CONTENT_HEIGHT / TERMINAL_CELL_HEIGHT) as u16;
const TERMINAL_COLUMNS: u16 = (TERMINAL_TILE_WIDTH / TERMINAL_CELL_WIDTH) as u16;
const TERMINAL_CLIPBOARD_TEXT: &[u8; 7] = b"Welcome";
const TERMINAL_CLIPBOARD_CELLS: u16 = TERMINAL_CLIPBOARD_TEXT.len() as u16;
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 107;

/// Cap on retained console/diagnostic bytes. The console is scanned incrementally
/// and only the last CAP bytes are kept, so a kernel that floods ttyS0 without
/// panicking cannot balloon memory or turn the poll loop quadratic. The marker is
/// latched the moment it is seen, so trimming older bytes never loses it.
const CAP: usize = 256 * 1024;
/// How long a marker kill waits for an empty side channel to fill.
const SIDE_CHANNEL_GRACE: Duration = Duration::from_secs(10);
/// How long a display lost after the guest's last screen, once the
/// guest's persistent shutdown marker is seen, waits for QEMU's own exit
/// to account for it.
const SCREEN_EXIT_GRACE: Duration = Duration::from_secs(5);

/// Whether QEMU exits on its own within `grace`; with none, whether it
/// already has.
fn exits_within(child: &mut Child, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => return false,
        }
    }
}

/// Per-poll read budget. Bounds the inner drain loop so the outer deadline check
/// runs regularly even if qemu writes ttyS0 as fast as we read it.
const DRAIN_BUDGET: usize = 4 * 1024 * 1024;

/// Disk ceiling on the COMBINED on-disk capture — `console.log` (ttyS0 via
/// `-serial file:`, or a serial shell's socket logfile) plus `diag.log` (qemu's own stdout/stderr). The in-memory
/// capture is trimmed to CAP, but both files keep appending on disk, so a guest that
/// floods ttyS0 OR a qemu that floods stderr could fill the scratch filesystem. When
/// their sum crosses this ceiling the boot is aborted (qemu killed) and reported as
/// flooded — generous enough that a normal boot's few KiB of printk never trips it.
const MAX_CONSOLE_BYTES: u64 = 64 * 1024 * 1024;
const PERSISTENT_DEPLOYMENT_COPIES: u64 = 3;
// Reserve three GiB of non-debug deployment payload per transactional copy,
// separately from each copy's debug-ceiling allowance, writable-state
// headroom and application caches. The sparse volume does not allocate
// its whole logical size on the host.
const PERSISTENT_NON_DEBUG_BYTES: u64 = 9 * 1024 * 1024 * 1024;
const PERSISTENT_VOLUME_HEADROOM: u64 = 1024 * 1024 * 1024;
/// The application accounts' Flathub caches on `/home`
/// (applications/updates.md#flathub-applications): Firefox and its runtime, with
/// room for a generation being fetched.
pub(crate) const APPLICATION_CACHE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const PERSISTENT_VOLUME_BYTES: u64 = td_engine::target_profile::DEPLOYMENT_DEBUG_CEILING_BYTES
    * PERSISTENT_DEPLOYMENT_COPIES
    + PERSISTENT_NON_DEBUG_BYTES
    + PERSISTENT_VOLUME_HEADROOM
    + APPLICATION_CACHE_BYTES;
// Published desktops need room for private development stores and checkouts.
// This is virtual capacity; untouched space remains sparse on the host.
pub(crate) const PUBLISHED_VOLUME_BYTES: u64 = 256 * 1024 * 1024 * 1024;
pub(crate) const INSTALLATION_VOLUME_BYTES: u64 = 2 * 1024 * 1024 * 1024 * 1024;
// A 64 MiB console needs 17 passes including EOF; allow seven EINTR retries.
const FINAL_DRAIN_PASSES: usize = 24;

/// How the boot loop terminated. Callers combine this with latched protocol
/// evidence; floods are rejected directly before a result is returned.
enum EndReason {
    MarkerSeen,
    QemuExited(ExitStatus),
    TimedOut(u64),
    Flooded(u64),
    AudioFlooded { bytes: u64, ceiling: u64 },
}

/// Outcome of a boot attempt.
#[derive(Default)]
struct ConsoleEvidence {
    target: bool,
    greeter: bool,
    current_rejected: bool,
    selected_current: bool,
    selected_previous: bool,
    selected_current_id: Option<String>,
    selected_previous_id: Option<String>,
    attempt_consumed: bool,
    attempts_exhausted: bool,
    bookkeeping_unavailable: bool,
    root_read_only: bool,
    etc_read_only: bool,
    etc_mutable: bool,
    login_directory: bool,
    firstboot_new: bool,
    firstboot_stable: bool,
    principals_enrolled: bool,
    compositor_devices_private: bool,
    /// This machine's SSH host-key fingerprint, as td-firstboot printed it. An
    /// Option rather than a bool because its VALUE is the evidence: comparing it
    /// across reboots is what proves the identity persisted rather than merely
    /// that some key existed on each boot.
    host_key: Option<String>,
    /// The `BUILD_ID` value `/etc/rootcheck` read from `/etc/os-release`.
    os_release_build: Option<String>,
    state_writable: bool,
    state_owner: bool,
    uutils_runtime: bool,
    ripgrep_fd_runtime: bool,
    git_runtime: bool,
    sshd: bool,
    root_ssh_refused: bool,
    sshd_jail: bool,
    su_absent: bool,
    td_util_runtime: bool,
    td_txt_runtime: bool,
    td_init_runtime: bool,
    td_login_runtime: bool,
    td_busd_runtime: bool,
    td_portal_runtime: bool,
    td_secret_runtime: bool,
    td_portal_request_runtime: bool,
    td_portal_unavailable_runtime: bool,
    td_sandbox_kernel: bool,
    td_jail_transition: bool,
    td_jail_seccomp: bool,
    /// The whole KMS line, not a flag. The backend is built on the driver,
    /// the connector's mode and the swap chain's framebuffers, and an image
    /// that still has a card but has stopped offering a usable mode would
    /// satisfy a boolean while failing the thing the marker is for.
    td_compositor_kms: Option<String>,
    /// The KMS marker anywhere, whoever printed it: a server that must run
    /// no compositor is refused one from any unit, not only `[wayland]`.
    td_compositor_kms_anywhere: bool,
    td_compositor_flip: Option<String>,
    td_jail_kill_reaps: bool,
    td_firefox: bool,
    td_firefox_content: bool,
    td_firefox_support: bool,
    td_terminal_authority_armed: bool,
    td_terminal_authority_ready: bool,
    td_terminal_authority: bool,
    td_firefox_input_armed: bool,
    td_firefox_input_focused: bool,
    td_firefox_input_menu: bool,
    td_firefox_input: bool,
    td_firefox_soak: bool,
    td_firefox_seccomp_audit: bool,
    td_term_clipboard_focus: Option<u32>,
    /// td-setup's page states, in the order it said them: each a sequence
    /// number, one past the last, and the state.
    td_setup_shown: Vec<(u32, String)>,
    /// Why a said state is missing from `td_setup_shown`, once one is.
    td_setup_lost: Option<String>,
    /// Set by the boot loop, not the console: the wizard's script ran to
    /// its last key, after which only the guest ends the boot.
    td_setup_script_complete: bool,
    td_term_clipboard_target: Option<TerminalClipboardTarget>,
    td_term_clipboard_selection: bool,
    td_term_clipboard: bool,
    td_term_clipboard_sent: bool,
    td_firefox_clipboard_refocus_armed: bool,
    td_firefox_clipboard_window_armed: bool,
    td_firefox_clipboard_session_ready: bool,
    td_firefox_input_failed: bool,
    td_firefox_clipboard_focus_retry_one: bool,
    td_firefox_clipboard_focus_retry_two: bool,
    td_firefox_clipboard_armed: bool,
    td_firefox_clipboard_retry: bool,
    td_firefox_clipboard: bool,
    td_firefox_download_armed: bool,
    td_firefox_download: bool,
    td_firefox_file_chooser_refocus_armed: bool,
    td_firefox_file_chooser_armed: bool,
    td_firefox_file_chooser_focused: bool,
    td_firefox_file_chooser_presented: Option<PortalPresentation>,
    td_firefox_file_chooser_pixels: bool,
    td_firefox_file_chooser: bool,
    td_application_cursor: bool,
    /// Where this boot's volume steps start, which names the lines below.
    volume_from: VolumeFrom,
    /// Each volume-down step the compositor reported applied, in order.
    td_volume_steps: [bool; FIREFOX_AUDIO_VOLUME_STEPS],
    td_volume_unavailable: bool,
    /// A whole, well-formed volume line that is none of the steps: a level
    /// off the grid, or muted.
    td_volume_unexpected: bool,
    td_profiler_attribution: bool,
    initramfs_freed: bool,
    td_wayland_runtime: bool,
    td_pointer_absolute: bool,
    td_term_runtime: bool,
    td_fetch_ok: bool,
    td_software_install: bool,
    td_grant_request: bool,
    td_sandbox_account: bool,
    td_agent_workspace: bool,
    td_mail_running: bool,
    td_news_running: bool,
    td_web_running: bool,
    td_web_link_opened: bool,
    td_pdf_running: bool,
    /// The open evidence asked the host for the card's key.
    td_pdf_card_ready: bool,
    td_pdf_opened: bool,
    td_applications_placed: bool,
    persist_write: bool,
    persist_read: bool,
    boot_success: bool,
    deploy_install: bool,
    deploy_rollback: bool,
    shutdown: bool,
    net_up: bool,
    net_resolve: bool,
    net_reach: bool,
    git_https: bool,
    firefox_network: bool,
    kexec_stage1: bool,
    kernel_panic: bool,
}

impl ConsoleEvidence {
    /// The evidence a boot starts from: empty, its volume steps counted from
    /// where its plan's physical input starts them.
    fn for_input(physical_input: Option<VolumeFrom>) -> Self {
        Self {
            volume_from: physical_input.unwrap_or_default(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PortalPresentation {
    width: usize,
    height: usize,
    checksum: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TerminalClipboardTarget {
    row: u16,
    column: u16,
}

struct BootResult {
    /// Protocol evidence latched while reading ttyS0, before the diagnostic tail
    /// is trimmed. This keeps early boot markers authoritative under noisy printk.
    evidence: ConsoleEvidence,
    /// qemu terminated on its OWN with a success status: a clean guest-initiated
    /// power-off under `-no-reboot`. Only meaningful when the boot was allowed to run
    /// to the guest's own shutdown (`kill_on_marker = false`); the marker-killed modes
    /// reap qemu themselves and leave this false. `qemu-boot-system` asserts it — "exit
    /// powers off" means the VM terminated cleanly, not that the oracle killed it.
    exited_clean: bool,
    /// This runner successfully sent SIGKILL at the marker and reaped that signal.
    marker_killed: bool,
    /// How the boot loop ended, for a FAILED boot's error message.
    reason: String,
    /// Bounded, lossily-decoded tail of ttyS0 (or qemu's own diagnostics if ttyS0
    /// was empty), for error context.
    console: String,
    /// Wall-clock time from qemu spawn through the bounded final console drain.
    elapsed: Duration,
    /// The first physical-input boot replaces the silent QEMU audio backend with
    /// a bounded WAV capture. Keeping a failed parse here lets the more specific
    /// browser/guest markers report first, rather than hiding them behind a
    /// secondary missing-file error.
    firefox_audio: FirefoxAudioCapture,
}

#[derive(Debug)]
enum FirefoxAudioCapture {
    NotRequested,
    Verified(FirefoxAudioEvidence),
    Invalid(String),
}

#[derive(Clone, Copy, Debug)]
struct FirefoxAudioEvidence {
    active_ms: u64,
    peak: i32,
    fitted_hz: f64,
    left_crossing_hz: f64,
    right_crossing_hz: f64,
    left_ac_rms: f64,
    right_ac_rms: f64,
    left_correlation: f64,
    right_correlation: f64,
    left_transient_windows: usize,
    right_transient_windows: usize,
    left_transient_runs: usize,
    right_transient_runs: usize,
}

fn kernel_probe(
    admission: &Alloc,
    vmm: &Path,
    images: (&Path, &Path),
    memory: &str,
    disk: Option<&Path>,
    tpm: Option<&Path>,
    marker: &str,
) -> Result<BootResult, String> {
    let (kernel, initrd) = images;
    let mut command = Command::new(vmm);
    command
        .arg(kernel)
        .arg(initrd)
        .arg(kernel_append(""))
        .args(["--memory-mib", memory]);
    if let Some(path) = disk {
        command.arg("--disk-ro").arg(path);
    }
    // ACPI tables in reserved RAM, through which Linux finds td's TPM.
    if let Some(state) = tpm {
        command.arg("--acpi").arg("--tpm").arg(state);
    }
    native_console::boot_to_marker(
        admission,
        command,
        marker,
        boot_timeout(),
        native_console::AfterMarker::AllowReset,
    )
}

pub(crate) fn run_kernel(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let (kernel, initrd) = build_kernel(runner)?;
    let plain = kernel_probe(
        runner.admission,
        vmm,
        (&kernel, &initrd),
        "256",
        None,
        None,
        MARKER,
    )?;
    let scratch =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "kernel-tpm")
            .map_err(|e| native_console::error(runner.admission, "create TPM fixture", e))?;
    let state = native_server::child(runner.admission, scratch.path(), "tpm.state")?;
    let measured = kernel_probe(
        runner.admission,
        vmm,
        (&kernel, &initrd),
        "256",
        None,
        Some(&state),
        MARKER,
    )?;
    for (result, tpm) in [(&plain, false), (&measured, true)] {
        if tpm_bindings(&result.console) != usize::from(tpm) {
            return Err(native_console::error(
                runner.admission,
                "direct boot",
                "the TPM's presence disagrees with its attachment",
            ));
        }
    }
    suspend_probe(runner, vmm, &kernel, &initrd, scratch.path())?;
    println!(
        "PASS: the kernel ran its td-sh initramfs ({MARKER}), found td's TPM through ACPI, and resumed from suspend-to-RAM"
    );
    Ok(())
}

/// The guest's /init for the suspend probe: it enters S3 (deep) and, once
/// woken, reports its boot clock across the sleep and the success count.
const SUSPEND_INIT: &[u8] = b"#!/bin/sh\n\
/bin/td-util mkdir -p /sys /proc\n\
/bin/td-init mount -t sysfs sysfs /sys\n\
/bin/td-init mount -t proc proc /proc\n\
echo deep > /sys/power/mem_sleep\n\
echo \"TD-S3-BEFORE $(/bin/td-util cat /proc/uptime)\"\n\
echo TD-S3-SUSPENDING\n\
echo mem > /sys/power/state\n\
echo \"TD-S3-AFTER $(/bin/td-util cat /proc/uptime) $(/bin/td-util cat /sys/power/suspend_stats/success)\"\n\
echo TD-S3-RESUMED\n\
exec /bin/td-init reboot -f\n";

/// How long the host holds a suspended guest before waking it.
const SUSPEND_HOLD: Duration = Duration::from_secs(5);

/// A direct boot with ACPI suspends to RAM; the host wakes it over the
/// control socket after `SUSPEND_HOLD`, and the guest must resume with its
/// boot clock advanced across the sleep.
fn suspend_probe(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    kernel: &Path,
    initrd: &Path,
    scratch: &Path,
) -> Result<(), String> {
    use td_engine::cpio::{Entry, Kind};
    let admission = runner.admission;
    let initramfs = native_server::child(admission, scratch, "suspend.cpio")?;
    // The copy keeps the store's read-only mode; the overlay appends to it.
    let length = fs::copy(initrd, &initramfs)
        .and_then(|length| {
            fs::set_permissions(&initramfs, fs::Permissions::from_mode(0o600)).map(|()| length)
        })
        .map_err(|e| native_console::error(admission, "copy the initramfs", e))?;
    let archive = fixture_archive(
        admission,
        &[Entry {
            name: "init",
            mode: 0o755,
            kind: Kind::File(SUSPEND_INIT),
        }],
    )?;
    let length = usize::try_from(length)
        .map_err(|e| native_console::error(admission, "initramfs length", e))?;
    append_initramfs(admission, &initramfs, length, &archive)?;
    let endpoints = native_console::Endpoints::new(admission, "td-suspend")?;
    let mut directory = [0; native_console::FD_PATH_BYTES];
    let control = native_server::child(admission, endpoints.sockets(&mut directory)?, "control")?;
    let mut command = Command::new(vmm);
    command
        .arg(kernel)
        .arg(&initramfs)
        .arg(kernel_append(""))
        .args(["--memory-mib", "256", "--acpi"]);
    endpoints.grant(admission, &mut command)?;
    command.args(["--control", "control"]);
    let diagnostics = native_server::child(admission, scratch, "suspend.err")?;
    let errors = File::create(&diagnostics)
        .map_err(|e| native_console::error(admission, "monitor diagnostics", e))?;
    command.stderr(errors);
    let result = native_console::boot_through_markers(
        admission,
        command,
        &["TD-S3-SUSPENDING", "TD-S3-RESUMED"],
        boot_timeout(),
        native_console::AfterMarker::AllowReset,
        |index, _| {
            if index == 0 {
                thread::sleep(SUSPEND_HOLD);
                UnixDatagram::unbound()
                    .and_then(|socket| socket.send_to(b"wake", &control))
                    .map_err(|e| native_console::error(admission, "wake the guest", e))?;
            }
            Ok(())
        },
    )?;
    let uptime = |prefix: &str| {
        result
            .console
            .lines()
            .find_map(|line| line.trim_end().strip_prefix(prefix))
            .and_then(|rest| rest.split_ascii_whitespace().next())
            .and_then(|seconds| seconds.parse::<f64>().ok())
    };
    let successes = result
        .console
        .lines()
        .find_map(|line| line.trim_end().strip_prefix("TD-S3-AFTER "))
        .and_then(|rest| rest.split_ascii_whitespace().nth(2));
    // The kernel entered S3 and resumed, and td-vmm, not a plain return
    // from the sleep write, took the write and then sent it back through
    // its own waking vector.
    let resumed = fs::read_to_string(&diagnostics).is_ok_and(|text| {
        matches!(
            (
                text.find("td-vmm: suspended to RAM"),
                text.find("td-vmm: resumed from S3 at waking vector 0x"),
            ),
            (Some(suspended), Some(resumed)) if suspended < resumed
        )
    });
    let entered = resumed
        && [
            "PM: suspend entry (deep)",
            "ACPI: PM: Preparing to enter system sleep state S3",
            "ACPI: PM: Low-level resume complete",
            "ACPI: PM: Waking up from system sleep state S3",
        ]
        .iter()
        .all(|line| result.console.contains(line));
    match (uptime("TD-S3-BEFORE "), uptime("TD-S3-AFTER "), successes) {
        (Some(before), Some(after), Some("1"))
            if entered && after - before >= SUSPEND_HOLD.as_secs_f64() - 1.0 =>
        {
            Ok(())
        }
        _ => {
            // Report what the guest and its kernel said about the sleep.
            let line = |needle: &str| {
                result
                    .console
                    .lines()
                    .find(|line| line.contains(needle))
                    .map_or("(missing)", str::trim_end)
            };
            let evidence = td_engine::allocation::format_in(
                admission,
                format_args!(
                    "{}\n{}\n{}\n{}\n{}\n{}\n{}",
                    line("TD-S3-BEFORE "),
                    line("TD-S3-AFTER "),
                    line("PM: suspend entry"),
                    line("enter system sleep state"),
                    line("Low-level resume complete"),
                    line("Waking up from system sleep state"),
                    if resumed {
                        "td-vmm reported its resume"
                    } else {
                        "td-vmm reported no resume"
                    },
                ),
            )
            .unwrap_or_default();
            Err(native_console::error(
                admission,
                "the guest did not sleep and resume once across the hold",
                evidence,
            ))
        }
    }
}

/// How many kernels in a console bound the TIS driver to td's TPM after
/// finding it through ACPI.
fn tpm_bindings(console: &str) -> usize {
    let interpreted = console
        .lines()
        .filter(|line| line.contains("ACPI: Interpreter enabled"))
        .count();
    let bound = console
        .lines()
        .filter(|line| line.contains("tpm_tis MSFT0101:00: 2.0 TPM (vendor-id 0x7464"))
        .count();
    if interpreted == bound {
        bound
    } else {
        usize::MAX
    }
}

pub(crate) fn run_erofs(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let scratch = release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "erofs")
        .map_err(|e| native_console::error(runner.admission, "create EROFS fixture", e))?;
    let disk = build_probe_image(runner, scratch.path())?;
    let (kernel, initrd) = build_kernel(runner)?;
    kernel_probe(
        runner.admission,
        vmm,
        (&kernel, &initrd),
        "256",
        Some(&disk),
        None,
        EROFS_MARKER,
    )?;
    // Again with direct-boot ACPI: the virtio disk's interrupts now route
    // through the DSDT's _PRT, and the read must still complete.
    let state = native_server::child(runner.admission, scratch.path(), "tpm.state")?;
    let routed = kernel_probe(
        runner.admission,
        vmm,
        (&kernel, &initrd),
        "256",
        Some(&disk),
        Some(&state),
        EROFS_MARKER,
    )?;
    if tpm_bindings(&routed.console) != 1 {
        return Err(native_console::error(
            runner.admission,
            "direct boot with ACPI",
            "Linux did not find td's TPM through ACPI",
        ));
    }
    println!(
        "PASS: td-sh read the sentinel from the read-only EROFS disk ({EROFS_MARKER}), also with ACPI routing"
    );
    Ok(())
}

/// `qemu-boot-system`: the headless end-to-end proof of persistent deployment boot.
/// It builds a Btrfs volume containing a verified deployment, an incoming candidate,
/// and @var. One fixture proves a pending candidate is acknowledged and stays free of
/// attempt state. A fresh
/// fixture then fails every configured candidate attempt before the health target and
/// must automatically restore verified previous. A final fixture proves corrupt-current
/// fallback independently. Every full boot also asserts the immutable root, writable
/// state, and clean self-exit; healthy boots assert the runtime target.
pub(crate) fn run_system(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let mut release_delivery = release_delivery::Delivery::new(runner, "system-x86-64")?;
    let (bzimage, selector, deployment) = build_system(runner)?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;
    let machine = SystemMachine {
        runner,
        vmm,
        mkfs: &mkfs,
    };
    let seccomp_probe = build_td_jail_seccomp_probe(runner)?;
    // One volume identity for the run: its UUID rides the selector this boots.
    // Root-owned, because the oracle's `td-boot update` passes refuse a channel
    // its guest root does not own.
    let identity =
        RunVolume::generate_root_owned(PathBuf::from(runner.builder_command().get_program()))?;
    let init_cpio =
        provision_selector(runner.admission, &selector, runner.scratch_dir(), &identity)?;
    let volume = runner.scratch_dir().join("system-volume.btrfs");
    let fixture = create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        VolumeLayout::Transactional,
        true,
        &identity,
        Some(&seccomp_probe),
        VolumePurpose::Fixture,
        None,
        None,
        Some(&mut release_delivery),
    )?;
    if fixture.initial_id == fixture.alternate_id {
        return Err("transaction fixture candidate did not change the deployment id".to_string());
    }

    println!(
        "   [native-boot-system] td-vmm exercises transactional install, boot-attempt rollback, and corrupt-current fallback: selector -> verified kexec -> loop-mounted root.erofs + persistent @var -> greeter\n              shim kernel:    {}\n              initramfs:      {}\n              Btrfs volume:   {}\n              initial:        {}\n              candidate:      {}",
        bzimage.display(),
        init_cpio.display(),
        volume.display(),
        fixture.initial_id,
        fixture.alternate_id
    );

    let wait_token = autotest_wait_token(boot_timeout());
    let install_tokens = format!(
        "{AUTOTEST_CMDLINE_TOKEN} {wait_token} {PERSIST_WRITE_CMDLINE_TOKEN} \
         {DEPLOY_INSTALL_CMDLINE_TOKEN}"
    );
    let first_tokens = firefox_input_boot_tokens(&install_tokens);
    let first = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &first_tokens,
        "install",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &first,
        PersistencePhase::Write,
        IdentityPhase::Fresh,
        "install",
        SelectionExpectation::Current,
    )?;
    validate_firefox_input(runner.admission, &first, true)?;
    validate_firefox_seccomp_audit(&first, false)?;
    require_selected_deployment(
        &first,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &fixture.initial_id,
        "install boot",
    )?;
    require_action_marker(
        &first,
        first.evidence.deploy_install,
        SYSTEM_DEPLOY_INSTALL_MARKER,
        "install",
    )?;
    // Asked of the same boot rather than of a later one, because the pass ends
    // where it began: it rolls back to the deployment that is running and then
    // reinstalls, so nothing downstream can tell it happened. This marker is
    // the only report that it did.
    require_action_marker(
        &first,
        first.evidence.deploy_rollback,
        SYSTEM_DEPLOY_ROLLBACK_MARKER,
        "install",
    )?;
    if first.evidence.attempt_consumed || first.evidence.attempts_exhausted {
        return Err(format!(
            "the install boot unexpectedly consumed or exhausted a boot-attempt budget. \
             Last serial output:\n{}",
            tail(&first.console, 80)
        ));
    }
    check_persistent_volume(&btrfs, &volume)?;

    let healthy_tokens =
        format!("{AUTOTEST_CMDLINE_TOKEN} {wait_token} {PERSIST_READ_CMDLINE_TOKEN}");
    // This boot alone asks for the PDF open evidence: it has no Firefox input
    // for the open-with card to take keys from, and its host presses the
    // card's key when the guest says the card is ready.
    let pdf_open_tokens = td_engine::allocation::format_in(
        runner.admission,
        format_args!("{healthy_tokens} {PDF_OPEN_CMDLINE_TOKEN}"),
    )
    .map_err(|_| "no memory for the PDF open boot's tokens")?;
    let healthy_candidate = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &pdf_open_tokens,
        "healthy pending candidate",
        runner.scratch_dir(),
        true,
    )?;
    let moved = format!("TD-BOOT-VOLUME {} /dev/vdb", identity.uuid());
    if !healthy_candidate
        .console
        .lines()
        .any(|line| reports_marker(line, &moved))
    {
        return Err("reordered system boot did not resolve its UUID on /dev/vdb".into());
    }
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &healthy_candidate,
        PersistencePhase::Read,
        IdentityPhase::Reused,
        "healthy pending candidate",
        SelectionExpectation::Current,
    )?;
    // After the boot's general proof, so a failure there is named as itself.
    require_pdf_opened(runner.admission, &healthy_candidate)?;
    require_selected_deployment(
        &healthy_candidate,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &fixture.alternate_id,
        "healthy pending candidate boot",
    )?;
    require_action_marker(
        &healthy_candidate,
        healthy_candidate.evidence.attempt_consumed,
        td_boot_protocol::ATTEMPT_CONSUMED_MARKER,
        "healthy pending candidate",
    )?;
    // The reboot-crossing proof. The marker only says td-firstboot found an identity
    // already there; this says it is the SAME one, which is what a client pinning a
    // host key (or a fleet keyed by machine-id) actually depends on.
    require_same_identity(
        &first,
        &healthy_candidate,
        "install",
        "healthy pending candidate",
    )?;
    if healthy_candidate.evidence.attempts_exhausted {
        return Err(format!(
            "the healthy pending candidate unexpectedly exhausted its boot budget. \
             Last serial output:\n{}",
            tail(&healthy_candidate.console, 80)
        ));
    }
    check_persistent_volume(&btrfs, &volume)?;

    let stable_candidate = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &healthy_tokens,
        "acknowledged candidate",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &stable_candidate,
        PersistencePhase::Read,
        IdentityPhase::Reused,
        "acknowledged candidate",
        SelectionExpectation::Current,
    )?;
    require_selected_deployment(
        &stable_candidate,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &fixture.alternate_id,
        "acknowledged candidate boot",
    )?;
    require_same_identity(
        &first,
        &stable_candidate,
        "install",
        "acknowledged candidate",
    )?;
    if stable_candidate.evidence.attempt_consumed || stable_candidate.evidence.attempts_exhausted {
        return Err(format!(
            "the acknowledged candidate retained boot-attempt state after success. \
             Last serial output:\n{}",
            tail(&stable_candidate.console, 80)
        ));
    }
    check_persistent_volume(&btrfs, &volume)?;

    // Audit is deliberately a second physical-input boot. Kernel audit work
    // measurably perturbs the independent HDA waveform under TCG even when
    // notice records stay off the serial console. The first boot above is the
    // audio authority; this boot repeats the real Firefox workload with the
    // exact LOG filter and audit oracle, but uses the host-silent audio backend.
    // Its volume keys start from the 80% the first boot's left, which td-audio
    // kept on this volume through the boots between: the restart proof of
    // its kept levels.
    let audit_tokens = firefox_audit_boot_tokens(&healthy_tokens);
    let seccomp_audit = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &audit_tokens,
        "outer-seccomp audit",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &seccomp_audit,
        PersistencePhase::Read,
        IdentityPhase::Reused,
        "outer-seccomp audit",
        SelectionExpectation::Current,
    )?;
    validate_firefox_input(runner.admission, &seccomp_audit, false)?;
    validate_firefox_seccomp_audit(&seccomp_audit, true)?;
    require_selected_deployment(
        &seccomp_audit,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &fixture.alternate_id,
        "outer-seccomp audit boot",
    )?;
    require_same_identity(&first, &seccomp_audit, "install", "outer-seccomp audit")?;
    if seccomp_audit.evidence.attempt_consumed
        || seccomp_audit.evidence.attempts_exhausted
        || seccomp_audit.evidence.bookkeeping_unavailable
    {
        return Err(format!(
            "the outer-seccomp audit changed settled deployment state. \
             Last serial output:\n{}",
            tail(&seccomp_audit.console, 80)
        ));
    }
    check_persistent_volume(&btrfs, &volume)?;

    let failure_fixture = create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        VolumeLayout::Transactional,
        true,
        &identity,
        Some(&seccomp_probe),
        VolumePurpose::Fixture,
        None,
        None,
        Some(&mut release_delivery),
    )?;
    if failure_fixture.initial_id != fixture.initial_id
        || failure_fixture.alternate_id != fixture.alternate_id
    {
        return Err("recreated transaction fixture changed deployment ids".to_string());
    }
    let failure_install = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &install_tokens,
        "failure-sequence install",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &failure_install,
        PersistencePhase::Write,
        IdentityPhase::Fresh,
        "failure-sequence install",
        SelectionExpectation::Current,
    )?;
    require_selected_deployment(
        &failure_install,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &failure_fixture.initial_id,
        "failure-sequence install boot",
    )?;
    require_action_marker(
        &failure_install,
        failure_install.evidence.deploy_install,
        SYSTEM_DEPLOY_INSTALL_MARKER,
        "failure-sequence install",
    )?;
    require_action_marker(
        &failure_install,
        failure_install.evidence.deploy_rollback,
        SYSTEM_DEPLOY_ROLLBACK_MARKER,
        "failure-sequence install",
    )?;
    // The @var was recreated, so this is a DIFFERENT machine and must have a
    // different host key. Equality here would mean the key is coming from the image
    // rather than from this machine's entropy — i.e. every machine that boots the
    // image shares one host identity, exactly what moving the key to /var prevents.
    require_distinct_identity(
        &first,
        &failure_install,
        "install",
        "failure-sequence install",
    )?;
    if failure_install.evidence.attempt_consumed || failure_install.evidence.attempts_exhausted {
        return Err(format!(
            "the failure-sequence install unexpectedly consumed or exhausted a boot-attempt budget. \
             Last serial output:\n{}",
            tail(&failure_install.console, 80)
        ));
    }
    check_persistent_volume(&btrfs, &volume)?;

    let candidate_tokens =
        format!("{wait_token} {PERSIST_READ_CMDLINE_TOKEN} {BOOT_FAIL_TARGET_CMDLINE_TOKEN}");
    for attempt in 1..=td_boot_protocol::DEFAULT_BOOT_ATTEMPTS {
        let ordinal = format!("candidate attempt {attempt}");
        let candidate = boot_failed_target_once(
            &machine,
            &bzimage,
            &init_cpio,
            &volume,
            &candidate_tokens,
            &ordinal,
            runner.scratch_dir(),
        )?;
        validate_failed_target_boot(&candidate, &ordinal)?;
        require_selected_deployment(
            &candidate,
            td_boot_protocol::SELECTED_CURRENT_MARKER,
            &failure_fixture.alternate_id,
            &ordinal,
        )?;
        require_action_marker(
            &candidate,
            candidate.evidence.attempt_consumed,
            td_boot_protocol::ATTEMPT_CONSUMED_MARKER,
            &ordinal,
        )?;
        if candidate.evidence.attempts_exhausted {
            return Err(format!(
                "the {ordinal} exhausted the candidate before all configured attempts ran. \
                 Last serial output:\n{}",
                tail(&candidate.console, 80)
            ));
        }
        check_persistent_volume(&btrfs, &volume)?;
    }

    let rollback_tokens =
        format!("{AUTOTEST_CMDLINE_TOKEN} {wait_token} {PERSIST_READ_CMDLINE_TOKEN}");
    let automatic_rollback = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &rollback_tokens,
        "automatic rollback",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &automatic_rollback,
        PersistencePhase::Read,
        IdentityPhase::Reused,
        "automatic rollback",
        SelectionExpectation::AttemptsExhausted,
    )?;
    require_same_identity(
        &failure_install,
        &automatic_rollback,
        "failure-sequence install",
        "automatic rollback",
    )?;
    require_selected_deployment(
        &automatic_rollback,
        td_boot_protocol::SELECTED_PREVIOUS_MARKER,
        &failure_fixture.initial_id,
        "automatic rollback boot",
    )?;
    require_action_marker(
        &automatic_rollback,
        automatic_rollback.evidence.attempts_exhausted,
        td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER,
        "automatic rollback",
    )?;
    check_persistent_volume(&btrfs, &volume)?;

    let stable_rollback = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &rollback_tokens,
        "persisted automatic rollback",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &stable_rollback,
        PersistencePhase::Read,
        IdentityPhase::Reused,
        "persisted automatic rollback",
        SelectionExpectation::Current,
    )?;
    require_selected_deployment(
        &stable_rollback,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &failure_fixture.initial_id,
        "persisted automatic rollback boot",
    )?;
    require_same_identity(
        &failure_install,
        &stable_rollback,
        "failure-sequence install",
        "persisted automatic rollback",
    )?;
    if stable_rollback.evidence.attempt_consumed
        || stable_rollback.evidence.attempts_exhausted
        || stable_rollback.evidence.bookkeeping_unavailable
    {
        return Err(format!(
            "the automatic rollback selector rewrite did not persist as attempt-free current. \
             Last serial output:\n{}",
            tail(&stable_rollback.console, 80)
        ));
    }
    check_persistent_volume(&btrfs, &volume)?;

    let fallback_fixture = create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        VolumeLayout::CorruptCurrent,
        true,
        &identity,
        Some(&seccomp_probe),
        VolumePurpose::Fixture,
        None,
        None,
        Some(&mut release_delivery),
    )?;
    if fallback_fixture.initial_id != failure_fixture.initial_id
        || fallback_fixture.alternate_id == fallback_fixture.initial_id
    {
        return Err("corrupt-current fixture ids do not identify current and previous".to_string());
    }
    let fallback_tokens = format!("{AUTOTEST_CMDLINE_TOKEN} {wait_token}");
    let fallback = boot_system_once(
        &machine,
        &bzimage,
        &init_cpio,
        &volume,
        &fallback_tokens,
        "corrupt-current fallback",
        runner.scratch_dir(),
        false,
    )?;
    validate_system_boot(
        runner.admission,
        "simpledrm",
        &fallback,
        PersistencePhase::None,
        IdentityPhase::Fresh,
        "corrupt-current fallback",
        SelectionExpectation::PreviousFallback,
    )?;
    require_selected_deployment(
        &fallback,
        td_boot_protocol::SELECTED_PREVIOUS_MARKER,
        &fallback_fixture.initial_id,
        "corrupt-current fallback boot",
    )?;
    check_persistent_volume(&btrfs, &volume)?;

    println!(
        "PASS: system-x86-64 transactionally installed and booted a new content-addressed \
         deployment ({SYSTEM_DEPLOY_INSTALL_MARKER}), rolled that deployment back to the one \
         running and reinstalled it ({SYSTEM_DEPLOY_ROLLBACK_MARKER}), acknowledged a healthy \
         pending candidate and proved its durable attempt state stayed cleared, consumed {} unacknowledged boot \
         attempts in a fresh fixture ({}) and automatically restored the retained successful \
         deployment ({}), \
         preserved exact /var state across the reused-volume boots \
         ({SYSTEM_PERSIST_WRITE_MARKER} -> {SYSTEM_PERSIST_READ_MARKER}), marked healthy boots \
         successful ({SYSTEM_BOOT_SUCCESS_MARKER}), and rejected a corrupted current payload \
         in favor of verified previous \
         ({} -> {}). Each freshly created @var minted this machine's identity exactly once \
         ({TD_FIRSTBOOT_NEW_MARKER}) and every reboot of it found that identity intact with the \
         SAME SSH host-key fingerprint ({TD_FIRSTBOOT_STABLE_MARKER}), while a recreated @var \
         minted a DIFFERENT one — so the identity is per machine, not per image. Every full boot \
         kept root and /etc immutable \
         ({SYSTEM_ROOT_RO_MARKER}, {SYSTEM_ETC_RO_MARKER}) while the reviewed per-file /etc \
         symlinks still reached that writable state ({SYSTEM_ETC_MUTABLE_MARKER}), left \
         the login directory valid ({SYSTEM_LOGIN_DIRECTORY_MARKER}), mounted \
         target-owned writable @var \
         ({SYSTEM_STATE_WRITABLE_MARKER}, {SYSTEM_STATE_OWNER_MARKER}), ran uutils \
         ({UUTILS_RUNTIME_MARKER}), ripgrep+fd ({RIPGREP_FD_RUNTIME_MARKER}), Git plus its \
         installed CA bundle ({GIT_RUNTIME_MARKER}), td-ssh through the restricted tester \
         path ({SSHD_MARKER}) while root's field read `!`, the daemon refused the \
         preseeded root key ({ROOT_SSH_REFUSED_MARKER}) and a live pre-auth worker read \
         as jailed ({SSHD_JAIL_MARKER}) on a root with no /bin/su \
         ({SU_ABSENT_MARKER}), td-util \
         ({TD_UTIL_RUNTIME_MARKER}), td-txt's grep+sed answering correctly over the live \
         /proc ({TD_TXT_RUNTIME_MARKER}), the td-init boot glue ({TD_INIT_RUNTIME_MARKER}) and a \
         td-login credential switch the switched process read back and confirmed \
         ({TD_LOGIN_RUNTIME_MARKER}), answered an unprivileged client's EXTERNAL handshake on \
         the session bus started by its own unit ({TD_BUSD_RUNTIME_MARKER}), routed an \
         unprivileged Settings client through the activated portal and byte-checked its \
         version and immutable policy ({TD_PORTAL_RUNTIME_MARKER}), then pre-subscribed to a \
         caller-derived handle and received both its Background method reply and directed \
         policy-denial Request.Response ({TD_PORTAL_REQUEST_RUNTIME_MARKER}), then proved the \
         discovery and direct calls report ScreenCast, RemoteDesktop, Camera, Secret, and \
         Print absent with exact errors ({TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER}), \
         confirmed on the RUNNING kernel that the namespaces, \
         seccomp filtering, inotify and cgroup pids controller a jail needs are all there \
         ({TD_SANDBOX_KERNEL_MARKER}), exercised td-jail's unprivileged namespace transition \
         on that target kernel, removed every capability, installed and read back its filter, \
         naturally reaped filtered descendants as PID 1, and exercised bounded TERM/KILL \
         survivor cleanup ({TD_JAIL_TRANSITION_MARKER}); a \
         non-shipped target probe exercised its errno and kill actions \
         ({TD_JAIL_SECCOMP_PROBE_MARKER}), and a SIGKILL of a live stage 1 reaped \
         that instance's PID 1 and a descendant it never spawned \
         ({TD_JAIL_KILL_REAPS_MARKER}) and the detached production watcher removed \
         that instance's populated application cgroup, then assigned the single-user \
         graphical seat and brought \
         the software Wayland socket up on the native KMS device ({TD_WAYLAND_RUNTIME_MARKER}), \
         read an absolute position and its span off the virtio tablet \
         ({TD_POINTER_ABSOLUTE_MARKER}), \
         presented the td-native wl_shm TERMINAL and received its first frame callback \
         ({TD_TERM_RUNTIME_MARKER}), \
         launched Firefox through td-jail and painted its first matching XDG frame \
         ({TD_FIREFOX_BOOT_MARKER}), armed content and chrome input observers \
         ({TD_FIREFOX_INPUT_ARMED_MARKER}), drove one tablet position, waited for Firefox's \
         compositor-observed cursor ({TD_APPLICATION_CURSOR_PREFIX}), drove a second position, \
         and waited for Firefox to observe real motion plus document/input focus \
         ({TD_FIREFOX_INPUT_FOCUSED_MARKER}) before physically clicking that input and driving \
         keyboard input, wheel scrolling and \
         a native context menu into the jailed browser \
         ({TD_FIREFOX_INPUT_MENU_MARKER}), and dismissed the menu with an outside click \
         ({TD_FIREFOX_INPUT_MARKER}), waited for td-term's keyboard-focus acknowledgement \
         ({TD_TERM_CLIPBOARD_FOCUS_PREFIX}), then physically typed and visibly settled an exact \
         seven-byte terminal word ({TD_TERM_CLIPBOARD_TARGET_PREFIX}), selected its visibly \
         settled cells ({TD_TERM_CLIPBOARD_SELECTION_MARKER}), published it through Wayland \
         core selection ({TD_TERM_CLIPBOARD_MARKER}), and pasted it into Firefox's URL bar \
         ({TD_FIREFOX_CLIPBOARD_MARKER}), focused the authenticated HTTPS download link \
         ({TD_FIREFOX_DOWNLOAD_ARMED_MARKER}), activated it through the emulated keyboard, \
         and validated the exact file outside the jail ({TD_FIREFOX_DOWNLOAD_MARKER}), \
         then armed Firefox document refocus for its native Open File command \
         ({TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER}), used one trusted physical click \
         to focus the document ({TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER}), closed a fresh \
         read-only focus probe ({TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER}), and opened \
         Firefox's native picker with physical Control+O, \
         matched the portal's announced frame to its centred scanout pixels \
         ({TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX}), physically selected the download, and \
         validated its exact name, size and bytes in Firefox ({TD_FIREFOX_FILE_CHOOSER_MARKER}), \
         then held one Marionette session for five minutes across 31 exact HTTPS \
         navigations while the Firefox process, D-Bus connections, and Wayland connection \
         remained unchanged ({TD_FIREFOX_SOAK_MARKER}), \
         repeated that full physical workload in a dedicated audit boot and accepted only \
         denials the compiled outer filter makes ({TD_FIREFOX_SECCOMP_AUDIT_MARKER}), \
         and unmounted state \
         before exit ({SYSTEM_SHUTDOWN_MARKER})",
        td_boot_protocol::DEFAULT_BOOT_ATTEMPTS,
        td_boot_protocol::ATTEMPT_CONSUMED_MARKER,
        td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER,
        td_boot_protocol::CURRENT_REJECTED_MARKER,
        td_boot_protocol::SELECTED_PREVIOUS_MARKER
    );
    Ok(())
}

fn firefox_input_boot_tokens(prefix: &str) -> String {
    format!("{prefix} {FIREFOX_INPUT_CMDLINE_TOKEN}")
}

fn firefox_audit_boot_tokens(prefix: &str) -> String {
    format!(
        "{} {FIREFOX_AUDIT_CMDLINE_TOKEN} {KERNEL_AUDIT_CMDLINE_TOKEN} \
         {FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN} \
         {FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN}",
        firefox_input_boot_tokens(prefix)
    )
}

/// The Firefox oracles a system boot's tokens ask for: physical input, with
/// where its volume keys start, and the WAV capture. The audio-authority
/// input boot is the install boot, on a fresh volume, so its keys start at
/// unity; the audit boot repeats that input on the same volume later, so its
/// keys start where the install boot's left the level td-audio kept.
fn firefox_boot_oracles(tokens: &str) -> (Option<VolumeFrom>, bool) {
    let physical_input = tokens
        .split_ascii_whitespace()
        .any(|token| token == FIREFOX_INPUT_CMDLINE_TOKEN);
    let audit = tokens
        .split_ascii_whitespace()
        .any(|token| token == FIREFOX_AUDIT_CMDLINE_TOKEN);
    let volume_from = match (physical_input, audit) {
        (false, _) => None,
        (true, false) => Some(VolumeFrom::Unity),
        (true, true) => Some(VolumeFrom::Kept),
    };
    (volume_from, physical_input && !audit)
}

/// The description of the live medium's boot entry.
const LIVE_ENTRY: &str = "td live medium";

/// What a firmware-booted medium's kernel is given beyond its built-in
/// command line: audit off, as every non-audit oracle has it, and `extra`.
fn firmware_options(extra: &str) -> String {
    if extra
        .split_ascii_whitespace()
        .any(|token| token == KERNEL_AUDIT_CMDLINE_TOKEN)
    {
        extra.to_string()
    } else if extra.is_empty() {
        KERNEL_AUDIT_OFF_CMDLINE_TOKEN.to_string()
    } else {
        format!("{KERNEL_AUDIT_OFF_CMDLINE_TOKEN} {extra}")
    }
}

fn kernel_append(extra: &str) -> String {
    let audit_enabled = extra
        .split_ascii_whitespace()
        .any(|token| token == KERNEL_AUDIT_CMDLINE_TOKEN);
    let base = "console=ttyS0 panic=-1 rdinit=/init";
    match (audit_enabled, extra.is_empty()) {
        (true, false) => format!("{base} {extra}"),
        (true, true) => base.to_string(),
        (false, false) => format!("{base} {KERNEL_AUDIT_OFF_CMDLINE_TOKEN} {extra}"),
        (false, true) => format!("{base} {KERNEL_AUDIT_OFF_CMDLINE_TOKEN}"),
    }
}

struct SystemMachine<'a> {
    runner: &'a RecipeCheckRunner<'a>,
    vmm: &'a Path,
    mkfs: &'a Path,
}

impl SystemMachine<'_> {
    fn boot(
        &self,
        source: BootSource<'_>,
        plan: BootPlan<'_>,
        scratch: &Path,
    ) -> Result<BootResult, String> {
        let admission = self.runner.admission;
        if !feed::serves(true, plan.extra_append) {
            return native_live::boot(admission, self.vmm, source, plan, boot_timeout(), None);
        }
        let root = release_delivery::fixture_temp::TempDir::new_in(scratch, "system-feed")
            .map_err(|e| native_console::error(admission, "create system feed fixture", e))?;
        let (_peer, link) = feed::native::start(self.runner, self.vmm, self.mkfs, root.path())?;
        let tokens = feed::append(plan.extra_append, feed::native::ENDPOINT);
        native_live::boot(
            admission,
            self.vmm,
            source,
            BootPlan {
                extra_append: &tokens,
                ..plan
            },
            boot_timeout(),
            Some(link),
        )
    }
}

fn boot_system_once(
    machine: &SystemMachine,
    bzimage: &Path,
    init_cpio: &Path,
    volume: &Path,
    tokens: &str,
    label: &str,
    scratch: &Path,
    reordered: bool,
) -> Result<BootResult, String> {
    let (physical_input, capture_firefox_audio) = firefox_boot_oracles(tokens);
    let source = if reordered {
        BootSource::DirectReordered {
            kernel: bzimage,
            initramfs: init_cpio,
        }
    } else {
        BootSource::Direct {
            kernel: bzimage,
            initramfs: init_cpio,
        }
    };
    let result = machine.boot(
        source,
        BootPlan {
            disk: Some(BootDisk::new(volume, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: GREETER_MARKER,
            kill_on_marker: false,
            extra_append: tokens,
            user_net: false,
            audio: true,
            physical_input,
            capture_firefox_audio,
            audio_switch: None,
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        },
        scratch,
    )?;
    println!(
        "   [native-boot-system] {label} elapsed: {:.2}s",
        result.elapsed.as_secs_f64()
    );
    Ok(result)
}

fn boot_failed_target_once(
    machine: &SystemMachine,
    bzimage: &Path,
    init_cpio: &Path,
    volume: &Path,
    tokens: &str,
    label: &str,
    scratch: &Path,
) -> Result<BootResult, String> {
    let result = machine.boot(
        BootSource::Direct {
            kernel: bzimage,
            initramfs: init_cpio,
        },
        BootPlan {
            disk: Some(BootDisk::new(volume, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: SYSTEM_SHUTDOWN_MARKER,
            kill_on_marker: false,
            extra_append: tokens,
            user_net: false,
            audio: true,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        },
        scratch,
    )?;
    println!(
        "   [native-boot-system] {label} failed-target reboot elapsed: {:.2}s",
        result.elapsed.as_secs_f64()
    );
    Ok(result)
}

fn validate_failed_target_boot(result: &BootResult, ordinal: &str) -> Result<(), String> {
    if !result.evidence.shutdown
        || result.evidence.greeter
        || result.evidence.uutils_runtime
        || result.evidence.ripgrep_fd_runtime
        || result.evidence.git_runtime
        || result.evidence.sshd
        || result.evidence.boot_success
    {
        return Err(format!(
            "the {ordinal} did not prove a pre-target failure: shutdown must complete while \
             greeter, runtime-health, and success markers remain absent. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    validate_primary_selection(result, ordinal)?;
    if !result.evidence.root_read_only
        || !result.evidence.etc_read_only
        || !result.evidence.state_writable
        || !result.evidence.state_owner
        || !result.evidence.persist_read
    {
        return Err(format!(
            "the {ordinal} failed before the greeter but did not preserve the root, state, and \
             persistence preconditions. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if result.evidence.kernel_panic || !result.exited_clean {
        return Err(format!(
            "the {ordinal} did not reboot cleanly after the injected pre-target failure — {}. \
             Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

fn validate_firefox_input(
    admission: &Alloc,
    result: &BootResult,
    expect_audio_capture: bool,
) -> Result<(), String> {
    for (seen, marker, description) in [
        (
            result.evidence.td_terminal_authority_armed,
            TD_TERMINAL_AUTHORITY_ARMED_MARKER,
            "the terminal authority diagnostic did not arm for physical input",
        ),
        (
            result.evidence.td_terminal_authority_ready,
            TD_TERMINAL_AUTHORITY_READY_MARKER,
            "physical Super+T did not produce a focused terminal with a ready PTY",
        ),
        (
            result.evidence.td_terminal_authority,
            TD_TERMINAL_AUTHORITY_MARKER,
            "physical Super+T did not launch and close a real terminal through the root authority",
        ),
        (
            result.evidence.td_firefox_input_armed,
            TD_FIREFOX_INPUT_ARMED_MARKER,
            "Firefox did not arm its content and chrome listeners",
        ),
        (
            result.evidence.td_firefox_input_focused,
            TD_FIREFOX_INPUT_FOCUSED_MARKER,
            "Firefox did not acknowledge pointer-established keyboard focus before typing",
        ),
        (
            result.evidence.td_firefox_input_menu,
            TD_FIREFOX_INPUT_MENU_MARKER,
            "physical pointer, keyboard, wheel, and context-menu input did not reach Firefox",
        ),
        (
            result.evidence.td_application_cursor,
            TD_APPLICATION_CURSOR_PREFIX,
            "Firefox did not present a bounded client-owned cursor image",
        ),
        (
            result.evidence.td_firefox_input,
            TD_FIREFOX_INPUT_MARKER,
            "the outside click did not dismiss Firefox's native context menu",
        ),
        (
            result.evidence.td_term_clipboard_focus.is_some(),
            TD_TERM_CLIPBOARD_FOCUS_PREFIX,
            "td-term did not acknowledge keyboard focus before physical typing",
        ),
        (
            result.evidence.td_term_clipboard_target.is_some(),
            TD_TERM_CLIPBOARD_TARGET_PREFIX,
            "td-term did not render the physically typed clipboard target",
        ),
        (
            result.evidence.td_term_clipboard_selection,
            TD_TERM_CLIPBOARD_SELECTION_MARKER,
            "td-term did not visibly settle the exact seven-byte selection",
        ),
        (
            result.evidence.td_term_clipboard,
            TD_TERM_CLIPBOARD_MARKER,
            "td-term did not own the exact seven-byte prompt selection",
        ),
        (
            result.evidence.td_firefox_clipboard_refocus_armed,
            TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER,
            "Firefox did not arm the post-terminal refocus listener",
        ),
        (
            result.evidence.td_firefox_clipboard_window_armed,
            TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER,
            "Firefox did not regain active-window focus before Control+L",
        ),
        (
            result.evidence.td_firefox_clipboard_armed,
            TD_FIREFOX_CLIPBOARD_ARMED_MARKER,
            "Firefox did not focus its URL bar before the physical paste",
        ),
        (
            result.evidence.td_firefox_clipboard,
            TD_FIREFOX_CLIPBOARD_MARKER,
            "Firefox did not receive the terminal selection in its URL bar",
        ),
        (
            result.evidence.td_term_clipboard_sent,
            TD_TERM_CLIPBOARD_SENT_MARKER,
            "td-term did not write the exact selection to Firefox's transfer endpoint",
        ),
        (
            result.evidence.td_firefox_download_armed,
            TD_FIREFOX_DOWNLOAD_ARMED_MARKER,
            "Firefox did not focus the authenticated HTTPS download link",
        ),
        (
            result.evidence.td_firefox_download,
            TD_FIREFOX_DOWNLOAD_MARKER,
            "Firefox did not write the exact download through its writable grant",
        ),
        (
            result.evidence.td_firefox_file_chooser_refocus_armed,
            TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER,
            "Firefox did not arm physical document refocus before native Open File",
        ),
        (
            result.evidence.td_firefox_file_chooser_armed,
            TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER,
            "Firefox did not validate physical focus before portal activation",
        ),
        (
            result.evidence.td_firefox_file_chooser_focused,
            TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER,
            "Firefox did not prove trusted browser focus before native Open File",
        ),
        (
            result.evidence.td_firefox_file_chooser_presented.is_some(),
            TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX,
            "td-portal did not present Firefox's FileChooser through the private manager",
        ),
        (
            result.evidence.td_firefox_file_chooser_pixels,
            "centred FileChooser pixel proof",
            "the captured display did not contain the centred chooser palette and selection",
        ),
        (
            result.evidence.td_firefox_file_chooser,
            TD_FIREFOX_FILE_CHOOSER_MARKER,
            "Firefox did not receive the exact selected file and its authenticated bytes",
        ),
        (
            result.evidence.td_firefox_soak,
            TD_FIREFOX_SOAK_MARKER,
            "Firefox did not survive the five-minute HTTPS continuity soak",
        ),
    ] {
        if !seen {
            return Err(format!(
                "{description}; missing console evidence {marker:?}. Last serial output:\n{}",
                tail(&result.console, 80)
            ));
        }
    }
    firefox_audio_outcome(
        admission,
        &result.firefox_audio,
        expect_audio_capture,
        &result.console,
    )
}

/// The WAV oracle's verdict as the input boot needs it: verified, and at the
/// level the volume keys left, exactly when it was requested.
fn firefox_audio_outcome(
    admission: &Alloc,
    audio: &FirefoxAudioCapture,
    expect_audio_capture: bool,
    console: &str,
) -> Result<(), String> {
    match (audio, expect_audio_capture) {
        (FirefoxAudioCapture::Verified(audio), true) => {
            println!(
                "   [firefox-audio] {FIREFOX_AUDIO_RATE} Hz stereo, {} ms active, peak {}, fitted {:.2} Hz, zero-crossing {:.2}/{:.2} Hz, AC RMS {:.1}/{:.1}, mean window correlations {:.4}/{:.4}, transient windows {}/{} in {}/{} runs",
                audio.active_ms,
                audio.peak,
                audio.fitted_hz,
                audio.left_crossing_hz,
                audio.right_crossing_hz,
                audio.left_ac_rms,
                audio.right_ac_rms,
                audio.left_correlation,
                audio.right_correlation,
                audio.left_transient_windows,
                audio.right_transient_windows,
                audio.left_transient_runs,
                audio.right_transient_runs
            );
            // Printed first, so a level that fails keeps the other measurements.
            firefox_audio_keyed_level(admission, audio.left_ac_rms, audio.right_ac_rms)?;
        }
        (FirefoxAudioCapture::Invalid(error), _) => {
            return Err(format!(
                "Firefox completed its trusted WebAudio stimulus but the QEMU WAV oracle failed: \
                 {error}. Last serial output:\n{}",
                tail(console, 80)
            ));
        }
        (FirefoxAudioCapture::NotRequested, true) => {
            return Err(
                "the Firefox physical-input boot did not request its QEMU WAV capture".to_string(),
            );
        }
        (FirefoxAudioCapture::NotRequested, false) => {}
        (FirefoxAudioCapture::Verified(_), false) => {
            return Err(
                "the Firefox audit boot unexpectedly requested the HDA WAV oracle".to_string(),
            );
        }
    }
    Ok(())
}

fn validate_firefox_seccomp_audit(result: &BootResult, expected: bool) -> Result<(), String> {
    if result.evidence.td_firefox_seccomp_audit == expected {
        return Ok(());
    }
    let description = if expected {
        "Firefox outer seccomp denials did not match the compiled filter"
    } else {
        "the HDA-authoritative Firefox boot unexpectedly enabled seccomp audit"
    };
    Err(format!(
        "{description}; console evidence {:?} had unexpected presence. \
         Last serial output:\n{}",
        TD_FIREFOX_SECCOMP_AUDIT_MARKER,
        tail(&result.console, 80)
    ))
}

/// The PDF open evidence, in the boot that asked for it: the card was up and
/// ready for the host's key, and the document then reached td-pdf-view.
fn require_pdf_opened(admission: &Alloc, result: &BootResult) -> Result<(), String> {
    if result.evidence.td_pdf_card_ready && result.evidence.td_pdf_opened {
        return Ok(());
    }
    let said = |seen| if seen { "seen" } else { "absent" };
    // Refused, the complaint is empty, which still fails the boot.
    Err(td_engine::allocation::format_in(
        admission,
        format_args!(
            "the PDF open evidence was incomplete: card marker \
             {TD_PDF_CARD_READY_MARKER:?} {}, opened marker {TD_PDF_OPENED_MARKER:?} \
             {}. Without the first, the portal did not raise the open-with card \
             offering td-pdf-view first, or the compositor's report never said it \
             settled. Without the second, the key the host pressed did not pick it, \
             the portal did not copy the file into td-pdf-view's handoff view or call \
             its intake, td-pdf-view's window never showed the document, td-open was \
             not answered 0, or the portal's log did not record it opened for pdf; \
             pdf-open-evidence's own line says which. Last serial output:\n{}",
            said(result.evidence.td_pdf_card_ready),
            said(result.evidence.td_pdf_opened),
            ConsoleLines(last_lines(&result.console, 80))
        ),
    )
    .unwrap_or_default())
}

fn require_action_marker(
    result: &BootResult,
    seen: bool,
    marker: &str,
    action: &str,
) -> Result<(), String> {
    if seen {
        Ok(())
    } else {
        Err(format!(
            "the {action} boot reached userspace but did not emit {marker:?}; the verified \
             deployment transaction did not complete. Last serial output:\n{}",
            tail(&result.console, 80)
        ))
    }
}

enum PersistencePhase {
    None,
    Write,
    Read,
}

enum SelectionExpectation {
    Current,
    PreviousFallback,
    AttemptsExhausted,
}

/// What this boot's `@var` subvolume already holds, which decides whether
/// td-firstboot must MINT this machine's identity or must find it already there.
/// Stated per call site rather than derived from `PersistencePhase`, because that
/// phase describes which persistence markers the kernel cmdline asked for and says
/// nothing about whether the volume was just recreated.
enum IdentityPhase {
    /// A freshly created `@var`: a new machine, so identity is minted here.
    Fresh,
    /// The same `@var` a previous boot in this run already provisioned.
    Reused,
}

fn validate_system_boot(
    admission: &Alloc,
    expected_driver: &str,
    result: &BootResult,
    persistence: PersistencePhase,
    identity: IdentityPhase,
    ordinal: &str,
    selection: SelectionExpectation,
) -> Result<(), String> {
    if !result.evidence.target {
        return Err(format!(
            "the {ordinal} persistent boot did not reach the greeter {GREETER_MARKER:?} on ttyS0 — {} \
             (selection, kexec, Btrfs, loop setup, EROFS, switch_root, or login failed). \
             Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    match selection {
        SelectionExpectation::Current => {
            validate_primary_selection(result, &format!("{ordinal} persistent boot"))?
        }
        SelectionExpectation::PreviousFallback => {
            validate_fallback_selection(result, &format!("{ordinal} persistent boot"))?
        }
        SelectionExpectation::AttemptsExhausted => {
            validate_exhausted_selection(result, &format!("{ordinal} persistent boot"))?
        }
    }
    if !result.evidence.root_read_only {
        return Err(format!(
            "the greeter was reached but /etc/rootcheck did not confirm a READ-ONLY erofs root \
             ({SYSTEM_ROOT_RO_MARKER:?} absent from /proc/mounts) — `/` is not a read-only erofs mount \
             after switch_root. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.etc_read_only {
        return Err(format!(
            "the greeter was reached but /etc/rootcheck did not confirm immutable deployment config \
             ({SYSTEM_ETC_RO_MARKER:?} absent) — root could write below /etc or the check did not run. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    // The other half of the /etc contract. `SYSTEM_ETC_RO_MARKER` above says /etc
    // rejects writes; this says the handful of per-machine files reach writable state
    // anyway, through the reviewed per-file symlinks. Both, on the same boot, are what
    // "immutable /etc with per-machine identity" means — and it is checked on a
    // BOOTED machine because a staged tree cannot show that a read through a dangling
    // build-time symlink resolves once /var is mounted and provisioned.
    if !result.evidence.etc_mutable {
        return Err(format!(
            "the {ordinal} boot reached the greeter but /etc/rootcheck did not confirm the \
             mutable-/etc contract ({SYSTEM_ETC_MUTABLE_MARKER:?} absent) — a reviewed \
             MUTABLE_ETC symlink points somewhere other than the image recorded, a persistent \
             one did not resolve (so td-firstboot did not provision it), /etc/machine-id is not \
             32 hex digits through its symlink, or the unprivileged login user could not \
             start its checked session, could read the SSH host PRIVATE key, or could not \
             read its .pub. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    // TOKEN-LOGIN.md, "The login record": stage-1 init's firstboot step left
    // the directory every login-state reader requires. Its own marker, not
    // boot health: a damaged directory boots healthy, and only an oracle
    // that expects one may accept its absence.
    if !result.evidence.login_directory {
        return Err(format!(
            "the {ordinal} boot reached the greeter but /etc/rootcheck did not report \
             /var/lib/td/login as the root:root mode-0700 directory the login state \
             requires ({SYSTEM_LOGIN_DIRECTORY_MARKER:?} absent) — stage-1 init's \
             `td-firstboot ensure-login-directory` did not create it, or refused what it \
             found. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.principals_enrolled {
        return Err(format!(
            "the {ordinal} boot did not reserve deployment identities ({TD_PRINCIPALS_MARKER} absent). Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.compositor_devices_private {
        return Err(format!("the {ordinal} boot did not deny human device access ({TD_COMPOSITOR_DEVICES_PRIVATE_MARKER} absent). Last serial output:\n{}", tail(&result.console, 80)));
    }
    // td-firstboot's own report. A fresh @var must be provisioned exactly once, and
    // every later boot must find that identity intact: the marker that appears says
    // which happened, and the marker that does NOT is the load-bearing half —
    // `TD_FIRSTBOOT_NEW_MARKER` on a reused volume means the machine silently became
    // a DIFFERENT machine, which is the failure this whole mechanism exists to
    // prevent and which nothing else in the boot would notice.
    let (wanted, unwanted, why) = match identity {
        IdentityPhase::Fresh => (
            (TD_FIRSTBOOT_NEW_MARKER, result.evidence.firstboot_new),
            (TD_FIRSTBOOT_STABLE_MARKER, result.evidence.firstboot_stable),
            "this @var was just created, so td-firstboot must mint the identity here",
        ),
        IdentityPhase::Reused => (
            (TD_FIRSTBOOT_STABLE_MARKER, result.evidence.firstboot_stable),
            (TD_FIRSTBOOT_NEW_MARKER, result.evidence.firstboot_new),
            "this @var was already provisioned by an earlier boot in this run, so the \
             identity must survive unchanged",
        ),
    };
    if !wanted.1 {
        return Err(format!(
            "the {ordinal} boot did not emit {:?} — {why}. Either /bin/td-firstboot did not run \
             at sysinit, or it refused (the console carries its diagnostic: a volatile or \
             read-only state filesystem, a malformed machine-id it will not replace, or a \
             `/bin/ssh-keygen` generation/fingerprint operation that failed). Last serial \
             output:\n{}",
            wanted.0,
            tail(&result.console, 80)
        ));
    }
    if unwanted.1 {
        return Err(format!(
            "the {ordinal} boot emitted {:?}, but {why}. Last serial output:\n{}",
            unwanted.0,
            tail(&result.console, 80)
        ));
    }
    if result.evidence.host_key.is_none() {
        return Err(format!(
            "the {ordinal} boot provisioned an identity but printed no \
             {TD_FIRSTBOOT_HOST_KEY_PREFIX:?} fingerprint line, so there is nothing to compare \
             across reboots. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    // The shipped system deliberately autologins an unprivileged user; keep that
    // target-ownership guarantee part of the distribution oracle.
    if !result.evidence.state_owner {
        return Err(format!(
            "the greeter was reached but the unprivileged ownership check failed \
             ({SYSTEM_STATE_OWNER_MARKER:?} absent) — the login user could not start its \
             checked session, could write /var or /var/root, or could not write and clean \
             its own home. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.state_writable {
        return Err(format!(
            "the greeter was reached but /etc/rootcheck did not confirm writable state \
             ({SYSTEM_STATE_WRITABLE_MARKER:?} absent) — /var is not Btrfs, /run or /tmp is not tmpfs, \
             /run/td-volume is not read-only Btrfs, a state path rejected its write probe, \
             /home, /root, or /var/run has the wrong target, home ownership setup failed, or \
             failed-target parking could not be prepared. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    // Health runs the refusal leg before its probe loop and fails there, so a
    // refusal that did not hold leaves every loop marker absent too.
    require_root_refusal(result, ordinal)?;
    if !result.evidence.uutils_runtime {
        return Err(format!(
            "the greeter was reached and root checks passed, but the uutils runtime marker \
             ({UUTILS_RUNTIME_MARKER:?}) was absent — a named unprivileged uutils probe failed \
             its exact output, exit-status, environment, or hard-link mutation contract, or the \
             dynamically-linked coreutils runtime closure (ELF interp, glibc, libgcc_s) does not \
             resolve on the erofs root. Static shape checks cannot see that runtime DT_NEEDED \
             failure. The guest console names the failed applet. Each health leg emits its own \
             marker, so this absence localizes to uutils. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.ripgrep_fd_runtime {
        return Err(format!(
            "the greeter was reached and uutils ran, but the ripgrep/fd runtime marker \
             ({RIPGREP_FD_RUNTIME_MARKER:?}) was absent — the unprivileged health leg did not \
             get the exact configured hostname match from `/bin/rg` and the exact \
             `/etc/hostname` path from `/bin/fd`. The console names the command and unexpected \
             result; either its /bin symlink is wrong or its dynamically linked runtime closure \
             does not resolve on the EROFS root. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.git_runtime {
        return Err(format!(
            "the greeter was reached and core search tools ran, but the Git runtime marker \
             ({GIT_RUNTIME_MARKER:?}) was absent — the unprivileged health leg could not \
             initialize a bare repository, clone through upload-pack, commit and push through \
             receive-pack, clone it again, verify its history, run a shell-porcelain usage \
             path, or read a PEM boundary from the installed CA bundle. Verified HTTPS use \
             of that bundle is covered separately by the operator network oracle. Last serial \
             output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.sshd {
        return Err(format!(
            "the greeter was reached and root/userland checks passed, but the td-ssh runtime \
             marker ({SSHD_MARKER:?}) was absent — the installed unprivileged client did not \
             authenticate to the running daemon on loopback with the ephemeral Ed25519 key and \
             execute the expected command under td-ssh's one suite. Either loopback/listener \
             setup regressed, or public-key auth, the jail, the credential switch or a session \
             failed: td-sshd's own log is on the console. Last \
             serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_util_runtime {
        return Err(format!(
            "the greeter was reached and root/userland/sshd checks passed, but the td-util runtime \
             marker ({TD_UTIL_RUNTIME_MARKER:?}) was absent — at least one /bin name the td-util \
             farm serves did not exit 0, so a shipped diagnostics command is broken on the image. \
             The console names the applet (`td-util: /bin/<name> failed`). Either the static \
             multicall does not run on the erofs root, its argv[0] dispatch regressed, or the \
             /proc or /dev/kmsg the applet reads is unavailable there. td-util-test covers ELF \
             shape and dispatch in the build sandbox but skips those legs when it has no /proc. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_txt_runtime {
        return Err(format!(
            "the root/userland/sshd/td-util health checks passed, but the td-txt runtime marker \
             ({TD_TXT_RUNTIME_MARKER:?}) was absent — `/bin/grep` or `/bin/sed` did not give the \
             expected ANSWER on this image. The console names which leg (`td-txt: ...`). This is \
             not merely a broken diagnostics command: /etc/rootcheck decides the root came up \
             read-only with the same `grep -Eq` over /proc/mounts, so a grep that answers wrongly \
             would mark a broken root healthy in silence — which is why the probe asserts a \
             non-match as well as a match. Either the static multicall does not run on the erofs \
             root, its argv[0] dispatch regressed, or it mis-reads a /proc file (they stat as \
             zero-length, so a reader that sized a buffer from st_size sees nothing). The \
             td-txt conformance corpus covers the same invocation shapes host-side. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_init_runtime {
        return Err(format!(
            "the root/userland/sshd/td-util health checks passed, but the td-init runtime marker \
             ({TD_INIT_RUNTIME_MARKER:?}) was absent — at least one /bin name the boot-glue farm \
             serves did not behave. The console names it (`td-init: /bin/<name> ...`). Note what \
             reaching the health target ALREADY proved: td-init ran the inittab as PID 1 and \
             pivoted the root as `switch_root`, since nothing else does either on this image. \
             So this marker is about the REST of the farm — `hostname` reading back what \
             sysinit set, `cttyhack` exec'ing, `init --dry-run` accepting the shipped table, and \
             `reboot`/`poweroff`/`halt`/`switch_root` REFUSING a bogus argument with a diagnostic \
             rather than acting on it. That last class is the one to read carefully: a refusal \
             probe that fails means an irreversible applet ran something it should have rejected. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_login_runtime {
        return Err(format!(
            "the root/userland/sshd/td-util/td-init health checks passed, but the td-login \
             runtime marker ({TD_LOGIN_RUNTIME_MARKER:?}) was absent — `td-login exec-primary` \
             reached the unprivileged login user (every other health leg above runs through \
             it, so it must have), but the switched process, or the one root's `exec-as` \
             started, did not read its own credentials back as the ones the switch asked \
             for. The console names the disagreement (`real/effective/saved/filesystem \
             uid is …, expected …`, or `supplementary groups are …`). Read this one \
             carefully: it is the ONLY check on this image that would notice a credential switch which started a perfectly working \
             session while leaving a residual credential attached — a `setuid(2)` issued \
             before `setgroups(2)` drops the uid and silently keeps root's supplementary \
             groups, and every other marker here still prints. See \
             td-login/THREAT-MODEL.md. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_busd_runtime {
        return Err(format!(
            "the root/userland/sshd/td-util/td-init/td-login health checks passed, but the \
             session-bus marker ({TD_BUSD_RUNTIME_MARKER:?}) was absent — no client completed \
             the `EXTERNAL` handshake against `/run/td-bus/1000/bus`. Read the console line \
             first: it carries the PROBE's own words (`td-busd: the session bus did not \
             answer on …: …`), which is what tells a refused bind from a refused uid from a \
             bus that accepted and then said nothing. \
             The seat is not in doubt, and not because any marker says so — the `seat` unit \
             prints none. The route is that `/etc/bootsuccess` is what printed every marker \
             already checked above, and it runs at all only through \
             `bootsuccess requires=terminal`, `terminal requires=wayland`, \
             `wayland requires=seat`; a seat that failed would have stopped the chain and \
             this validation would have ended at the uutils marker long before here. \
             So this is the broker: `run-session` refused a missing, redirected or wrongly \
             owned/mode runtime directory; `bind` refused the path (a stale socket with a live \
             listener, or a non-socket sitting on it), the process crashed and `restart=` \
             could not keep it up, or the handshake refused the uid the kernel reported for \
             the probe. Note what td-svc does NOT do — a readiness probe that never succeeds \
             marks the unit failed and leaves the PROCESS running, and `restart=` is \
             evaluated when a process exits, so a broker that is up and not serving is never \
             restarted and never re-probed. \
             td-busd-test covers the codec, the handshake and a bind/probe loopback in the \
             build sandbox; what only this can see is that the path the unit names answers, \
             as the login user, in the UID-992 runtime firstboot published. That is a \
             PATH and not a pid: strictly it says a broker is reachable there, not that this \
             unit's process is the one answering — nothing else on this image binds it, which \
             is what makes the marker worth having and is also the assumption to re-check the \
             day something else could. The later portal marker separately proves `Hello` \
             plus directed method-call/reply routing; this marker is only reachability. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_portal_runtime {
        return Err(format!(
            "the session bus answered, but the live Settings portal marker \
             ({TD_PORTAL_CONSOLE_MARKER:?}) was absent — the uid-1000 probe did not complete \
             both org.freedesktop.DBus.Properties.Get(version) and the synchronous \
             org.freedesktop.portal.Settings.ReadAll call through td-busd, or their replies \
             differed from /etc/td-portal-settings. The portal-evidence unit is separate from \
             deployment health, so its failure cannot make /etc/bootsuccess lie about the \
             base system; QEMU nevertheless requires this marker on every validated boot. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_secret_runtime {
        return Err(format!("the unenrolled boot did not refuse the authenticated jailed mail credential request ({TD_SECRET_CONSOLE_MARKER}). Last serial output:\n{}", tail(&result.console, 80)));
    }
    if !result.evidence.td_portal_request_runtime {
        return Err(format!(
            "the synchronous Settings portal proof passed, but the live Request marker \
             ({TD_PORTAL_REQUEST_CONSOLE_MARKER:?}) was absent — the uid-1000 probe did not \
             pre-subscribe to its caller-derived handle, receive that exact object path from \
             Background.RequestBackground, and then receive the directed policy-denial \
             Request.Response with code 2. The denial is intentional: td has no persistent \
             background-service policy. The missing marker instead means handle export, \
             reply ordering, directed signal routing, or exact result decoding failed. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_portal_unavailable_runtime {
        return Err(format!(
            "the live Settings and Request portal proof passed, but the unsupported-interface \
             marker ({TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER:?}) was absent — the uid-1000 \
             client did not receive exact replies from the version-property, GetAll, and direct \
             calls for ScreenCast, RemoteDesktop, Camera, Secret, and Print, or live \
             introspection exposed one. A missing marker can also mean that portal transport or \
             exact result decoding failed. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_sandbox_kernel {
        return Err(format!(
            "the userland health checks passed, but the sandbox-kernel marker \
             ({TD_SANDBOX_KERNEL_MARKER:?}) was absent — the kernel this image BOOTED is \
             missing at least one feature applications/kernel-prerequisite.md pins for the application \
             tier. The console names the symbol and what a jail loses without it \
             (`kernel: … (CONFIG_… off) — …`). Nothing else on the image notices: every \
             the later td-jail transition and filter markers cannot print on a kernel with no \
             user namespaces or seccomp. \
             The producer's resolved config lock should have caught this first, so a \
             failure HERE and not there means the two disagree — an image built against a \
             different kernel, a deployment selected from an older bookkeeping entry, or a \
             `cgroup_disable=`/`user.max_user_namespaces=0` on the command line, which no \
             config guard can see. Read it as a kernel-provenance failure rather than a \
             Kconfig one. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_jail_transition {
        return Err(format!(
            "the running-kernel feature checks passed, but td-jail's target transition marker \
             ({TD_JAIL_TRANSITION_MARKER:?}) was absent — the booted kernel or its runtime \
             policy refused the unprivileged user/mount/PID/UTS/network namespace transition, \
             its exact identity maps, inherited-descriptor closure, the PID-1 re-exec, the \
             exact capability bridge, immutable-root pivot, final zero-capability readback, \
             no-new-privileges/filter installation and readback, or filtered PID-1 orphan \
             reaping. \
             The build-host recipe probe is only a host-policy smoke test; this marker is the \
             authoritative target-kernel result. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    validate_compositor_boot(result, expected_driver)?;
    if !result.evidence.td_jail_seccomp {
        return Err(format!(
            "td-jail completed its transition, but the non-shipped target seccomp probe marker \
             ({TD_JAIL_SECCOMP_PROBE_MARKER:?}) was absent - the booted kernel did not load \
             td-jail's exported filters or return their pinned errno/SIGSYS actions. \
             The Rust interpreter proves the program's bytes and the build-host run is only a \
             host-policy smoke test; this marker is the target-kernel behavior proof. Last \
             serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_jail_kill_reaps {
        return Err(format!(
            "td-jail's transition and filter proofs passed, but the applications/testing.md stage-1 teardown check marker \
             ({TD_JAIL_KILL_REAPS_MARKER:?}) was absent — killing stage 1 did not reap the \
             whole instance or the detached cleanup watcher did not remove its populated \
             application cgroup. What the marker attests is on \
             `td_recipe::shared::TD_JAIL_KILL_REAPS_MARKER`; what its ABSENCE means is one of \
             these: the instance outlived stage 1, so a dead launcher leaves a jailed \
             process running with no supervisor — either PID 1 did not exit, or it exited and \
             the kernel did not tear the namespace down under it. Or both processes exited, \
             but the production watcher did not observe the empty leaf and remove it. Or the \
             probe never got far \
             enough to kill anything, which needs the same transition {TD_JAIL_TRANSITION_MARKER:?} \
             covers, and that marker passing above makes it unlikely. Or stage 1 exited on its \
             own before the SIGKILL landed, which the probe refuses rather than counts, because \
             a stage 1 that was already leaving proves nothing about killing one. The probe's \
             own diagnostic line names the pids it watched and how long it waited. Last serial \
             output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_profiler_attribution {
        return Err(format!(
            "the userland health checks passed, but the continuous-profiler attribution console \
             line ({TD_PROFILER_EVIDENCE_CONSOLE_PREFIX}{TD_PROFILER_ATTRIBUTION_MARKER}) was \
             absent — the root opener could not create \
             per-CPU perf events, the dedicated profiler identity could not publish its \
             bounded capture, the td-svc service name or console framing drifted, or persisted \
             lines.jsonl did not attribute the deterministic {} workload to its function \
             symbol with source-line resolution explicitly unavailable. Last serial \
             output:\n{}",
            td_recipe::td_profiler_contract::ATTRIBUTION_FUNCTION_FRAGMENT,
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.initramfs_freed {
        return Err(format!(
            "the boot carried on, but switch_root never printed {INITRAMFS_FREED_MARKER:?}: the \
             initramfs, device firmware and microcode included, stays in memory until the \
             machine stops. Its console line says why. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_wayland_runtime {
        return Err(format!(
            "the serial boot and userland health checks passed, but the graphical runtime \
             marker ({TD_WAYLAND_RUNTIME_MARKER:?}) was absent — td-seatd did not assign \
             the DRM card and the evdev seat to uid 993, the unprivileged compositor could \
             not paint its first frame through its expected KMS card, or its peer-admitted \
             Wayland socket never began listening. The serial greeter remains the recovery path. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_pointer_absolute {
        return Err(format!(
            "the compositor came up, but no input device reported an absolute position \
             ({TD_POINTER_ABSOLUTE_MARKER:?} was absent) — the guest kernel has no \
             VIRTIO_INPUT driver, this runner's argv no longer carries \
             -device virtio-tablet-pci, the compositor's EVIOCGABS was refused, or its \
             answer was dropped before the reader that maps with it. Those four are what \
             REACHES here: a qemu that cannot attach the device fails at startup, and a \
             seat the compositor cannot open kills it before it announces, so the \
             graphical marker above catches that one. Nothing else notices this: the \
             compositor still runs, the PS/2 mouse still moves a cursor, and it simply \
             cannot be pushed to the right or bottom edge of the screen. This is the ONLY \
             check that a real device answered — the unit gate has no absolute device to \
             ask. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_term_runtime {
        return Err(format!(
            "the compositor became ready, but the TERMINAL marker \
             ({TD_TERM_RUNTIME_MARKER:?}) was absent — registry binding, the XDG \
             configure/ack handshake, wl_shm descriptor transfer, buffer release, the \
             first frame callback, keymap verification, the devpts PTY, or the child \
             shell failed. The machine \
             booted to a compositor with nothing on it. The serial greeter remains the \
             recovery path. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_fetch_ok {
        return Err(format!(
            "the session came up, but the fetch service's marker was absent \
             ({TD_FETCH_BOOT_MARKER:?}) — td-fetchd did not serve its socket under the \
             UI user's runtime directory, or its probe did not get the policy's exact \
             refusal of a loopback URL, so the terminal applications' one network \
             client is not there (applications/updates.md#td-mail-and-td-news). Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_mail_running || !result.evidence.td_news_running {
        return Err(format!(
            "the terminal became ready, but a terminal application's running marker was \
             absent ({TD_MAIL_BOOT_MARKER:?} {}, {TD_NEWS_BOOT_MARKER:?} {}) — the /bin \
             launcher, the static package on its data-only runtime, the fresh-terminal grant, \
             td-firstboot's provisioned configuration, or the program itself failed within \
             the settle window, its td-term window never reported ready, or its stage 2 did \
             not hold its allowlist's name (--probe-application-filter). \
             Last serial output:\n{}",
            if result.evidence.td_mail_running {
                "seen"
            } else {
                "absent"
            },
            if result.evidence.td_news_running {
                "seen"
            } else {
                "absent"
            },
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_web_running || !result.evidence.td_web_link_opened {
        let said = |seen| if seen { "seen" } else { "absent" };
        return Err(format!(
            "td-web's evidence was incomplete: running marker {TD_WEB_BOOT_MARKER:?} {}, \
             link marker {TD_WEB_LINK_MARKER:?} {}. Without the first, its \
             launch as its own account (its workload ledger row, td-firstboot's home \
             and runtime directory for it), \
             its own fetch service's directory, its jail, or the program itself failed \
             within the settle window, its window never reported ready, or its stage 2 \
             did not hold its allowlist's name (--probe-application-filter). Without \
             the second, the portal did not hand td-web the link td-open asked td-web \
             for (td-web took no `org.td.web.*` name, the broker did not place its \
             owner in the web application, or td-web refused the portal's call), \
             td-web's window never showed it, or the portal's log did not record it \
             opened for td-web; web-link-evidence's own line says which. \
             Last serial output:\n{}",
            said(result.evidence.td_web_running),
            said(result.evidence.td_web_link_opened),
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_pdf_running {
        return Err(td_engine::allocation::format_in(
            admission,
            format_args!(
                "td-pdf-view's running marker {TD_PDF_BOOT_MARKER:?} was absent: its \
                 launch as its own account (its workload ledger row, td-firstboot's \
                 home and runtime directory for it), the handoff view root prepares \
                 for it, its jail, or the program itself failed within the settle \
                 window, its waiting window never reported ready, or its stage 2 did \
                 not hold the standard program (--probe-application-filter). \
                 Last serial output:\n{}",
                ConsoleLines(last_lines(&result.console, 80))
            ),
        )
        .unwrap_or_default());
    }
    if !result.evidence.td_applications_placed {
        return Err(format!(
            "the terminal applications ran, but the placement marker was absent \
             ({TD_APPLICATIONS_PLACED_MARKER:?}) — once both had mapped and the view \
             returned, the compositor's report did not show the first workspace \
             active, the first and the applications' workspace occupied and no \
             other, and the shell's window alone on the first, so the tiles the \
             physical-input oracle binds are not where it clicks. Last serial \
             output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.boot_success {
        return Err(format!(
            "the {ordinal} boot did not emit the deployment-success marker \
             {SYSTEM_BOOT_SUCCESS_MARKER:?}. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_software_install {
        return Err(format!(
            "the compositor became ready, but td-software's request-path marker \
             ({TD_SOFTWARE_INSTALL_MARKER:?}) was absent — the control socket's install or \
             status, the compositor's forwarding of private request 24, root's \
             application-cache operation as the runtime account and Firefox's, or td-app's \
             checks against the host's feed failed, the install before it left no current \
             generation, root's runtime-cache status named no current runtime, or Firefox's \
             cache deployed more than its application (td-software/DESIGN.md §6.4). Last \
             serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_firefox {
        return Err(format!(
            "the compositor and terminal became ready, but the Firefox first-window marker \
             ({TD_FIREFOX_BOOT_MARKER:?}) was absent — package/runtime composition, argv[0] \
             registry resolution, canonical spec parsing, the immutable /app and /usr binds, \
             the private runtime and Downloads grant, bus registration, the exact Wayland \
             socket, bounded live cgroup state, or matching XDG frame painting failed. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_grant_request {
        return Err(format!(
            "Firefox painted its first window, but the grant request marker \
             ({TD_GRANT_REQUEST_MARKER:?}) was absent — the human's control-socket grant, the \
             compositor's forwarding of private request 2c, root's grant table writer, the \
             launch's publication of a read-only idmapped view in the account's manifest, or \
             the revoke and its listing failed (td-authd/DESIGN.md, \"Grant requests\"). Last \
             serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_agent_workspace {
        return Err(td_engine::allocation::format_in(admission, format_args!(
            "workspace account oracle ({TD_AGENT_WORKSPACE_MARKER}) is absent: inspect /var/log/svc/agent-workspace-evidence.log and /var/log/svc/workspace-intake.log; last serial output:\n{}",
            ConsoleLines(last_lines(&result.console, 80))
        )).unwrap_or_default());
    }
    if !result.evidence.td_sandbox_account {
        // Refused, the complaint is empty, which still fails the boot.
        return Err(td_engine::allocation::format_in(
            admission,
            format_args!(
                "the {ordinal} boot reached the greeter, but the sandbox account marker \
             ({TD_SANDBOX_ACCOUNT_MARKER:?}) was absent — td-sandbox's create, share, network, \
             adopt or delete through root's workspace intake, the commands run as the \
             sandbox's own account with its granted directory executable and nothing else of \
             the human's or the network, the idmapped view's owner on disk, the refusal of a \
             create over the held sandbox, the grant rows the delete must revoke, the emptied \
             home, or the seeded default's ~/sandbox failed (td-authd/DESIGN.md, \
             \"Workspace launch intake\"; \
             td-sandbox/DESIGN.md); a failure after the intake answered is in \
             /var/log/svc/workspace-intake.log. Last serial output:\n{}",
                ConsoleLines(last_lines(&result.console, 80))
            ),
        )
        .unwrap_or_default());
    }
    if !result.evidence.td_firefox_content {
        return Err(format!(
            "Firefox painted its first window, but the deterministic HTTPS-content marker \
             ({TD_FIREFOX_CONTENT_MARKER:?}) was absent — the source-built TLS origin, exact \
             certificate policy, NSS verification, fixed document pixel region, compositor \
             resource high-water validation, or same-jail Firefox content-role process \
             evidence failed. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.td_firefox_support {
        return Err(format!(
            "Firefox painted verified HTTPS content, but the browser support marker \
             ({TD_FIREFOX_SUPPORT_MARKER:?}) was absent — the privileged Firefox \
             snapshot did not prove Wayland, Software WebRender, fallback sandbox \
             level 6, or nested seccomp filters in every required process role. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if let Some((persistence_marker, persistence_seen)) = match persistence {
        PersistencePhase::None => None,
        PersistencePhase::Write => {
            Some((SYSTEM_PERSIST_WRITE_MARKER, result.evidence.persist_write))
        }
        PersistencePhase::Read => Some((SYSTEM_PERSIST_READ_MARKER, result.evidence.persist_read)),
    } {
        if !persistence_seen {
            return Err(format!(
                "the {ordinal} boot reached the greeter but did not emit the persistence marker \
                 {persistence_marker:?}; boot one must write+sync it and later boots must read the \
                 same bytes from the reused @var subvolume. Last serial output:\n{}",
                tail(&result.console, 80)
            ));
        }
    }
    validate_persistent_shutdown(result, &format!("{ordinal} persistent boot"))?;
    // A kernel panic under `panic=-1` reboots and, with `-no-reboot`, exits qemu 0 — the
    // SAME exit code as a clean guest power-off. So `exited_clean` alone cannot tell a
    // genuine "exit powers off" from a panic AFTER the markers were printed (the root
    // checks run at sysinit, before the greeter); scan the console for a panic explicitly
    // so such a boot reds instead of false-passing as a clean shutdown (re #550, subagent
    // review). "Kernel panic" is the leading fragment of the kernel's "Kernel panic - not
    // syncing:" banner.
    if result.evidence.kernel_panic {
        return Err(format!(
            "the markers were printed but the kernel PANICKED rather than powering off cleanly — \
             under `panic=-1` a panic also exits qemu 0, so this would otherwise masquerade as a \
             clean \"exit powers off\". Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.exited_clean {
        return Err(format!(
            "the greeter was reached and the root checks passed, but the VM did not power off cleanly \
             on the autotest `exit` — {} (the `exit`-powers-off path regressed: getty/login did not \
             return 0, or init-mediated reboot did not fire). Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    require_primary_profile(result, "tester")
}

/// An autotest boot's health refuses the root key the disposable volume seeds
/// and finds no `/bin/su`
/// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch). Boot
/// health fails the deployment before either marker if root is admitted or `su` exists.
fn require_root_refusal(result: &BootResult, context: &str) -> Result<(), String> {
    for (present, marker, what) in [
        (
            result.evidence.root_ssh_refused,
            ROOT_SSH_REFUSED_MARKER,
            "root's /etc/passwd password field read exactly `!` and the running daemon refused the \
             seeded loopback root key (exit 255, `Permission denied (publickey)`)",
        ),
        (
            result.evidence.sshd_jail,
            SSHD_JAIL_MARKER,
            "the running daemon's /proc showed a live pre-auth worker under the sshd uid with \
             `Seccomp: 2` and `NoNewPrivs: 1`",
        ),
        (
            result.evidence.su_absent,
            SU_ABSENT_MARKER,
            "a listing of /bin holds sh and no su entry, a dangling link included",
        ),
    ] {
        if !present {
            return Err(format!(
                "the {context} boot did not report {marker:?}: boot health must show that \
                 {what}. Last serial output:\n{}",
                tail(&result.console, 80)
            ));
        }
    }
    Ok(())
}

fn require_primary_profile(result: &BootResult, name: &str) -> Result<(), String> {
    let expected = format!("TD-PRIMARY-PROFILE-READY {name}");
    let names: Vec<_> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| line.starts_with("TD-PRIMARY-PROFILE-READY "))
        .collect();
    if !reports_markers(&names, &[expected.as_str()]) {
        return Err(format!(
            "system did not activate its expected primary account {name}: {names:?}\n{}",
            tail(&result.console, 100)
        ));
    }
    Ok(())
}

/// Require that the running compositor drives the card: its KMS backend set a
/// mode, and its first page flip completed.
fn validate_compositor_boot(result: &BootResult, expected_driver: &str) -> Result<(), String> {
    let Some(report) = result.evidence.td_compositor_kms.as_deref() else {
        return Err(format!(
            "td-compositor's KMS marker ({TD_COMPOSITOR_KMS_MARKER:?}) was absent. The kernel \
             must provide a usable DRM card to td-seatd. The compositor may have fallen \
             back to /dev/fb0, lacked mastership or a driveable mode, or the swap chain's ADDFB2, atomic modeset or \
             read-back failed. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    };
    // The line is the evidence, so the line is what is checked. A card that
    // still enumerates but has stopped offering a driveable mode would print a
    // marker and satisfy anything weaker than this.
    let field = |name: &str| -> &str {
        report
            .split_whitespace()
            .find_map(|entry| entry.strip_prefix(name))
            .unwrap_or_default()
    };
    let driver = field("driver=");
    if driver != expected_driver {
        return Err(format!(
            "td-compositor reported display driver {driver:?}, expected {expected_driver:?}: {report}"
        ));
    }
    // `modeset=ok` is printed only after the CRTC was read BACK and agreed:
    // valid mode, the swap chain's first framebuffer, its size. A modeset
    // commit answering success is a weaker claim and is not what this
    // asserts. `atomic=1` says the backend drives the card by atomic commits,
    // the only path it has.
    if !report.split_whitespace().any(|entry| entry == "modeset=ok")
        || !report.split_whitespace().any(|entry| entry == "atomic=1")
    {
        return Err(format!(
            "td-compositor opened the card without a completed atomic modeset. The backend \
             takes mastership, asks for atomic commits, registers its two dumb buffers with \
             ADDFB2, commits the mode onto its CRTC and reads the CRTC back; `modeset=ok \
             atomic=1` is printed only when the CRTC reports a valid mode, that framebuffer and \
             that size. Report was: {report}"
        ));
    }
    let output = field("output=");
    let dimensions = output.split_once('x').and_then(|(width, height)| {
        Some((width.parse::<u32>().ok()?, height.parse::<u32>().ok()?))
    });
    let width = match dimensions {
        Some((width, height)) if width > 0 && height > 0 => width,
        _ => {
            return Err(format!(
                "td-compositor drives its card but reported no usable output size \
                 ({output:?}). A mode with a zero axis is refused where it is read, so this is \
                 the connector offering nothing a frame could be allocated against. \
                 Report was: {report}"
            ));
        }
    };
    // A stride is the kernel's pitch, never assumed to be `width * 4`, and a
    // row of four-byte pixels has to fit in it: the case a renderer would
    // discover by writing the second row into the middle of the first. Parsed
    // as the `u32` it is, so the product below is exact.
    let stride = u64::from(field("stride=").parse::<u32>().unwrap_or_default());
    let needed = u64::from(width) * 4;
    if stride < needed {
        return Err(format!(
            "td-compositor reported stride {stride}, and a row of a {width}-wide output needs \
             {needed} bytes. Report was: {report}"
        ));
    }
    // A CRTC and two framebuffers, all non-zero, the two distinct. Zero is the
    // kernel's "no object"; one framebuffer named twice is a swap chain that
    // flips onto the buffer it is scanning out, which completes and exchanges
    // nothing.
    let crtc = field("crtc=").parse::<u32>().unwrap_or_default();
    let framebuffers = field("fb=")
        .split_once(',')
        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)));
    match framebuffers {
        Some((a, b)) if crtc != 0 && a != 0 && b != 0 && a != b => {}
        _ => {
            return Err(format!(
                "td-compositor reported crtc {crtc} and framebuffers {:?}; a swap chain needs a \
                 CRTC and two distinct framebuffers, and zero is the kernel's \"no such \
                 object\". Report was: {report}",
                field("fb=")
            ));
        }
    }
    // Plane discovery reads after the atomic capability, so the driven
    // CRTC's primary plane is listed, and `primary=` names the one the
    // commits drive (applications/hardware-rendering.md).
    let planes = field("planes=");
    let driven = field("primary=");
    let primary = !driven.is_empty()
        && planes.split(',').any(|plane| {
            let mut parts = plane.split('/');
            parts.next() == Some(driven) && parts.next() == Some("primary")
        });
    // A cursor plane in use (`cursor=WxH`) is one discovery listed as a
    // cursor; `cursor-plane=` is printed whatever the cursor's state.
    let cursor_plane = field("cursor-plane=");
    let cursor_in_use = field("cursor=")
        .split_once('x')
        .is_some_and(|(width, height)| {
            width.parse::<u32>().is_ok() && height.parse::<u32>().is_ok()
        });
    let cursor = !cursor_plane.is_empty()
        && (!cursor_in_use
            || planes.split(',').any(|plane| {
                let mut parts = plane.split('/');
                parts.next() == Some(cursor_plane) && parts.next() == Some("cursor")
            }));
    if !primary || !cursor {
        return Err(format!(
            "td-compositor's driven primary plane ({driven:?}) or cursor plane \
             ({cursor_plane:?}, cursor {:?}) is not one listed for its CRTC as that kind \
             ({planes:?}). Discovery asks for atomic and reads each plane's type; \
             `unavailable/...` names the request that failed. Report was: {report}",
            field("cursor=")
        ));
    }
    let Some(flip) = result.evidence.td_compositor_flip.as_deref() else {
        return Err(format!(
            "td-compositor's page-flip marker ({TD_COMPOSITOR_FLIP_MARKER:?}) was absent. The \
             KMS row passed, so a mode was programmed and the CRTC agreed; this is the FLIP \
             failing: the atomic commit refused the back buffer, the kernel never delivered the \
             completion, or it carried an identity that was not the frame in flight, which the \
             runtime refuses. A flip the watchdog recovered by modeset prints the marker only if \
             its late completion arrives. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    };
    // The runtime accepts only the completion of the frame in flight (or a
    // recovered frame's late one), and the marker is printed after it did:
    // given the line, the round-trip held. The swap chain numbers frames from
    // 2, so a cookie below that is not one it queued -- 0 and 1 being what a
    // zeroed or defaulted `user_data` would carry.
    let cookie = flip
        .split_whitespace()
        .find_map(|entry| entry.strip_prefix("cookie=0x"))
        .and_then(|value| u64::from_str_radix(value, 16).ok())
        .unwrap_or_default();
    if cookie < 2 || !flip.split_whitespace().any(|entry| entry == "flip=ok") {
        return Err(format!(
            "td-compositor reported a page flip without a completed frame identity; the line \
             must carry the cookie the frame was queued with, at least 0x2, and `flip=ok`. \
             Report was: {flip}"
        ));
    }
    Ok(())
}

/// The SSH host-key fingerprints two boots reported. `validate_system_boot` has
/// already refused a boot that printed none, so a missing one here is a caller
/// passing an unvalidated boot rather than a guest failure — say so instead of
/// silently comparing `None == None` and passing.
fn identities(
    earlier: &BootResult,
    later: &BootResult,
    earlier_label: &str,
    later_label: &str,
) -> Result<(String, String), String> {
    match (&earlier.evidence.host_key, &later.evidence.host_key) {
        (Some(a), Some(b)) => Ok((a.clone(), b.clone())),
        _ => Err(format!(
            "cannot compare the {earlier_label} and {later_label} host identities: one of them \
             reported no fingerprint, which validate_system_boot should already have rejected"
        )),
    }
}

/// Two boots of the SAME machine must present the same host key. This is the
/// assertion a marker cannot make: `TD_FIRSTBOOT_STABLE_MARKER` only says the files
/// were already there, not that they still hold the identity a client pinned.
fn require_same_identity(
    earlier: &BootResult,
    later: &BootResult,
    earlier_label: &str,
    later_label: &str,
) -> Result<(), String> {
    let (before, after) = identities(earlier, later, earlier_label, later_label)?;
    if before != after {
        return Err(format!(
            "the machine's SSH host key CHANGED across a reboot of the same @var: the \
             {earlier_label} boot presented {before} and the {later_label} boot presented \
             {after}. Every client that pinned the first key now sees a host-key mismatch, \
             which is indistinguishable from an attack — per-machine identity did not \
             persist. Last serial output:\n{}",
            tail(&later.console, 80)
        ));
    }
    Ok(())
}

/// A freshly created `@var` is a DIFFERENT machine and must get a different host
/// key. Equality would mean the key came from the image rather than from this
/// machine's entropy — one identity shared by every machine that boots the image,
/// which is precisely what keeping it out of the image prevents.
fn require_distinct_identity(
    earlier: &BootResult,
    later: &BootResult,
    earlier_label: &str,
    later_label: &str,
) -> Result<(), String> {
    let (before, after) = identities(earlier, later, earlier_label, later_label)?;
    if before == after {
        return Err(format!(
            "a freshly created @var produced the SAME SSH host key as the previous machine \
             ({before}): the {earlier_label} and {later_label} boots are different machines, so \
             an identical host identity means it is baked into the image (or derived from \
             something constant) rather than minted per machine. Last serial output:\n{}",
            tail(&later.console, 80)
        ));
    }
    Ok(())
}

fn validate_primary_selection(result: &BootResult, context: &str) -> Result<(), String> {
    if result.evidence.current_rejected {
        return Err(format!(
            "the {context} reached userspace only after td-boot rejected the current \
             deployment and fell back to previous — the primary selector path is broken. \
             Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.selected_current || result.evidence.selected_previous {
        return Err(format!(
            "the {context} did not report an unambiguous current selection \
             ({:?} absent or {:?} unexpectedly present). Last serial output:\n{}",
            td_boot_protocol::SELECTED_CURRENT_MARKER,
            td_boot_protocol::SELECTED_PREVIOUS_MARKER,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

fn validate_fallback_selection(result: &BootResult, context: &str) -> Result<(), String> {
    if !result.evidence.current_rejected
        || !result.evidence.selected_previous
        || result.evidence.selected_current
        || result.evidence.attempts_exhausted
        || result.evidence.bookkeeping_unavailable
    {
        return Err(format!(
            "the {context} did not prove corrupt-current fallback: {:?} and {:?} must be \
             present while {:?}, {:?}, and attempt exhaustion remain absent. Last serial output:\n{}",
            td_boot_protocol::CURRENT_REJECTED_MARKER,
            td_boot_protocol::SELECTED_PREVIOUS_MARKER,
            td_boot_protocol::SELECTED_CURRENT_MARKER,
            BOOKKEEPING_UNAVAILABLE_MARKER,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

fn validate_exhausted_selection(result: &BootResult, context: &str) -> Result<(), String> {
    if result.evidence.current_rejected
        || !result.evidence.attempts_exhausted
        || !result.evidence.selected_previous
        || result.evidence.selected_current
    {
        return Err(format!(
            "the {context} did not prove automatic rollback after exhausted attempts: {:?} and \
             {:?} must be present while {:?} and {:?} remain absent. Last serial output:\n{}",
            td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER,
            td_boot_protocol::SELECTED_PREVIOUS_MARKER,
            td_boot_protocol::CURRENT_REJECTED_MARKER,
            td_boot_protocol::SELECTED_CURRENT_MARKER,
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

fn require_selected_deployment(
    result: &BootResult,
    marker: &str,
    deployment_id: &str,
    context: &str,
) -> Result<(), String> {
    let selected = if marker == td_boot_protocol::SELECTED_CURRENT_MARKER {
        result.evidence.selected_current_id.as_deref()
    } else if marker == td_boot_protocol::SELECTED_PREVIOUS_MARKER {
        result.evidence.selected_previous_id.as_deref()
    } else {
        return Err(format!(
            "internal: unknown deployment selection marker {marker:?}"
        ));
    };
    if selected == Some(deployment_id) {
        return Ok(());
    }
    Err(format!(
        "the {context} did not latch the expected deployment {deployment_id} with \
         {marker:?} (latched {selected:?}). Last serial output:\n{}",
        tail(&result.console, 80)
    ))
}

fn validate_persistent_shutdown(result: &BootResult, context: &str) -> Result<(), String> {
    if !result.evidence.shutdown {
        return Err(format!(
            "the {context} reached its userspace markers but td-init did not complete \
             the persistent shutdown action ({SYSTEM_SHUTDOWN_MARKER:?} absent) — @var was \
             not synced and unmounted before reboot. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

/// How long `td-audio play` plays, and when the shell switches outputs.
const SWITCH_TONE_MS: u64 = 4_000;
const SWITCH_AFTER_SECS: u64 = 1;
/// Time spent on each playback device. The old ring can lose up to
/// 8192 queued frames at the switch. The combined span also bounds replay.
const SWITCH_HDA_MS: (u64, u64) = (300, 1_600);
const SWITCH_USB_MS: (u64, u64) = (2_300, 3_800);
const SWITCH_TOTAL_MS: (u64, u64) = (3_650, SWITCH_TONE_MS);
/// The sinks td-audio derives from QEMU's cards: HDA's id `Intel`, the USB
/// device's `Audio`.
const PRIMARY_PCM: &str = "soundcard-0";
const SECONDARY_PCM: &str = "soundcard-1-0";
/// The serial shell's reports.
const SWITCH_OUTPUTS_REPORT: &str = "TD-AUDIO-OUTPUTS";
const SWITCH_PLAYED_REPORT: &str = "TD-AUDIO-SWITCHED";

/// The primary account lists both devices, starts its ordinary playback
/// client and switches the running stream from the first output to the second.
fn audio_switch_steps() -> Vec<serial_shell::ShellStep> {
    let dir = "/run/user/1000";
    vec![
        serial_shell::ShellStep {
            command: format!(
                "for i in $(seq 100); do td-audio outputs >{dir}/outputs 2>&1 && break; \
                 sleep 0.1; done; \
                 printf '\\n{SWITCH_OUTPUTS_REPORT} %s\\n' \"$(tr '\\n' ';' <{dir}/outputs)\""
            ),
            report: SWITCH_OUTPUTS_REPORT.into(),
            accepts: Box::new(|payload| switch_outputs_listed(payload).is_ok()),
            slot: None,
        },
        serial_shell::ShellStep {
            command: format!(
                "(td-audio play {SWITCH_TONE_MS} >{dir}/play 2>&1; echo \"exit $?\" >>{dir}/play) & \
                 sleep {SWITCH_AFTER_SECS}; \
                 td-audio output 1 >{dir}/switch 2>&1; echo \"exit $?\" >>{dir}/switch; wait; \
                 printf '\\n{SWITCH_PLAYED_REPORT} %s| %s\\n' \
                 \"$(tr '\\n' ' ' <{dir}/switch)\" \"$(tr '\\n' ' ' <{dir}/play)\""
            ),
            report: SWITCH_PLAYED_REPORT.into(),
            accepts: Box::new(|payload| switch_played(payload).is_ok()),
            slot: None,
        },
    ]
}

/// `td-audio outputs` as one line, `;` for each newline: exactly two
/// outputs, HDA active as output 0 and USB as output 1.
fn switch_outputs_listed(payload: &str) -> Result<(), String> {
    // Each line's first four words, then its description.
    let begins = |line: Option<&str>, words: [&str; 4]| {
        line.is_some_and(|line| line.split(' ').take(4).eq(words) && line.split(' ').count() > 4)
    };
    let mut lines = payload.split(';').filter(|line| !line.is_empty());
    let hda = begins(lines.next(), ["output", "0", PRIMARY_PCM, "active"]);
    let usb = begins(lines.next(), ["output", "1", SECONDARY_PCM, "-"]);
    match (hda, usb, lines.next()) {
        (true, true, None) => Ok(()),
        _ => Err(format!(
            "the daemon did not list {PRIMARY_PCM} active and {SECONDARY_PCM} after it: \
             {payload:?}"
        )),
    }
}

/// What `output 1` and `play` printed, with their exit statuses: the
/// switch named the USB output and succeeded, and the tone was sent whole
/// and drained with nothing dropped, and the player saw no seam: one
/// `STARTED` and no `UNDERFLOW` across the switch (applications/audio.md#reaching-the-hardware).
fn switch_played(payload: &str) -> Result<(), String> {
    let Some((switch, play)) = payload.split_once("| ") else {
        return Err(format!("the switch report has no `| `: {payload:?}"));
    };
    let switched = switch
        .split_whitespace()
        .eq(["output", SECONDARY_PCM, "exit", "0"]);
    if switched && played_whole(play, SWITCH_TONE_MS) {
        Ok(())
    } else {
        Err(format!(
            "td-audio output printed {switch:?} and td-audio play printed {play:?}"
        ))
    }
}

/// What `td-audio play` printed, with its exit status: the stream sent all
/// `tone_ms` of the tone and drained it with nothing dropped, and saw no
/// seam: one `STARTED` and no `UNDERFLOW` (applications/audio.md#reaching-the-hardware).
fn played_whole(play: &str, tone_ms: u64) -> bool {
    let frames = tone_ms * u64::from(FIREFOX_AUDIO_RATE) / 1_000;
    // From the end: no seam and a clean exit, then the whole tone sent.
    let mut tail = play.split_whitespace().rev();
    let seamless = [
        "0",
        "exit",
        "0",
        "overflows",
        "0",
        "underflows",
        "1",
        "started",
    ]
    .iter()
    .all(|word| tail.next() == Some(*word));
    // The count as td-audio prints it: plain decimal, no sign or padding.
    let whole = tail
        .next()
        .filter(|count| count.bytes().all(|byte| byte.is_ascii_digit()))
        .filter(|count| !count.starts_with('0'))
        .and_then(|count| count.parse::<u64>().ok())
        == Some(frames)
        && tail.next() == Some("frames");
    play.split_whitespace().next() == Some("stream") && seamless && whole
}

/// Run the stock desktop with two playback devices and validate each capture.
pub(crate) fn run_audio(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let (bzimage, init_cpio, disk, _btrfs) = build_persistent_system(runner)?;
    let captures =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "native-audio")
            .map_err(|e| {
                native_console::error(runner.admission, "create native audio captures", e)
            })?;
    let primary_wav = native_server::child(runner.admission, captures.path(), "primary.wav")?;
    let secondary_wav = native_server::child(runner.admission, captures.path(), "secondary.wav")?;
    let steps = audio_switch_steps();
    let result = native_live::Monitor::Native(vmm).boot(
        runner.admission,
        BootSource::Direct {
            kernel: &bzimage,
            initramfs: &init_cpio,
        },
        BootPlan {
            disk: Some(BootDisk::new(&disk, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: GREETER_MARKER,
            kill_on_marker: true,
            extra_append: "",
            user_net: false,
            audio: true,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: Some(AudioSwitch {
                primary: &primary_wav,
                secondary: &secondary_wav,
                hotplug: false,
            }),
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: Some(&steps),
        },
        runner.scratch_dir(),
        boot_timeout(),
    )?;
    println!(
        "   [native-boot-audio] elapsed: {:.2}s",
        result.elapsed.as_secs_f64()
    );
    for line in result.console.lines().filter(|line| {
        let line = line.trim_start();
        line.contains("audio: ")
            || line.starts_with(SWITCH_OUTPUTS_REPORT)
            || line.starts_with(SWITCH_PLAYED_REPORT)
    }) {
        println!("   [native-boot-audio] guest: {}", line.trim());
    }
    let ceiling = firefox_audio_capture_ceiling(boot_timeout())?;
    let hda = verify_tone_capture(&primary_wav, ceiling, SWITCH_HDA_MS, false)
        .map_err(|error| format!("the primary output, before the switch: {error}"))?;
    let usb = verify_tone_capture(&secondary_wav, ceiling, SWITCH_USB_MS, false)
        .map_err(|error| format!("the secondary output, after the switch: {error}"))?;
    let total = hda
        .evidence
        .active_ms
        .saturating_add(usb.evidence.active_ms);
    for (name, tone) in [("primary", &hda), ("secondary", &usb)] {
        let evidence = &tone.evidence;
        println!(
            "   [native-boot-audio] {name}: frames {}..={}, {} ms, peak {}, fitted {:.2} Hz, AC RMS \
             {:.1}/{:.1}, mean window correlations {:.4}/{:.4}",
            tone.first,
            tone.last,
            evidence.active_ms,
            evidence.peak,
            evidence.fitted_hz,
            evidence.left_ac_rms,
            evidence.right_ac_rms,
            evidence.left_correlation,
            evidence.right_correlation
        );
    }
    if !(SWITCH_TOTAL_MS.0..=SWITCH_TOTAL_MS.1).contains(&total) {
        return Err(format!(
            "the two outputs played {total} ms of the {SWITCH_TONE_MS} ms tone, outside \
             {}..={} ms",
            SWITCH_TOTAL_MS.0, SWITCH_TOTAL_MS.1
        ));
    }
    println!(
        "PASS: td-audio switched a playing stream from the primary output to the secondary output \
         mid-tone: {} ms then {} ms of the tone, and the player sent and drained all of it",
        hda.evidence.active_ms, usb.evidence.active_ms
    );
    Ok(())
}

use serial_shell::SlotAction;
/// td-audio applies the cubic volume taper to the returning output.
const HOTPLUG_LEVEL: &str = "80%";
const HOTPLUG_GAIN: f64 = 0.512;
const HOTPLUG_GAIN_SLACK: f64 = 0.03;
/// Allow a 150 ms margin around the captured fallback and return tones.
const HOTPLUG_FALLBACK_TONE_MS: u64 = 1_500;
const HOTPLUG_FALLBACK_MS: (u64, u64) = (1_350, HOTPLUG_FALLBACK_TONE_MS);
const HOTPLUG_RETURN_TONE_MS: u64 = 2_000;
const HOTPLUG_RETURN_MS: (u64, u64) = (1_850, HOTPLUG_RETURN_TONE_MS);
/// How long a step waits, in tenths of a second, for the outputs to show
/// the machine's change: the guest's PCIe enumeration, `td-seatd watch`
/// handing the node to audio, and the daemon's rescan about a second
/// later.
const HOTPLUG_WAIT_TENTHS: u32 = 300;
/// How long, in tenths of a second, the human's choice of the new output
/// is tried again: listed from `/proc/asound/pcm`, it can be named before
/// `td-seatd watch`'s next tick hands its node to audio, and until then a
/// choice is refused as `ACCESS` (applications/audio.md#reaching-the-hardware, "Hotplug"). The
/// choice after the tries is the one reported.
const HOTPLUG_CHOOSE_TENTHS: u32 = 50;
/// The serial shell's reports.
const HOTPLUG_BOOT_REPORT: &str = "TD-AUDIO-HOTPLUG-BOOT";
const HOTPLUG_ADDED_REPORT: &str = "TD-AUDIO-HOTPLUG-ADDED";
const HOTPLUG_CHOSEN_REPORT: &str = "TD-AUDIO-HOTPLUG-CHOSEN";
const HOTPLUG_REMOVED_REPORT: &str = "TD-AUDIO-HOTPLUG-REMOVED";
const HOTPLUG_RETURNED_REPORT: &str = "TD-AUDIO-HOTPLUG-RETURNED";
const HOTPLUG_PLAYED_REPORT: &str = "TD-AUDIO-HOTPLUG-PLAYED";

/// The primary account observes each change via td-audio and exercises
/// fallback, playback and the returning device's remembered volume.
fn audio_hotplug_steps() -> Vec<serial_shell::ShellStep> {
    let dir = "/run/user/1000";
    let secondary = SECONDARY_PCM;
    // Poll until the listing, newlines as `;`, matches `ready`'s case arm.
    let wait = |ready: std::fmt::Arguments| {
        format!(
            "for i in $(seq {HOTPLUG_WAIT_TENTHS}); do td-audio outputs >{dir}/outputs 2>&1 && \
             case \"$(tr '\\n' ';' <{dir}/outputs)\" in {ready};; esac; sleep 0.1; done; "
        )
    };
    vec![
        serial_shell::ShellStep {
            command: format!(
                "{}printf '\\n{HOTPLUG_BOOT_REPORT} %s\\n' \"$(tr '\\n' ';' <{dir}/outputs)\"",
                wait(format_args!("*) break"))
            ),
            report: HOTPLUG_BOOT_REPORT.into(),
            accepts: Box::new(|payload| hotplug_listed(payload, &[("0", PRIMARY_PCM, "active")])),
            slot: None,
        },
        serial_shell::ShellStep {
            command: format!(
                "{}printf '\\n{HOTPLUG_ADDED_REPORT} %s\\n' \"$(tr '\\n' ';' <{dir}/outputs)\"",
                wait(format_args!("*' {secondary} '*) break"))
            ),
            report: HOTPLUG_ADDED_REPORT.into(),
            accepts: Box::new(|payload| {
                hotplug_listed(
                    payload,
                    &[("0", PRIMARY_PCM, "active"), ("1", SECONDARY_PCM, "-")],
                )
            }),
            slot: Some(SlotAction::Attach),
        },
        serial_shell::ShellStep {
            command: format!(
                "for i in $(seq {HOTPLUG_CHOOSE_TENTHS}); do \
                 td-audio output {secondary} >/dev/null 2>&1 && break; sleep 0.1; done; \
                 td-audio output {secondary} >{dir}/chosen 2>&1; echo \"exit $?\" >>{dir}/chosen; \
                 td-audio volume {HOTPLUG_LEVEL} >>{dir}/chosen 2>&1; \
                 echo \"exit $?\" >>{dir}/chosen; \
                 printf '\\n{HOTPLUG_CHOSEN_REPORT} %s\\n' \"$(tr '\\n' ' ' <{dir}/chosen)\""
            ),
            report: HOTPLUG_CHOSEN_REPORT.into(),
            accepts: Box::new(|payload| {
                payload.split_whitespace().eq([
                    "output",
                    SECONDARY_PCM,
                    "exit",
                    "0",
                    "volume",
                    HOTPLUG_LEVEL,
                    "exit",
                    "0",
                ])
            }),
            slot: None,
        },
        serial_shell::ShellStep {
            command: format!(
                "{}td-audio play {HOTPLUG_FALLBACK_TONE_MS} >{dir}/play 2>&1; \
                 echo \"exit $?\" >>{dir}/play; \
                 printf '\\n{HOTPLUG_REMOVED_REPORT} %s| %s\\n' \
                 \"$(tr '\\n' ';' <{dir}/outputs)\" \"$(tr '\\n' ' ' <{dir}/play)\"",
                wait(format_args!("*' {secondary} '*) ;; *) break"))
            ),
            report: HOTPLUG_REMOVED_REPORT.into(),
            accepts: Box::new(hotplug_fell_back),
            slot: Some(SlotAction::Detach),
        },
        serial_shell::ShellStep {
            command: format!(
                "{}td-audio volume >{dir}/level 2>&1; echo \"exit $?\" >>{dir}/level; \
                 printf '\\n{HOTPLUG_RETURNED_REPORT} %s| %s\\n' \
                 \"$(tr '\\n' ';' <{dir}/outputs)\" \"$(tr '\\n' ' ' <{dir}/level)\"",
                wait(format_args!("*' {secondary} active '*) break"))
            ),
            report: HOTPLUG_RETURNED_REPORT.into(),
            accepts: Box::new(hotplug_returned),
            slot: Some(SlotAction::Attach),
        },
        serial_shell::ShellStep {
            command: format!(
                "td-audio play {HOTPLUG_RETURN_TONE_MS} >{dir}/play 2>&1; \
                 echo \"exit $?\" >>{dir}/play; \
                 printf '\\n{HOTPLUG_PLAYED_REPORT} %s\\n' \"$(tr '\\n' ' ' <{dir}/play)\""
            ),
            report: HOTPLUG_PLAYED_REPORT.into(),
            accepts: Box::new(|payload| played_whole(payload, HOTPLUG_RETURN_TONE_MS)),
            slot: None,
        },
    ]
}

/// `td-audio outputs` as one line, `;` for each newline, is exactly
/// `expected`: each output's sink index, name and state, in order, each
/// with a description after them. A refused report is named whole by the
/// serial shell, so these say only yes or no.
fn hotplug_listed(payload: &str, expected: &[(&str, &str, &str)]) -> bool {
    let mut lines = payload.split(';').filter(|line| !line.is_empty());
    expected.iter().all(|(index, name, state)| {
        lines.next().is_some_and(|line| {
            line.split(' ').take(4).eq(["output", index, name, state])
                && line.split(' ').count() > 4
        })
    }) && lines.next().is_none()
}

/// Unplugged, the returning output is gone and primary plays: it alone is listed,
/// active, and it played the fallback tone whole.
fn hotplug_fell_back(payload: &str) -> bool {
    payload.split_once("| ").is_some_and(|(listing, play)| {
        hotplug_listed(listing, &[("0", PRIMARY_PCM, "active")])
            && played_whole(play, HOTPLUG_FALLBACK_TONE_MS)
    })
}

/// Plugged back in, the returning output is offered under a sink index never
/// used before and, as the human's latest choice, plays at the level it
/// left with.
fn hotplug_returned(payload: &str) -> bool {
    payload.split_once("| ").is_some_and(|(listing, level)| {
        hotplug_listed(
            listing,
            &[("0", PRIMARY_PCM, "-"), ("2", SECONDARY_PCM, "active")],
        ) && level
            .split_whitespace()
            .eq(["volume", HOTPLUG_LEVEL, "exit", "0"])
    })
}

/// The secondary tone's peak is the primary tone's at `HOTPLUG_GAIN`, give or take
/// `HOTPLUG_GAIN_SLACK` of it.
fn hotplug_level_applied(primary_peak: i32, secondary_peak: i32) -> Result<f64, String> {
    let ratio = f64::from(secondary_peak) / f64::from(primary_peak.max(1));
    if primary_peak > 0 && (ratio / HOTPLUG_GAIN - 1.0).abs() <= HOTPLUG_GAIN_SLACK {
        Ok(ratio)
    } else {
        Err(format!(
            "the returned secondary output played at {ratio:.3} of the fixed output's peak \
             ({secondary_peak}/{primary_peak}), not the {HOTPLUG_GAIN:.4} its {HOTPLUG_LEVEL} stands for"
        ))
    }
}

/// Boot the stock desktop with one fixed card and one initially empty PCIe slot.
pub(crate) fn run_audio_hotplug(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let (bzimage, init_cpio, disk, _btrfs) = build_persistent_system(runner)?;
    let captures =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "native-hotplug")
            .map_err(|e| {
                native_console::error(runner.admission, "create native hotplug captures", e)
            })?;
    let primary_wav = native_server::child(runner.admission, captures.path(), "boot.wav")?;
    let secondary_wav = native_server::child(runner.admission, captures.path(), "removable.wav")?;
    let steps = audio_hotplug_steps();
    let result = native_live::Monitor::Native(vmm).boot(
        runner.admission,
        BootSource::Direct {
            kernel: &bzimage,
            initramfs: &init_cpio,
        },
        BootPlan {
            disk: Some(BootDisk::new(&disk, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: GREETER_MARKER,
            kill_on_marker: true,
            extra_append: "pcie_ports=native pci=assign-busses",
            user_net: false,
            audio: true,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: Some(AudioSwitch {
                primary: &primary_wav,
                secondary: &secondary_wav,
                hotplug: true,
            }),
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: Some(&steps),
        },
        runner.scratch_dir(),
        boot_timeout(),
    )?;
    println!(
        "   [native-boot-audio-hotplug] elapsed: {:.2}s",
        result.elapsed.as_secs_f64()
    );
    for line in result.console.lines().filter(|line| {
        let line = line.trim_start();
        line.contains("audio: ") || line.starts_with("TD-AUDIO-HOTPLUG-")
    }) {
        println!("   [native-boot-audio-hotplug] guest: {}", line.trim());
    }
    let ceiling = firefox_audio_capture_ceiling(boot_timeout())?;
    let primary = verify_tone_capture(&primary_wav, ceiling, HOTPLUG_FALLBACK_MS, false)
        .map_err(|error| format!("the fixed output, after the unplug: {error}"))?;
    let secondary = verify_tone_capture(&secondary_wav, ceiling, HOTPLUG_RETURN_MS, false)
        .map_err(|error| format!("the returning output, after its return: {error}"))?;
    for (name, tone) in [("primary", &primary), ("secondary", &secondary)] {
        let evidence = &tone.evidence;
        println!(
            "   [native-boot-audio-hotplug] {name}: frames {}..={}, {} ms, peak {}, fitted {:.2} \
             Hz, AC RMS {:.1}/{:.1}, mean window correlations {:.4}/{:.4}",
            tone.first,
            tone.last,
            evidence.active_ms,
            evidence.peak,
            evidence.fitted_hz,
            evidence.left_ac_rms,
            evidence.right_ac_rms,
            evidence.left_correlation,
            evidence.right_correlation
        );
    }
    let ratio = hotplug_level_applied(primary.evidence.peak, secondary.evidence.peak)?;
    println!(
        "PASS: td-audio followed a PCIe output plugged in, out and back in: it was listed and \
         did not take over, the unplug fell back to primary ({} ms of tone), and the return played \
         again as the human's choice at its old level ({} ms of tone at {ratio:.3} of primary's \
         peak)",
        primary.evidence.active_ms, secondary.evidence.active_ms
    );
    Ok(())
}

/// `qemu-boot-net`: the operator proof that the source-built kernel + the static
/// td-netd bring the network up under QEMU user-net and can resolve + reach a host.
/// It boots the SAME `system-x86-64` deployment as `qemu-boot-system`, but with a
/// user-mode NIC on virtio-net-pci and BOTH the nettest and autotest tokens on the
/// cmdline: at sysinit `/etc/netup` DHCP-configures the link (SLIRP hands out
/// 10.0.2.15), then td-netd's own DNS client resolves the test host via the DHCP
/// nameserver (10.0.2.3), TCP-connects it, completes an unprivileged Git HTTPS
/// query with the installed CA trust, and makes the jailed Firefox navigate to and
/// validate a public HTTPS document — printing five net markers — before the greeter
/// self-exits (autotest) and the VM powers off. Host-side (never a gated
/// check) like the other qemu oracles: it needs host qemu AND outbound DNS/TCP from
/// the operator host (SLIRP forwards the guest's DNS and NATs its TCP), which the
/// gate's host-free sandbox has neither of.
pub(crate) fn run_net(runner: &RecipeCheckRunner) -> Result<(), String> {
    let qemu = find_qemu()?;
    let (bzimage, init_cpio, disk, btrfs) = build_persistent_system(runner)?;

    println!(
        "   [qemu-boot-net] {qemu} boots the recipe-built deployment with a user-mode NIC; /etc/netup DHCP-configures the link, td-netd resolves + reaches {}:{}, Git reads HEAD from {} over verified HTTPS, and Firefox loads {}\n              kernel:        {}\n              initramfs:     {}\n              Btrfs volume:  {}",
        td_recipe::shared::NETTEST_DEFAULT_HOST,
        td_recipe::shared::NETTEST_DEFAULT_PORT,
        GIT_HTTPS_TEST_URL,
        FIREFOX_NETWORK_TEST_URL,
        bzimage.display(),
        init_cpio.display(),
        disk.display()
    );

    // Nettest drives netup's resolve+reach+Git HTTPS self-test and Firefox's public
    // navigation proof (five markers total); autotest and its host-derived wait bound
    // make the greeter self-exit only after Firefox publishes its evidence completion.
    let wait_token = autotest_wait_token(boot_timeout());
    let tokens = format!("{AUTOTEST_CMDLINE_TOKEN} {wait_token} {NETTEST_CMDLINE_TOKEN}");
    let result = boot(
        runner.admission,
        &qemu,
        &bzimage,
        &init_cpio,
        BootPlan {
            disk: Some(BootDisk::new(&disk, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: GREETER_MARKER,
            kill_on_marker: false,
            extra_append: &tokens,
            user_net: true,
            audio: true,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        },
        runner.scratch_dir(),
    )?;
    println!(
        "   [qemu-boot-net] elapsed: {:.2}s",
        result.elapsed.as_secs_f64()
    );

    if !result.evidence.target {
        return Err(format!(
            "the selector/kexec boot did not reach the greeter {GREETER_MARKER:?} on ttyS0 — {} \
             (netup's DHCP/DNS/TCP/Git checks run at sysinit before the greeter, while the \
             Firefox navigation runs later; a boot that never reached the greeter therefore \
             failed before the browser proof). Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    validate_primary_selection(&result, "network boot")?;
    if !result.evidence.git_runtime || !result.evidence.boot_success {
        return Err(format!(
            "the network boot reached the greeter but did not complete the installed Git \
             image-health workflow and deployment health transaction ({GIT_RUNTIME_MARKER:?} \
             and {SYSTEM_BOOT_SUCCESS_MARKER:?} are both required). Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.net_up {
        return Err(format!(
            "the boot reached the greeter but td-netd did not bring the link up \
             ({SYSTEM_NET_UP_MARKER:?} absent) — the VIRTIO_NET NIC did not appear, autodetect \
             found no interface, or the DHCP handshake (SLIRP's server at 10.0.2.2) did not \
             complete. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.net_resolve {
        return Err(format!(
            "the link came up but td-netd could not RESOLVE the test host \
             ({SYSTEM_NET_RESOLVE_MARKER:?} absent) — its DNS client got no A record from the \
             DHCP-provided nameserver (SLIRP's 10.0.2.3). This can also mean the OPERATOR HOST \
             has no outbound DNS for SLIRP to forward. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.net_reach {
        return Err(format!(
            "resolve succeeded but td-netd could not REACH the host \
             ({SYSTEM_NET_REACH_MARKER:?} absent) — the TCP connect to the resolved address \
             failed or timed out. This can also mean the OPERATOR HOST has no outbound TCP for \
             SLIRP to NAT. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.git_https {
        return Err(format!(
            "the network stack was reachable but the unprivileged Git HTTPS oracle did not \
             read upstream HEAD ({GIT_HTTPS_RUNTIME_MARKER:?} absent) — Git could not launch \
             its HTTPS remote helper, resolve the host through glibc, connect on TCP/443, \
             verify the hostname and certificate with the installed CA bundle, or finish \
             the bounded transfer. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.evidence.firefox_network {
        return Err(format!(
            "Git HTTPS succeeded but Firefox's evidence unit did not emit \
             {FIREFOX_NETWORK_RUNTIME_MARKER:?} ({}). It prints that marker near its end, after \
             the local HTTPS document's paint, the content-process and resource checks, the \
             support probe, the public-network probe and publishing its evidence, so a failure \
             in any of them looks alike here. Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    if result.evidence.kernel_panic {
        return Err(format!(
            "the net markers were printed but the kernel PANICKED rather than powering off cleanly — \
             under `panic=-1` a panic also exits qemu 0, so this would otherwise masquerade as a \
             clean shutdown. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    if !result.exited_clean {
        return Err(format!(
            "the net self-test passed but the VM did not power off cleanly on the autotest `exit` — \
             {}. Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    validate_persistent_shutdown(&result, "network boot")?;
    check_persistent_volume(&btrfs, &disk)?;
    println!(
        "PASS: system-x86-64 brings the network up under qemu user-net — td-netd DHCP-configures the \
         virtio-net link ({SYSTEM_NET_UP_MARKER}), resolves the test host with its own DNS client \
         ({SYSTEM_NET_RESOLVE_MARKER}), TCP-reaches it ({SYSTEM_NET_REACH_MARKER}), and completes \
         a verified Git HTTPS query ({GIT_HTTPS_RUNTIME_MARKER}); the jailed Firefox also loads \
         and validates a public HTTPS document ({FIREFOX_NETWORK_RUNTIME_MARKER}) before the VM \
         powers off cleanly"
    );
    Ok(())
}

pub(crate) fn run_kexec(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let (kernel, initrd) = build_spike(runner)?;
    let scratch =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "kexec-tpm")
            .map_err(|e| native_console::error(runner.admission, "create TPM fixture", e))?;
    let state = native_server::child(runner.admission, scratch.path(), "tpm.state")?;
    let result = kernel_probe(
        runner.admission,
        vmm,
        (&kernel, &initrd),
        "512",
        None,
        Some(&state),
        KEXEC_STAGE2_MARKER,
    )?;
    // The tables live in reserved RAM that the handoff preserves, so the
    // inner kernel finds them, and the TPM, by the same scan.
    if tpm_bindings(&result.console) != 2 {
        return Err(native_console::error(
            runner.admission,
            "kexec handoff",
            "both kernels must find td's TPM through ACPI",
        ));
    }
    if !result
        .console
        .lines()
        .take_while(|l| !reports_marker(l, KEXEC_STAGE2_MARKER))
        .any(|l| reports_marker(l, KEXEC_STAGE1_MARKER))
    {
        return Err(native_console::error(
            runner.admission,
            "missing outer kernel marker before handoff",
            KEXEC_STAGE1_MARKER,
        ));
    }
    println!(
        "PASS: td-kexec booted the inner kernel ({KEXEC_STAGE1_MARKER} -> {KEXEC_STAGE2_MARKER})"
    );
    Ok(())
}

/// Build the `linux-x86-64` producer and return its `(bzImage, initramfs.cpio)` —
/// shared by both boot modes so they build the kernel identically.
fn build_kernel(runner: &RecipeCheckRunner) -> Result<(PathBuf, PathBuf), String> {
    runner.prepare_recipe_target("linux-x86-64")?;
    let build_out = runner.build_plan("linux-x86-64")?;
    let tree = runner.ladder_out_from(&build_out, "linux-x86-64")?;
    let bzimage = tree.join("bzImage");
    let initramfs = tree.join("initramfs.cpio");
    for (label, path) in [("bzImage", &bzimage), ("initramfs.cpio", &initramfs)] {
        if !path.is_file() {
            return Err(format!(
                "linux-x86-64 output is missing {label} ({}) — the boot check needs both the kernel and its userland",
                path.display()
            ));
        }
    }
    Ok((bzimage, initramfs))
}

/// Build the `kexec-spike-x86-64` producer and return its
/// `(bzImage, outer-initramfs.cpio)` — the two-kernel boot artifact `run_kexec` boots.
fn build_spike(runner: &RecipeCheckRunner) -> Result<(PathBuf, PathBuf), String> {
    runner.prepare_recipe_target("kexec-spike-x86-64")?;
    let build_out = runner.build_plan("kexec-spike-x86-64")?;
    let tree = runner.ladder_out_from(&build_out, "kexec-spike-x86-64")?;
    let bzimage = tree.join("bzImage");
    let initramfs = tree.join("outer-initramfs.cpio");
    for (label, path) in [("bzImage", &bzimage), ("outer-initramfs.cpio", &initramfs)] {
        if !path.is_file() {
            return Err(format!(
                "kexec-spike-x86-64 output is missing {label} ({}) — the kexec boot needs both the kernel and the two-kernel initramfs",
                path.display()
            ));
        }
    }
    Ok((bzimage, initramfs))
}

fn parse_host_manifest(
    manifest_path: &Path,
    kind: &str,
    canonical_names: &[&str],
) -> Result<Vec<String>, String> {
    let manifest = fs::read_to_string(manifest_path)
        .map_err(|e| format!("read {kind} manifest {}: {e}", manifest_path.display()))?;
    if !manifest.ends_with('\n') {
        return Err(format!(
            "{kind} manifest {} has no final newline",
            manifest_path.display()
        ));
    }
    let mut lines = manifest.lines();
    if lines.next() != Some("td-deployment-v1") {
        return Err(format!(
            "{kind} manifest {} has an unsupported or missing version header",
            manifest_path.display()
        ));
    }

    let mut digests = Vec::with_capacity(canonical_names.len());
    for name in canonical_names {
        let line = lines.next().ok_or_else(|| {
            format!(
                "{kind} manifest {} is missing the {name} entry",
                manifest_path.display()
            )
        })?;
        let (digest, label) = line.split_once("  ").ok_or_else(|| {
            format!(
                "{kind} manifest {} has a malformed {name} entry",
                manifest_path.display()
            )
        })?;
        if label != *name || !valid_manifest_digest(digest) {
            return Err(format!(
                "{kind} manifest {} has a non-canonical {name} entry",
                manifest_path.display()
            ));
        }
        digests.push(digest.to_string());
    }
    if lines.next().is_some() {
        return Err(format!(
            "{kind} manifest {} has unexpected extra entries",
            manifest_path.display()
        ));
    }
    Ok(digests)
}

fn valid_manifest_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validate a deployment manifest and return its three payload paths. The
/// parser is deliberately strict: one version header, the canonical payload
/// order, lowercase SHA-256, exactly two separating spaces, and no extra lines.
/// Hashing again at consumption catches stale, truncated, or tampered staging
/// before qemu sees any artifact.
pub(crate) fn verify_deployment(deployment: &Path) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    const CANONICAL_NAMES: &[&str] = &["bzImage", "initramfs.cpio", "root.erofs"];
    let manifest_path = deployment.join("manifest");
    let digests = parse_host_manifest(&manifest_path, "deployment", CANONICAL_NAMES)?;
    let mut paths = Vec::with_capacity(CANONICAL_NAMES.len());
    // Positional pairing is safe only because parse_host_manifest has already
    // required each label at this exact canonical position.
    for (&name, digest) in CANONICAL_NAMES.iter().zip(digests) {
        let path = deployment.join(name);
        if !path.is_file() {
            return Err(format!(
                "system-x86-64 deployment is missing {name} ({})",
                path.display()
            ));
        }
        let actual = crate::sha256::sha256_file(&path)
            .map_err(|e| format!("hash deployment payload {}: {e}", path.display()))?;
        if actual != digest {
            return Err(format!(
                "system-x86-64 deployment hash mismatch for {name}: manifest has {digest}, payload has {actual}"
            ));
        }
        paths.push(path);
    }
    let mut paths = paths.into_iter();
    let bzimage = paths
        .next()
        .ok_or_else(|| "internal: verified deployment lost bzImage".to_string())?;
    let initramfs = paths
        .next()
        .ok_or_else(|| "internal: verified deployment lost initramfs.cpio".to_string())?;
    let root = paths
        .next()
        .ok_or_else(|| "internal: verified deployment lost root.erofs".to_string())?;
    Ok((bzimage, initramfs, root))
}

/// Verify the direct-boot selector before handing its privileged td-boot/td-kexec
/// contents to qemu.
pub(crate) fn verify_selector(boot: &Path) -> Result<VerifiedSelector, String> {
    const NAME: &str = "selector-initramfs.cpio";
    let manifest_path = boot.join("manifest");
    let digest = parse_host_manifest(&manifest_path, "selector", &[NAME])?
        .into_iter()
        .next()
        .ok_or_else(|| "internal: verified selector manifest lost its digest".to_string())?;
    let selector = boot.join(NAME);
    if !selector.is_file() {
        return Err(format!(
            "system-x86-64 selector is missing {NAME} ({})",
            selector.display()
        ));
    }
    let actual = crate::sha256::sha256_file(&selector)
        .map_err(|e| format!("hash selector payload {}: {e}", selector.display()))?;
    if actual != digest {
        return Err(format!(
            "system-x86-64 selector hash mismatch: manifest has {digest}, payload has {actual}"
        ));
    }
    Ok(VerifiedSelector(selector))
}

/// A selector initramfs straight from the store, verified against its own
/// manifest — and NOT yet bootable.
///
/// The path is private on purpose. Every provisioning helper appends an
/// identity: `provision_selector` binds a volume, and
/// `provision_live_selector` marks a live selector instead. The one exception
/// is `stage_stock_selector_template`, the live installer's media input,
/// whose identity that installer appends; no other helper exposes the
/// unprovisioned original.
/// That mistake has no symptom: the machine comes up bound to no volume and
/// nothing on either side reports it. A review found four mutations of exactly
/// that shape surviving the whole suite, which is why this is a type rather
/// than another assertion.
#[derive(Debug)]
pub(crate) struct VerifiedSelector(PathBuf);

/// Build `system-x86-64` and return the direct-boot kernel, selector initramfs,
/// and verified deployment directory.
fn build_system(
    runner: &RecipeCheckRunner,
) -> Result<(PathBuf, VerifiedSelector, PathBuf), String> {
    build_system_stem(runner, "system-x86-64")
}

/// A system profile's kernel, verified selector and deployment directory.
fn build_system_stem(
    runner: &RecipeCheckRunner,
    stem: &str,
) -> Result<(PathBuf, VerifiedSelector, PathBuf), String> {
    runner.prepare_recipe_target(stem)?;
    let build_out = runner.build_plan(stem)?;
    let system_tree = runner.ladder_out_from(&build_out, stem)?;
    let deployment = system_tree.join("deployment");
    let (bzimage, _, _) = verify_deployment(&deployment)?;
    let selector = verify_selector(&system_tree.join("boot"))?;
    Ok((bzimage, selector, deployment))
}

fn build_persistent_system(
    runner: &RecipeCheckRunner,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    let (bzimage, selector, deployment) = build_system(runner)?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;
    let seccomp_probe = build_td_jail_seccomp_probe(runner)?;
    let identity = RunVolume::generate()?;
    let initramfs =
        provision_selector(runner.admission, &selector, runner.scratch_dir(), &identity)?;
    let volume = runner.scratch_dir().join("system-volume.btrfs");
    create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        VolumeLayout::Basic,
        true,
        &identity,
        Some(&seccomp_probe),
        VolumePurpose::Fixture,
        None,
        None,
        None,
    )?;
    Ok((bzimage, initramfs, volume, btrfs))
}

fn build_td_jail_seccomp_probe(runner: &RecipeCheckRunner) -> Result<PathBuf, String> {
    // Keep the target oracle independent of td-jail-test's host-policy smoke legs.
    runner.prepare_recipe_target("td-jail-seccomp-probe")?;
    let build_out = runner.build_plan("td-jail-seccomp-probe")?;
    let tree = runner.ladder_out_from(&build_out, "td-jail-seccomp-probe")?;
    let probe = tree.join("bin/td-jail-seccomp-probe");
    if !is_executable(&probe) {
        return Err(format!(
            "td-jail-seccomp-probe output is missing executable helper ({})",
            probe.display()
        ));
    }
    Ok(probe)
}

pub(crate) fn build_btrfs_tools(runner: &RecipeCheckRunner) -> Result<(PathBuf, PathBuf), String> {
    runner.prepare_recipe_target("td-btrfs")?;
    let build_out = runner.build_plan("td-btrfs")?;
    let tree = runner.ladder_out_from(&build_out, "td-btrfs")?;
    let mkfs = tree.join("bin/mkfs.btrfs");
    let btrfs = tree.join("bin/td-btrfs");
    for (label, path) in [("mkfs.btrfs", &mkfs), ("td-btrfs", &btrfs)] {
        if !is_executable(path) {
            return Err(format!(
                "td-btrfs output is missing executable {label} ({})",
                path.display()
            ));
        }
    }
    Ok((mkfs, btrfs))
}

/// Build one writable Btrfs image containing a content-addressed deployment and
/// an empty @var subvolume. This is a disposable host-side test fixture; PID 1
/// normalizes @var ownership and modes before exposing it to userspace. The
/// deployment tree's host ownership is inert on its read-only guest mount.
/// Who a volume is for.
///
/// An ENUM rather than another `bool` beside `system_runtime_fixtures`:
/// adjacent same-typed arguments at a call site are the transposition no
/// callee-side test can see, which is the reason the layout binding above is
/// taken whole.
///
/// The distinction is real, not stylistic. A `Fixture` volume is a disposable
/// oracle input on the build host and may carry whatever scaffolding makes an
/// assertion mean something. A `Published` one is handed to strangers, so it
/// carries no scaffolding and leaks nothing about the machine that built it.
/// An `Installation` persists guest writes and gives a local build graph two
/// TiB of sparse virtual capacity; it is never a redistributable template.
/// An `Image` is a `Published` volume sized to fill a disk image's volume
/// partition (`server_image`), whose geometry the caller fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VolumePurpose {
    Fixture,
    Published,
    Installation,
    Image { bytes: u64 },
}

impl VolumePurpose {
    fn volume_bytes(self) -> u64 {
        match self {
            Self::Fixture => PERSISTENT_VOLUME_BYTES,
            Self::Published => PUBLISHED_VOLUME_BYTES,
            Self::Installation => INSTALLATION_VOLUME_BYTES,
            Self::Image { bytes } => bytes,
        }
    }
}

pub(crate) fn create_persistent_volume(
    deployment: &Path,
    mkfs: &Path,
    btrfs: &Path,
    output: &Path,
    identity: &RunVolume,
    purpose: VolumePurpose,
) -> Result<(), String> {
    create_persistent_volume_layout(
        deployment,
        mkfs,
        btrfs,
        output,
        VolumeLayout::Basic,
        false,
        identity,
        None,
        purpose,
        None,
        None,
        None,
    )
    .map(|_| ())
}

/// Publish the source alongside the deployment, without making it a recipe tool.
pub(crate) fn create_release_volume(
    deployment: &Path,
    mkfs: &Path,
    btrfs: &Path,
    output: &Path,
    identity: &RunVolume,
    source: &Path,
) -> Result<(), String> {
    create_persistent_volume_layout(
        deployment,
        mkfs,
        btrfs,
        output,
        VolumeLayout::Basic,
        false,
        identity,
        None,
        if identity.installation {
            VolumePurpose::Installation
        } else {
            VolumePurpose::Published
        },
        Some(source),
        None,
        None,
    )
    .map(|_| ())
}

enum VolumeLayout<'a> {
    Desktop {
        keys: &'a Path,
        admission: &'a Alloc,
    },
    Basic,
    Admin(PathBuf),
    Transactional,
    CorruptCurrent,
    /// `current` a second successful deployment, `previous` the recipe's:
    /// a pair for `deploy-rollback` to choose between.
    Rollback,
}

struct VolumeFixture {
    initial_id: String,
    alternate_id: String,
}

fn persistent_fixture_payload_bytes(
    deployment: &Path,
    copies: u64,
    seccomp_probe: Option<&Path>,
) -> Result<u64, String> {
    let mut payload_bytes = 0u64;
    for name in ["manifest", "bzImage", "initramfs.cpio", "root.erofs"] {
        let path = deployment.join(name);
        let bytes = fs::metadata(&path)
            .map_err(|e| format!("stat persistent fixture payload {}: {e}", path.display()))?
            .len();
        payload_bytes = payload_bytes
            .checked_add(bytes)
            .ok_or_else(|| "persistent fixture payload size overflow".to_string())?;
    }
    let deployment_bytes = payload_bytes
        .checked_mul(copies)
        .ok_or_else(|| "persistent fixture payload size overflow".to_string())?;
    let probe_bytes = match seccomp_probe {
        Some(probe) => fs::metadata(probe)
            .map_err(|e| format!("stat td-jail seccomp probe {}: {e}", probe.display()))?
            .len(),
        None => 0,
    };
    deployment_bytes
        .checked_add(probe_bytes)
        .ok_or_else(|| "persistent fixture payload size overflow".to_string())
}

fn create_persistent_volume_layout(
    deployment: &Path,
    mkfs: &Path,
    btrfs: &Path,
    output: &Path,
    layout: VolumeLayout<'_>,
    system_runtime_fixtures: bool,
    identity: &RunVolume,
    seccomp_probe: Option<&Path>,
    purpose: VolumePurpose,
    source: Option<&Path>,
    account: Option<&crate::checks::provisioned_account::ProvisionedAccount>,
    mut signed_delivery: Option<&mut release_delivery::Delivery>,
) -> Result<VolumeFixture, String> {
    if identity.installation != (purpose == VolumePurpose::Installation) {
        return Err("installation volume and identity must agree".into());
    }
    let manifest = deployment.join("manifest");
    let deployment_id = crate::sha256::sha256_file(&manifest)
        .map_err(|e| format!("hash deployment manifest {}: {e}", manifest.display()))?;
    let copies: u64 = match layout {
        VolumeLayout::Basic | VolumeLayout::Desktop { .. } => 1,
        // Initial/current/previous, repository, verified cache and download.
        VolumeLayout::Admin(_) => 6,
        VolumeLayout::Transactional => 3,
        VolumeLayout::CorruptCurrent | VolumeLayout::Rollback => 2,
    };
    let mut fixture_payload_bytes =
        persistent_fixture_payload_bytes(deployment, copies, seccomp_probe)?;
    if let Some(source) = source {
        fixture_payload_bytes = fixture_payload_bytes
            .checked_add(super::release_source::payload_bytes(source)?)
            .ok_or("persistent volume payload size overflow")?;
    }
    let volume_bytes = purpose.volume_bytes();
    let payload_limit = volume_bytes.saturating_sub(PERSISTENT_VOLUME_HEADROOM);
    if fixture_payload_bytes > payload_limit {
        return Err(format!(
            "persistent volume payloads are {fixture_payload_bytes} bytes, exceeding the \
             {payload_limit}-byte payload limit for the {volume_bytes}-byte volume"
        ));
    }
    let parent = output.parent().ok_or_else(|| {
        format!(
            "persistent volume output has no parent: {}",
            output.display()
        )
    })?;
    let seed = parent.join("persistent-volume-seed");
    match fs::remove_dir_all(&seed) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("remove stale seed {}: {error}", seed.display())),
    }
    match fs::remove_file(output) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("remove stale volume {}: {error}", output.display())),
    }
    let _seed_cleanup = Scratch { dir: seed.clone() };

    populate_persistent_seed(deployment, &seed, &deployment_id, purpose)?;
    if let Some(account) = account {
        account.stage(&seed)?;
    }
    if let Some(source) = source {
        super::release_source::copy_to_volume(source, &seed)?;
    }
    if system_runtime_fixtures {
        stage_root_ssh_refusal_fixture(&seed)?;
    }
    if let Some(probe) = seccomp_probe {
        stage_td_jail_seccomp_probe(&seed, probe)?;
    }
    if let VolumeLayout::Desktop { keys, admission } = &layout {
        update::desktop::stage(admission, keys, &seed)?;
    }
    let alternate_id = match layout {
        VolumeLayout::Admin(fixture) => {
            update::admin::stage(&fixture, &seed)?;
            deployment_id.clone()
        }
        VolumeLayout::Desktop { .. } | VolumeLayout::Basic => deployment_id.clone(),
        VolumeLayout::Transactional => {
            let channel = seed.join(td_boot_protocol::VOLUME_CHANNEL_DIR);
            let candidate = channel.join(td_boot_protocol::CHANNEL_CANDIDATE);
            let id = create_bootable_candidate(deployment, &candidate)?;
            if let Some(delivery) = signed_delivery.as_deref_mut() {
                delivery.materialize(&candidate)?;
            }
            // `td-boot update` refuses a channel, a directory above it, a
            // candidate or a candidate file that others can write, and
            // `--rootdir` copies modes in verbatim, so none is left to the
            // runner's umask.
            pin_update_offer(&seed, &channel, &candidate)?;
            id
        }
        VolumeLayout::CorruptCurrent => {
            let candidate = seed
                .join(td_boot_protocol::VOLUME_CHANNEL_DIR)
                .join("corrupt-candidate");
            let id = create_bootable_candidate(deployment, &candidate)?;
            if let Some(delivery) = signed_delivery.as_deref_mut() {
                delivery.materialize(&candidate)?;
            }
            let installed = seed.join(td_boot_protocol::DEPLOYMENTS_DIR).join(&id);
            fs::rename(&candidate, &installed).map_err(|e| {
                format!(
                    "stage corrupt-current deployment {} -> {}: {e}",
                    candidate.display(),
                    installed.display()
                )
            })?;
            let root = installed.join("root.erofs");
            let mut file = OpenOptions::new()
                .append(true)
                .open(&root)
                .map_err(|e| format!("open corrupt-current payload {}: {e}", root.display()))?;
            file.write_all(b"td-corrupt-current")
                .map_err(|e| format!("corrupt current payload {}: {e}", root.display()))?;
            replace_seed_selector(&seed, "current", &id)?;
            id
        }
        VolumeLayout::Rollback => {
            let candidate = seed
                .join(td_boot_protocol::VOLUME_CHANNEL_DIR)
                .join("rollback-current");
            let id = create_bootable_candidate(deployment, &candidate)?;
            if let Some(delivery) = signed_delivery.as_deref_mut() {
                delivery.materialize(&candidate)?;
            }
            let installed = seed.join(td_boot_protocol::DEPLOYMENTS_DIR).join(&id);
            fs::rename(&candidate, &installed).map_err(|e| {
                format!(
                    "stage rollback current deployment {} -> {}: {e}",
                    candidate.display(),
                    installed.display()
                )
            })?;
            replace_seed_selector(&seed, "current", &id)?;
            id
        }
    };

    // mkfs.btrfs grows this regular-file target to --byte-count; creating it
    // first keeps path and permission failures in this control plane.
    if purpose == VolumePurpose::Installation {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(output)
            .and_then(|file| file.set_permissions(fs::Permissions::from_mode(0o600)))
            .map_err(|e| format!("create private installation volume: {e}"))?;
    } else {
        File::create(output)
            .map_err(|e| format!("create persistent volume {}: {e}", output.display()))?;
    }
    // One identity binds selector and volume for every profile; independent
    // installations and runs draw independent UUIDs.
    let status = identity
        .mkfs_command(mkfs)
        .args(["--rootdir"])
        .arg(&seed)
        .args(["--subvol", "rw:@var", "--byte-count"])
        .arg(volume_bytes.to_string())
        .args(["--uuid", identity.uuid(), "--label", "td-system"])
        .arg(output)
        .status()
        .map_err(|e| format!("spawn {}: {e}", mkfs.display()))?;
    if !status.success() {
        return Err(format!(
            "{} failed ({status}) creating {}",
            mkfs.display(),
            output.display()
        ));
    }
    fs::remove_dir_all(&seed)
        .map_err(|e| format!("remove populated seed {}: {e}", seed.display()))?;
    check_persistent_volume(btrfs, output)?;
    Ok(VolumeFixture {
        initial_id: deployment_id,
        alternate_id,
    })
}

/// Seed the disposable system-boot volume with a loopback root key in the
/// daemon's default persistent AuthorizedKeysFile, which boot health requires
/// the daemon to refuse
/// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch).
/// The private half exists only in this host-side test fixture; the authorization is
/// loopback-restricted, and the guest health probe never rewrites either file.
fn stage_root_ssh_refusal_fixture(seed: &Path) -> Result<(), String> {
    let private = seed.join(ROOT_SSH_REFUSAL_PRIVATE_KEY_PATH);
    let authorized = seed.join(ROOT_SSH_REFUSAL_AUTHORIZED_KEYS_PATH);
    let private_parent = private.parent().ok_or_else(|| {
        format!(
            "root SSH refusal fixture key has no parent: {}",
            private.display()
        )
    })?;
    let authorized_parent = authorized.parent().ok_or_else(|| {
        format!(
            "root SSH refusal fixture authorization has no parent: {}",
            authorized.display()
        )
    })?;
    for (directory, mode) in [
        (seed.join("@var/lib"), 0o755),
        (private_parent.to_path_buf(), 0o755),
        (seed.join("@var/lib/td"), 0o755),
        (authorized_parent.to_path_buf(), 0o700),
    ] {
        fs::create_dir_all(&directory).map_err(|e| {
            format!(
                "create root SSH refusal fixture directory {}: {e}",
                directory.display()
            )
        })?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).map_err(|e| {
            format!(
                "chmod root SSH refusal fixture directory {}: {e}",
                directory.display()
            )
        })?;
    }
    for (path, contents) in [
        (&private, ROOT_SSH_REFUSAL_PRIVATE_KEY),
        (&authorized, ROOT_SSH_REFUSAL_AUTHORIZATION),
    ] {
        fs::write(path, contents)
            .map_err(|e| format!("write root SSH refusal fixture {}: {e}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod root SSH refusal fixture {}: {e}", path.display()))?;
    }
    Ok(())
}

fn stage_td_jail_seccomp_probe(seed: &Path, probe: &Path) -> Result<(), String> {
    if !is_executable(probe) {
        return Err(format!(
            "td-jail seccomp probe is not executable: {}",
            probe.display()
        ));
    }
    let target = seed.join(TD_JAIL_SECCOMP_PROBE_PATH);
    let parent = target.parent().ok_or_else(|| {
        format!(
            "td-jail seccomp probe target has no parent: {}",
            target.display()
        )
    })?;
    for directory in [seed.join("@var/lib"), parent.to_path_buf()] {
        fs::create_dir_all(&directory).map_err(|e| {
            format!(
                "create td-jail seccomp probe directory {}: {e}",
                directory.display()
            )
        })?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).map_err(|e| {
            format!(
                "chmod td-jail seccomp probe directory {}: {e}",
                directory.display()
            )
        })?;
    }
    fs::copy(probe, &target).map_err(|e| {
        format!(
            "stage td-jail seccomp probe {} -> {}: {e}",
            probe.display(),
            target.display()
        )
    })?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod td-jail seccomp probe {}: {e}", target.display()))
}

fn copy_candidate_payload(source: &Path, destination: &Path) -> Result<(), String> {
    let mut input = File::open(source)
        .map_err(|e| format!("open candidate source {}: {e}", source.display()))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| {
            format!(
                "create candidate payload {} from {}: {e}",
                destination.display(),
                source.display()
            )
        })?;
    std::io::copy(&mut input, &mut output).map_err(|e| {
        format!(
            "copy candidate payload {} -> {}: {e}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

/// One run's volume identity: the random UUID that binds a provisioned
/// selector to the volume it boots, drawn per run as `td-install
/// new-volume-uuid` draws one per installation, and how `mkfs.btrfs` records
/// the seed's owner.
pub(crate) struct RunVolume {
    uuid: String,
    /// The builder that maps the seed's owner to guest root while mkfs reads
    /// it; none records the host owner.
    root_owner: Option<PathBuf>,
    /// A private installation, whose volume persists guest writes.
    installation: bool,
}

impl RunVolume {
    pub(crate) fn generate() -> Result<Self, String> {
        let mut bytes = [0u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|e| format!("read /dev/urandom for a volume UUID: {e}"))?;
        Ok(Self {
            uuid: volume_uuid(bytes),
            root_owner: None,
            installation: false,
        })
    }

    /// `generate`, its volume's files guest root's: mkfs runs beneath
    /// `builder userns-private`, as an installation's does, so a guest
    /// reader that requires root's files — the login worker's retained
    /// deployment read, `td-boot update`'s channel — accepts them.
    pub(crate) fn generate_root_owned(builder: PathBuf) -> Result<Self, String> {
        Ok(Self {
            root_owner: Some(builder),
            ..Self::generate()?
        })
    }

    /// One private installation outside the artifact graph, root-owned.
    pub(crate) fn installation(builder: PathBuf) -> Result<Self, String> {
        Ok(Self {
            installation: true,
            ..Self::generate_root_owned(builder)?
        })
    }

    pub(crate) fn uuid(&self) -> &str {
        &self.uuid
    }

    fn mkfs_command(&self, mkfs: &Path) -> Command {
        match &self.root_owner {
            None => Command::new(mkfs),
            Some(builder) => {
                // mkfs records numeric owners. Map the private seed's owner to
                // guest root without host privilege or a first-boot chown.
                let mut command = Command::new(builder);
                command.args(["userns-private", "--"]).arg(mkfs);
                command
            }
        }
    }
}

/// A version-4 UUID's text from 16 random bytes.
fn volume_uuid(bytes: [u8; 16]) -> String {
    let mut uuid = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        let byte = match index {
            6 => (byte & 0x0f) | 0x40,
            8 => (byte & 0x3f) | 0x80,
            _ => *byte,
        };
        uuid.push(char::from(hex_nibble(byte >> 4)));
        uuid.push(char::from(hex_nibble(byte & 0xf)));
    }
    uuid
}

/// Copy the verified selector initramfs into scratch and append this run's
/// volume identity to the copy, returning the path to boot.
///
/// A copy because the verified original is a content-addressed store output,
/// and because `verify_selector` has already checked it against its own
/// manifest — appending before that check would invalidate it, and appending
/// after is what makes the boot artifact this run's rather than the recipe's.
pub(crate) fn provision_selector(
    admission: &Alloc,
    selector: &VerifiedSelector,
    destination_dir: &Path,
    identity: &RunVolume,
) -> Result<PathBuf, String> {
    provision_selector_as(
        admission,
        selector,
        destination_dir,
        SelectorRole::Installed(identity.uuid()),
    )
}

/// Stage the stock selector, as root.erofs carries it at
/// `SELECTOR_TEMPLATE_PATH`, at `media_input`: no volume identity. The live
/// installer's `td-install prepare-selector` appends one, so an installed boot
/// proves the identity that command appended rather than one this host baked
/// in. The one sanctioned bare copy, and written only where
/// the media writer reads its inputs: no path to it is returned, so it cannot
/// be handed to a boot.
pub(crate) fn stage_stock_selector_template(
    selector: &VerifiedSelector,
    media_input: &Path,
) -> Result<(), String> {
    efi::copy_input(&selector.0, media_input)
}

/// Install media boot the deployment they carry (td-install/MEDIA.md "Live
/// boot"): the live marker, and no volume identity.
pub(crate) fn provision_live_selector(
    admission: &Alloc,
    selector: &VerifiedSelector,
    destination_dir: &Path,
) -> Result<PathBuf, String> {
    provision_selector_as(admission, selector, destination_dir, SelectorRole::Live)
}

/// What a provisioned selector boots.
#[derive(Clone, Copy)]
enum SelectorRole<'a> {
    /// The installed volume with this UUID.
    Installed(&'a str),
    /// The deployment on the install medium it booted from.
    Live,
}

fn provision_selector_as(
    admission: &Alloc,
    selector: &VerifiedSelector,
    destination_dir: &Path,
    role: SelectorRole,
) -> Result<PathBuf, String> {
    let filename = match role {
        SelectorRole::Installed(_) => "selector-initramfs-trusted.cpio",
        SelectorRole::Live => "selector-initramfs-live.cpio",
    };
    let provisioned = fixture_path(admission, destination_dir, filename)?;
    let archive = selector_identity_archive(admission, role)?;
    match fs::remove_file(&provisioned) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(td_engine::allocation::format_in(
                admission,
                format_args!(
                    "remove stale provisioned selector {}: {error}",
                    provisioned.display()
                ),
            )
            .unwrap_or_default())
        }
    }
    let copied = fs::copy(&selector.0, &provisioned).map_err(|e| {
        td_engine::allocation::format_in(
            admission,
            format_args!(
                "copy selector {} -> {}: {e}",
                selector.0.display(),
                provisioned.display()
            ),
        )
        .unwrap_or_default()
    });
    if let Err(error) =
        copied.and_then(|_| append_selector_archive(admission, &provisioned, &archive))
    {
        let _ = fs::remove_file(&provisioned);
        return Err(error);
    }
    Ok(provisioned)
}

/// Append the volume UUID or the live marker as a concatenated cpio archive.
///
/// The alignment is the whole of this function's correctness and is NOT
/// backstopped by the kernel. A misaligned appendix makes `do_reset` error
/// `broken padding`, and because td's initramfs is an initrd whose base
/// archive carries `/init`, that error only logs (`KERN_INFO`, with a copy of
/// the initrd left in rootfs as `/initrd.image`, since `CONFIG_BLK_DEV_RAM` is
/// on) and the boot CONTINUES with the identity absent
/// (`init/initramfs.c:735-742`, `init/main.c:1687-1694`). Nothing
/// downstream reports it, so the padding here is the only thing between a run
/// and a selector that boots without its volume identity or live marker.
///
/// The directory entries are emitted rather than assumed: neither phase of
/// `build_initramfs_spec` creates `/etc`, and a missing parent is silent too —
/// `filp_open` failing is `return 0` (`init/initramfs.c:394-396`).
fn append_selector_archive(
    admission: &Alloc,
    initramfs: &Path,
    archive: &[u8],
) -> Result<(), String> {
    // The caller's copy came from a store output, and `fs::copy` preserves the
    // source's mode — which `copy_canonical` fixed at 0444 for a non-executable
    // file (`builder/src/main.rs:806-807`). So the copy is read-only and the
    // append below is EACCES for any non-root runner. Widened here rather than
    // at each caller because callers copy, and because a private scratch
    // file is the only thing this is ever handed.
    let info = fs::metadata(initramfs).map_err(|e| {
        td_engine::allocation::format_in(
            admission,
            format_args!("stat staged initramfs {}: {e}", initramfs.display()),
        )
        .unwrap_or_default()
    })?;
    let mode = info.permissions().mode();
    fs::set_permissions(initramfs, fs::Permissions::from_mode(mode | 0o200)).map_err(|e| {
        td_engine::allocation::format_in(
            admission,
            format_args!(
                "make the staged initramfs {} writable: {e}",
                initramfs.display()
            ),
        )
        .unwrap_or_default()
    })?;
    let length = usize::try_from(info.len())
        .map_err(|e| native_console::error(admission, "initramfs length", e))?;
    append_initramfs(admission, initramfs, length, archive)
}

fn selector_identity_archive(admission: &Alloc, role: SelectorRole) -> Result<Vec<u8>, String> {
    use td_engine::cpio::{Entry, Kind};
    let mut uuid_line = [0; 36 + 1];
    let (path, bytes): (&str, &[u8]) = match role {
        SelectorRole::Installed(uuid) => {
            let line = td_engine::allocation::format_into(&mut uuid_line, format_args!("{uuid}\n"))
                .map_err(|_| String::new())?;
            (td_boot_protocol::VOLUME_UUID_PATH, line.as_bytes())
        }
        SelectorRole::Live => (
            td_boot_protocol::LIVE_MEDIA_MARKER_PATH,
            td_boot_protocol::LIVE_MEDIA_MARKER,
        ),
    };
    let mut parents = path_parents(path);
    let (Some(top), Some(subdir), None) = (parents.next(), parents.next(), parents.next()) else {
        return Err(native_console::error(
            admission,
            "unexpected selector path",
            path,
        ));
    };
    let dir = |name| Entry {
        name,
        mode: 0o755,
        kind: Kind::Directory,
    };
    fixture_archive(
        admission,
        &[
            dir(top),
            dir(subdir),
            Entry {
                name: path,
                mode: 0o644,
                kind: Kind::File(bytes),
            },
        ],
    )
}

fn append_initramfs(
    admission: &Alloc,
    path: &Path,
    length: usize,
    archive: &[u8],
) -> Result<(), String> {
    append_archive(path, length, archive).map_err(|e| {
        td_engine::allocation::format_in(
            admission,
            format_args!("append archive to {}: {e}", path.display()),
        )
        .unwrap_or_default()
    })
}

fn fixture_archive(
    admission: &Alloc,
    entries: &[td_engine::cpio::Entry<'_>],
) -> Result<Vec<u8>, String> {
    td_engine::cpio::build_prefixed(&[], entries, |bytes| {
        td_engine::allocation::with_capacity_in(admission, bytes).map_err(|_| String::new())
    })
}

fn append_archive(path: &Path, length: usize, archive: &[u8]) -> std::io::Result<()> {
    let padding = [0; 4]
        .get(..td_engine::cpio::alignment_padding(length))
        .ok_or(std::io::ErrorKind::InvalidData)?;
    OpenOptions::new()
        .append(true)
        .open(path)
        .and_then(|mut output| {
            output.write_all(padding)?;
            output.write_all(archive)
        })
}

fn fixture_path(
    admission: &td_engine::allocation::Alloc,
    parent: &Path,
    name: &str,
) -> Result<PathBuf, String> {
    use td_engine::allocation;
    let parent = parent.as_os_str().as_bytes();
    let separator = !parent.is_empty() && !parent.ends_with(b"/") && !name.is_empty();
    let size = parent
        .len()
        .checked_add(usize::from(separator))
        .and_then(|size| size.checked_add(name.len()))
        .ok_or_else(String::new)?;
    let mut bytes = allocation::with_capacity_in(admission, size).map_err(|_| String::new())?;
    allocation::extend_from_slice_in(admission, &mut bytes, parent).map_err(|_| String::new())?;
    if separator {
        allocation::push_in(admission, &mut bytes, b'/').map_err(|_| String::new())?;
    }
    allocation::extend_from_slice_in(admission, &mut bytes, name.as_bytes())
        .map_err(|_| String::new())?;
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

/// Every proper directory prefix of `path`, shallowest first.
///
/// Derived from the path rather than written beside it, so moving a member
/// cannot leave the parent list behind — which the kernel would report by
/// creating nothing at all.
fn path_parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .filter_map(move |(at, _)| path.get(..at))
}

fn create_bootable_candidate(deployment: &Path, destination: &Path) -> Result<String, String> {
    fs::create_dir_all(destination)
        .map_err(|e| format!("create candidate directory {}: {e}", destination.display()))?;
    for name in ["bzImage", "initramfs.cpio", "root.erofs"] {
        copy_candidate_payload(&deployment.join(name), &destination.join(name))?;
    }
    let initramfs = destination.join("initramfs.cpio");
    let mut padding = OpenOptions::new()
        .append(true)
        .open(&initramfs)
        .map_err(|e| format!("open candidate initramfs {}: {e}", initramfs.display()))?;
    padding
        .write_all(&[0u8; 4])
        .map_err(|e| format!("pad candidate initramfs {}: {e}", initramfs.display()))?;

    let kernel_digest = crate::sha256::sha256_file(&destination.join("bzImage"))
        .map_err(|e| format!("hash candidate bzImage: {e}"))?;
    let initramfs_digest = crate::sha256::sha256_file(&initramfs)
        .map_err(|e| format!("hash candidate initramfs: {e}"))?;
    let root_digest = crate::sha256::sha256_file(&destination.join("root.erofs"))
        .map_err(|e| format!("hash candidate root.erofs: {e}"))?;
    let manifest = format!(
        "td-deployment-v1\n{kernel_digest}  bzImage\n{initramfs_digest}  initramfs.cpio\n\
         {root_digest}  root.erofs\n"
    );
    fs::write(destination.join("manifest"), manifest)
        .map_err(|e| format!("write candidate manifest {}: {e}", destination.display()))?;
    verify_deployment(destination)?;
    crate::sha256::sha256_file(&destination.join("manifest"))
        .map_err(|e| format!("hash candidate manifest {}: {e}", destination.display()))
}

fn hex_nibble(value: u8) -> u8 {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    *DIGITS.get(value as usize).unwrap_or(&b'0')
}

fn replace_seed_selector(seed: &Path, slot: &str, deployment_id: &str) -> Result<(), String> {
    let selector = seed.join(td_boot_protocol::BOOT_DIR).join(slot);
    fs::remove_file(&selector)
        .map_err(|e| format!("remove fixture {slot} selector {}: {e}", selector.display()))?;
    symlink(
        format!("{}{deployment_id}", td_boot_protocol::SELECTOR_PREFIX),
        &selector,
    )
    .map_err(|e| {
        format!(
            "replace fixture {slot} selector {}: {e}",
            selector.display()
        )
    })
}

fn populate_persistent_seed(
    deployment: &Path,
    seed: &Path,
    deployment_id: &str,
    purpose: VolumePurpose,
) -> Result<(), String> {
    let installed = seed
        .join(td_boot_protocol::DEPLOYMENTS_DIR)
        .join(deployment_id);
    fs::create_dir_all(&installed)
        .map_err(|e| format!("create deployment dir {}: {e}", installed.display()))?;
    fs::create_dir_all(seed.join(td_boot_protocol::BOOT_DIR))
        .map_err(|e| format!("create boot selector dir: {e}"))?;
    fs::create_dir_all(seed.join("@var")).map_err(|e| format!("create @var seed dir: {e}"))?;
    for name in ["bzImage", "initramfs.cpio", "root.erofs", "manifest"] {
        let source = deployment.join(name);
        let target = installed.join(name);
        link_or_copy(&source, &target)?;
    }
    if purpose == VolumePurpose::Fixture {
        stage_idle_channel(seed)?;
    }
    for slot in ["current", "previous"] {
        let link = seed.join(td_boot_protocol::BOOT_DIR).join(slot);
        symlink(
            format!("{}{deployment_id}", td_boot_protocol::SELECTOR_PREFIX),
            &link,
        )
        .map_err(|e| format!("create {} selector {}: {e}", slot, link.display()))?;
    }
    Ok(())
}

/// The idle channel is a DIRECTORY and stays empty; `update` must read it as
/// nothing to do rather than as a fault. Its mode, and those of the volume
/// root and `td/` above it, are pinned because `mkfs.btrfs --rootdir` copies
/// them in verbatim and `td-boot update` refuses a channel, or a directory
/// above it, that anyone but its owner can write.
///
/// Fixture-only. `td/incoming-idle` is not a path any real deployment has:
/// only the boot oracle names it, to prove `td-boot update` reads an empty
/// channel as nothing to do. A published volume carrying it would be shipping
/// the test's furniture to strangers.
fn stage_idle_channel(seed: &Path) -> Result<(), String> {
    let idle = seed.join(td_recipe::shared::DEPLOY_IDLE_CHANNEL);
    fs::create_dir_all(&idle)
        .map_err(|e| format!("create fixture idle channel {}: {e}", idle.display()))?;
    for path in [seed.to_path_buf(), seed.join("td"), idle] {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod fixture idle channel {}: {e}", path.display()))?;
    }
    Ok(())
}

/// The seed's volume root, `td/`, the channel and the candidate at 0755,
/// and the candidate's four files at 0644: what `td-boot update` admits.
fn pin_update_offer(seed: &Path, channel: &Path, candidate: &Path) -> Result<(), String> {
    let td = seed.join("td");
    for (path, mode) in [
        (seed.to_path_buf(), 0o755),
        (td, 0o755),
        (channel.to_path_buf(), 0o755),
        (candidate.to_path_buf(), 0o755),
        (candidate.join("manifest"), 0o644),
        (candidate.join("bzImage"), 0o644),
        (candidate.join("initramfs.cpio"), 0o644),
        (candidate.join("root.erofs"), 0o644),
    ] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod fixture update offer {}: {e}", path.display()))?;
    }
    Ok(())
}

fn link_or_copy(source: &Path, target: &Path) -> Result<(), String> {
    if fs::hard_link(source, target).is_ok() {
        return Ok(());
    }
    fs::copy(source, target).map_err(|e| {
        format!(
            "stage deployment payload {} -> {}: {e}",
            source.display(),
            target.display()
        )
    })?;
    Ok(())
}

pub(crate) fn check_persistent_volume(btrfs: &Path, output: &Path) -> Result<(), String> {
    let status = Command::new(btrfs)
        .arg("check")
        .arg(output)
        .status()
        .map_err(|e| format!("spawn {} check: {e}", btrfs.display()))?;
    if !status.success() {
        return Err(format!(
            "{} check failed ({status}) for {}",
            btrfs.display(),
            output.display()
        ));
    }
    Ok(())
}

/// Build a tiny probe erofs image with the control-plane `td-builder mkfs-erofs`
/// writer (#548): a rootfs holding duplicate copies of the sentinel the guest `/init` reads
/// back. Returns the image path (raw erofs bytes) to attach as a virtio-blk disk.
/// The caller owns a fresh directory for both the rootfs and the disk.
fn build_probe_image(runner: &RecipeCheckRunner, scratch: &Path) -> Result<PathBuf, String> {
    let root = scratch.join("erofs-probe-root");
    fs::create_dir(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
    let sentinel = root.join(EROFS_PROBE_SENTINEL);
    // Write the shared content token (trailing newline is fine — the guest reads it
    // via `$(cat …)`, which strips it before the string compare). Reading this exact
    // token back in the guest is what makes EROFS_MARKER a DATA-read proof, not just
    // an inode-exists check.
    fs::write(&sentinel, format!("{EROFS_PROBE_CONTENT}\n"))
        .map_err(|e| format!("write {}: {e}", sentinel.display()))?;

    // Sort the source copy before the sentinel: the guest reads a second inode
    // whose compressed extent points back to the first copy's physical bytes.
    fs::copy(&sentinel, root.join("000-shared-source"))
        .map_err(|e| format!("copy EROFS sharing probe: {e}"))?;

    let img = scratch.join("erofs-probe.img");
    // `td-builder mkfs-erofs ROOTFS-DIR OUT.img` — a control-plane capability (never
    // on a recipe PATH). builder_command() carries the runner's builder provenance.
    let status = runner
        .builder_command()
        .arg("mkfs-erofs")
        .arg(&root)
        .arg(&img)
        .status()
        .map_err(|e| format!("spawn td-builder mkfs-erofs: {e}"))?;
    if !status.success() {
        return Err(format!(
            "td-builder mkfs-erofs failed ({status}) building the probe erofs image from {}",
            root.display()
        ));
    }
    if !img.is_file() {
        return Err(format!(
            "td-builder mkfs-erofs reported success but did not produce {}",
            img.display()
        ));
    }
    Ok(img)
}

/// Locate host `qemu-system-x86_64` (a control-plane test tool; see module doc).
/// Search PATH first, then the standard host locations. Fail loudly if absent so
/// the tool is known to require it rather than green-washing the boot.
pub(crate) fn find_qemu() -> Result<String, String> {
    const NAME: &str = "qemu-system-x86_64";
    find_qemu_tool(NAME).ok_or_else(|| {
        format!(
            "{NAME} not found on PATH or the standard host locations — the linux-x86-64 qemu boot \
             tool requires host qemu as a control-plane test tool (run outside the sandbox)"
        )
    })
}

/// Locate one program from the host qemu installation: `PATH` first, then the
/// standard host locations for a bare `PATH`.
///
/// `Option`, not `Result`, because the two callers disagree about what absence
/// MEANS. A missing `qemu-system-x86_64` ends a boot, and `find_qemu` turns
/// this into that error. A missing `qemu-img` only costs a bundle its qcow2
/// compression, so `checks/bundle.rs` reports the fallback and carries on —
/// an error string here would have to be discarded to do that.
pub(crate) fn find_qemu_tool(name: &str) -> Option<String> {
    if let Ok(path) = env::var("PATH") {
        for dir in path.split(':').filter(|d| !d.is_empty()) {
            let cand = Path::new(dir).join(name);
            if is_executable(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    for dir in [
        "/run/current-system/profile/bin",
        "/usr/bin",
        "/usr/local/bin",
        "/bin",
    ] {
        let cand = Path::new(dir).join(name);
        if is_executable(&cand) {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// Wall-clock ceiling, overridable via `TD_QEMU_BOOT_TIMEOUT_SECS` (a positive
/// integer; anything unparsable or zero falls back to the default).
fn boot_timeout() -> Duration {
    parse_timeout(env::var("TD_QEMU_BOOT_TIMEOUT_SECS").ok())
}

fn guest_success_wait_secs(timeout: Duration) -> u64 {
    timeout
        .as_secs()
        .saturating_sub(GUEST_WAIT_MARGIN_SECS)
        .max(1)
}

fn autotest_wait_token(timeout: Duration) -> String {
    format!(
        "{}{}",
        td_recipe::shared::BOOT_SUCCESS_WAIT_CMDLINE_PREFIX,
        guest_success_wait_secs(timeout)
    )
}

/// Pure parser behind `boot_timeout` (unit-tested without mutating process env):
/// a positive integer wins; anything unparsable, zero, or absent → the default.
fn parse_timeout(raw: Option<String>) -> Duration {
    let secs = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_BOOT_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

#[derive(Clone, Copy)]
enum SectorSize {
    Bytes512,
    Bytes4096,
}

impl SectorSize {
    fn bytes(self) -> u64 {
        match self {
            Self::Bytes512 => 512,
            Self::Bytes4096 => 4096,
        }
    }

    fn device_suffix(self) -> &'static str {
        match self {
            Self::Bytes512 => "",
            Self::Bytes4096 => ",logical_block_size=4096,physical_block_size=4096",
        }
    }
}

#[derive(Clone, Copy)]
enum DiskBus {
    Virtio,
    Ahci,
    Nvme,
}

impl DiskBus {
    fn name(self, reordered: bool) -> &'static str {
        match (self, reordered) {
            (Self::Virtio, false) => "vda",
            (Self::Virtio, true) => "vdb",
            (Self::Ahci, false) => "sda",
            (Self::Ahci, true) => "sdb",
            (Self::Nvme, false) => "nvme0n1",
            (Self::Nvme, true) => "nvme1n1",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Virtio => "virtio",
            Self::Ahci => "ahci",
            Self::Nvme => "nvme",
        }
    }

    fn attach(
        self,
        command: &mut Command,
        drive: &str,
        serial: &str,
        boot_index: Option<u8>,
        sector_size: SectorSize,
    ) -> Result<(), String> {
        // Only td-vmm presents AHCI and NVMe installation targets.
        if !matches!(self, Self::Virtio) {
            return Err("AHCI and NVMe installation targets require td-vmm".into());
        }
        let prefix = crate::checks::vm_profile::DISK_DEVICE
            .strip_suffix(crate::checks::vm_profile::DRIVE_ID)
            .ok_or("VM disk device must end with its drive ID")?;
        let mut device = format!("{prefix}{drive}");
        device.push_str(&format!(",serial={serial}"));
        if let Some(index) = boot_index {
            device.push_str(&format!(",bootindex={index}"));
        }
        device.push_str(sector_size.device_suffix());
        command.arg("-device").arg(device);
        Ok(())
    }
}

fn partition_name(disk: &str, number: u64) -> String {
    let separator = if disk.as_bytes().last().is_some_and(u8::is_ascii_digit) {
        "p"
    } else {
        ""
    };
    format!("{disk}{separator}{number}")
}

/// A raw disk attachment; ordinary plans retain virtio and 512-byte geometry.
struct BootDisk<'a> {
    path: &'a Path,
    read_only: bool,
    sector_size: SectorSize,
    bus: DiskBus,
}

impl<'a> BootDisk<'a> {
    fn new(path: &'a Path, read_only: bool) -> Self {
        Self {
            path,
            read_only,
            sector_size: SectorSize::Bytes512,
            bus: DiskBus::Virtio,
        }
    }
}

/// The per-mode boot parameters — everything that differs between the diskless kernel
/// boot, the erofs-probe boot, and the two-stage system boot. Grouped into one struct so
/// `boot` keeps a small, self-documenting signature: named fields at the call site
/// (`kill_on_marker: false`) beat positional bools/strings.
struct BootPlan<'a> {
    /// A raw disk image, or none for diskless. Ordinary plans use virtio;
    /// installation fixtures may select AHCI or NVMe.
    /// Probe EROFS images are read-only; system volumes allow @var writes.
    disk: Option<BootDisk<'a>>,
    /// Guest RAM in MiB (qemu `-m`). Diskless/probe and standalone kexec boots use
    /// smaller fixed plans; system boots use `SYSTEM_GUEST_MEMORY_MIB` so repeated
    /// selector handoffs retain room after the deployment populates the page cache.
    mem: &'a str,
    /// The ttyS0 line whose appearance means the boot reached its target state; lets the
    /// boot modes key on different lines (userland vs. read-only-erofs vs. greeter).
    target_marker: &'a str,
    /// `true`: kill qemu the instant the marker appears — the marker IS the end (the
    /// diskless and erofs-probe modes). `false`: latch the marker but let the guest run to
    /// its OWN power-off, so `exited_clean` records a clean shutdown (the two-stage
    /// `qemu-boot-system` mode, whose success includes "exit powers off"). Either way the
    /// boot is bounded by the wall-clock ceiling and the flood guard.
    kill_on_marker: bool,
    /// Extra kernel cmdline appended after the base (empty for none) — `qemu-boot-system`
    /// passes the autotest token so the greeter self-exits headlessly.
    extra_append: &'a str,
    /// `true`: attach a qemu user-mode (SLIRP) NIC on virtio-net-pci instead of `-nic
    /// none`, so the guest's td-netd can DHCP, resolve, and reach a host — the
    /// `qemu-boot-net` mode, whose evidence is public reachability. A boot that
    /// starts the system's applications gets the same NIC for the host's feed
    /// (`feed::serves`) whatever this says; any other boot is offline.
    user_net: bool,
    /// Attach the exact HDA playback device the system audio service owns.
    audio: bool,
    /// Ask the bounded QMP controller to inject the first boot's staged
    /// Firefox keyboard, tablet, wheel, and outside-click sequence, its
    /// volume keys stepping down from the level named.
    physical_input: Option<VolumeFrom>,
    /// Record and validate the physical Firefox WebAudio path. The separate
    /// audit workload remains real physical input but uses the host-silent
    /// backend so audit scheduling cannot invalidate the HDA timing oracle.
    capture_firefox_audio: bool,
    /// Two native playback captures (`AudioSwitch`).
    audio_switch: Option<AudioSwitch<'a>>,
    /// Private swtpm control socket; never a host TPM passthrough.
    tpm_socket: Option<&'a Path>,
    /// A file QEMU writes the guest's virtio serial port named
    /// `ORACLE_SIDE_PORT` to: a channel only the oracle reads, never the
    /// console, and one firmware does not write to as it does every ISA
    /// serial port. The file must not exist yet.
    side_channel: Option<&'a Path>,
    /// What the display must come to show once the target marker is seen; a
    /// marker kill waits for it, and a boot that ends without it fails.
    screen: Option<ScreenExpect<'a>>,
    /// Command lines to type into the serial login shell once the marker
    /// and the greeter are seen; a marker kill waits for every report, and
    /// a boot that ends without them fails.
    shell: Option<&'a [serial_shell::ShellStep]>,
    /// Typed at console prompts as they arrive, over the same serial
    /// socket the shell uses; the marker kill waits for the last.
    answers: Option<&'a serial_shell::ConsoleAnswers<'a>>,
    /// The marker is a power cut: poll at `CUT_POLL` to catch short
    /// metadata commit windows, rather than at the ordinary interval.
    cut: bool,
    /// A path, which must not exist yet, for QEMU to write the whole raw
    /// console to instead of the boot's scratch, so that it outlives the
    /// boot for a caller that must scan every byte. The caller removes it.
    keep_console: Option<&'a Path>,
    /// Display checks the guest asks for on its console and waits for on
    /// ttyS0 (`guest_screens`); a boot that ends before the last fails.
    screens: Option<&'a guest_screens::GuestScreens<'a>>,
    /// The display device and keyboard the machine has.
    devices: Devices,
}

/// The display device and keyboard a boot attaches. Under td-vmm the
/// display is `--screen` (a VBE framebuffer firmware takes as its GOP) and
/// the keyboard `--keyboard` (the i8042 controller's keyboard); without
/// them the machine has no framebuffer, or no controller answering its
/// ports. A qemu boot always has both: virtio-vga and q35's or pc's
/// i8042.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Devices {
    display: bool,
    keyboard: bool,
}

impl Devices {
    const NONE: Self = Self {
        display: false,
        keyboard: false,
    };
    const ALL: Self = Self {
        display: true,
        keyboard: true,
    };
}

/// A capture the display must come to show: what it is, and the check of
/// a 1280x800 capture's RGB pixels.
#[derive(Clone, Copy)]
struct ScreenExpect<'a> {
    what: &'a str,
    check: &'a dyn Fn(&[u8]) -> Result<bool, String>,
}

/// How long the display may take to show what a plan expects after its
/// marker, and how often it is captured meanwhile.
const SCREEN_TIMEOUT: Duration = Duration::from_secs(120);
const SCREEN_INTERVAL: Duration = Duration::from_secs(1);

/// Captures the display through QMP, once the boot reached its marker,
/// until the plan's check accepts a capture.
struct ScreenWatch<'a> {
    native: bool,
    frame: Vec<u8>,
    expect: ScreenExpect<'a>,
    path: PathBuf,
    capture: PathBuf,
    qmp: Option<Qmp>,
    next: Option<Instant>,
    until: Option<Instant>,
    seen: bool,
    /// Why the latest capture could not be judged, if it could not.
    failed: Option<String>,
}

impl<'a> ScreenWatch<'a> {
    fn new(expect: ScreenExpect<'a>, path: PathBuf) -> Self {
        let capture = path.with_file_name("screen.ppm");
        Self {
            native: false,
            capture,
            ..Self::native(expect, path)
        }
    }

    fn native(expect: ScreenExpect<'a>, path: PathBuf) -> Self {
        Self {
            native: true,
            frame: Vec::new(),
            expect,
            path,
            capture: PathBuf::new(),
            qmp: None,
            next: None,
            until: None,
            seen: false,
            failed: None,
        }
    }

    /// At most one capture per call, once `target` is seen. A capture that
    /// fails or differs is retried until the deadline, so a display still
    /// settling is not yet a failure, and a QEMU that died meanwhile is
    /// reported by its exit rather than by its socket.
    fn poll(&mut self, admission: &Alloc, target: bool) -> Result<(), String> {
        if self.seen || !target {
            return Ok(());
        }
        let now = Instant::now();
        let until = match self.until {
            Some(until) => until,
            None => {
                let until = now
                    .checked_add(SCREEN_TIMEOUT)
                    .ok_or("screen deadline overflow")?;
                self.until = Some(until);
                until
            }
        };
        if now >= until {
            let (prefix, detail) = self.failure();
            return Err(td_engine::allocation::format_in(
                admission,
                format_args!(
                    "the display did not show {} within {}s of the marker{prefix}{detail}",
                    self.expect.what,
                    SCREEN_TIMEOUT.as_secs(),
                ),
            )
            .unwrap_or_else(|_| self.failed.take().unwrap_or_default()));
        }
        if self.next.is_some_and(|next| now < next) {
            return Ok(());
        }
        if self.native {
            native_console::frame_storage(admission, &mut self.frame)?;
        }
        self.next = now.checked_add(SCREEN_INTERVAL);
        match self.capture_matches(admission, until) {
            // Only a capture judged within the deadline counts.
            Ok(matched) => {
                self.seen = matched && Instant::now() < until;
                if self.seen {
                    self.frame = Vec::new();
                }
                self.failed = None;
            }
            Err(error) => {
                self.qmp = None;
                if !error.is_empty() {
                    self.failed = Some(error);
                }
            }
        }
        Ok(())
    }

    /// One capture, its QMP I/O bounded by the watch's own deadline.
    fn capture_matches(&mut self, admission: &Alloc, until: Instant) -> Result<bool, String> {
        let deadline = qmp_deadline(QMP_IO_TIMEOUT)?.min(until);
        if self.native {
            native_console::read_frame(admission, &self.path, deadline, &mut self.frame)?;
            return (self.expect.check)(update::ppm(&self.frame)?);
        }
        if self.qmp.is_none() {
            self.qmp = Some(Qmp::connect_until(&self.path, deadline)?);
        }
        let filename = qmp_json_path(&self.capture)?;
        self.qmp
            .as_mut()
            .ok_or("QMP controller disappeared before the screen capture")?
            .exchange_until(
                &format!(
                    "{{\"execute\":\"screendump\",\"arguments\":{{\"filename\":{filename}}}}}"
                ),
                deadline,
            )
            .map_err(|error| format!("capture the display: {error}"))?;
        let capture = update::read_capture(&self.capture)?;
        (self.expect.check)(update::ppm(&capture)?)
    }

    /// The latest capture's failure, as a clause, if it failed.
    fn failure(&self) -> (&str, &str) {
        self.failed
            .as_deref()
            .map(|error| ("; its last capture failed: ", error))
            .unwrap_or_default()
    }
}

/// Boot `bzImage` + `initramfs` under qemu per `plan` (see `BootPlan`), capturing ttyS0 to
/// a FILE (never a pipe: a pipe would deadlock if the kernel log outran the buffer while we
/// poll). The console is read INCREMENTALLY into a bounded rolling buffer — decoded lossily
/// so a non-UTF-8 serial byte can't empty the capture, and trimmed to the last CAP bytes so
/// a flooding boot can't balloon memory or make the poll quadratic.
fn boot(
    admission: &Alloc,
    qemu: &str,
    bzimage: &Path,
    initramfs: &Path,
    plan: BootPlan<'_>,
    scratch_base: &Path,
) -> Result<BootResult, String> {
    boot_with_timeout(
        admission,
        qemu,
        bzimage,
        initramfs,
        plan,
        scratch_base,
        boot_timeout(),
    )
}

#[derive(Clone, Copy)]
enum FirmwareAttachment {
    /// The ordinary disk carries the native installer fixture serial.
    InstalledFixture,
    /// A private decoy precedes the installed disk on the same bus.
    InstalledFixtureReordered,
    Optical,
    /// td-vmm's SATA packet drive on its own AHCI adapter holds the medium.
    SataOptical,
    Usb,
    NativeRawSource,
}

/// Firmware reads its kernel/initrd from the disk carried by BootPlan.
#[derive(Clone, Copy)]
enum BootSource<'a> {
    Direct {
        kernel: &'a Path,
        initramfs: &'a Path,
    },
    DirectReordered {
        kernel: &'a Path,
        initramfs: &'a Path,
    },
    /// A direct boot on a q35 machine whose ACPI offers suspend to RAM
    /// (`ICH9-LPC.disable_s3=0`), for a guest that QMP `system_wakeup`
    /// wakes.
    Suspendable {
        kernel: &'a Path,
        initramfs: &'a Path,
    },
    Firmware {
        code: &'a Path,
        vars: &'a Path,
        attachment: FirmwareAttachment,
        installation_target: Option<&'a install::TargetDisk>,
    },
    /// A live medium booted through firmware as USB mass storage, its tokens
    /// in a boot entry written into the boot's own copy of the `vars`
    /// template; a disposable target disk follows it and `script` drives
    /// the wizard.
    LiveSetup {
        code: &'a Path,
        vars: &'a Path,
        target: &'a install::TargetDisk,
        script: &'a [setup_input::SetupStep],
    },
}

fn boot_with_timeout(
    admission: &Alloc,
    qemu: &str,
    bzimage: &Path,
    initramfs: &Path,
    plan: BootPlan<'_>,
    scratch_base: &Path,
    timeout: Duration,
) -> Result<BootResult, String> {
    boot_source(
        admission,
        qemu,
        BootSource::Direct {
            kernel: bzimage,
            initramfs,
        },
        plan,
        scratch_base,
        timeout,
    )
}

fn validate_writable_fixture_image(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("inspect writable installer fixture image: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(
            "writable installer fixture requires a regular image, not a link or device".into(),
        );
    }
    Ok(())
}

/// Say once per process which accelerator the boots use (`accel::describe`).
fn announce_accel(accel: &crate::checks::accel::AccelPlan) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    println!("   [qemu] {}", crate::checks::accel::describe(accel));
}

fn boot_source(
    admission: &Alloc,
    qemu: &str,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    scratch_base: &Path,
    timeout: Duration,
) -> Result<BootResult, String> {
    if matches!(source, BootSource::Firmware { .. })
        && (!plan.extra_append.is_empty() || plan.disk.is_none())
    {
        return Err("firmware boot requires a disk and cannot inject a command line".into());
    }
    if matches!(source, BootSource::DirectReordered { .. }) && plan.disk.is_none() {
        return Err("reordered direct boot requires a destination disk".into());
    }
    if matches!(
        source,
        BootSource::Firmware {
            attachment: FirmwareAttachment::Optical | FirmwareAttachment::Usb,
            ..
        }
    ) && plan.disk.as_ref().is_some_and(|disk| !disk.read_only)
    {
        return Err("optical and USB media oracles require read-only disks".into());
    }
    if matches!(
        source,
        BootSource::Firmware {
            installation_target: Some(_),
            attachment: FirmwareAttachment::InstalledFixture,
            ..
        }
    ) {
        return Err("an installation target requires optical or USB source media".into());
    }
    if matches!(
        source,
        BootSource::Firmware {
            attachment: FirmwareAttachment::NativeRawSource | FirmwareAttachment::SataOptical,
            ..
        }
    ) {
        return Err("raw and SATA packet installer media require td-vmm".into());
    }
    validate_boot_plan_tokens(plan.extra_append)?;
    // Only td-vmm's boot presses the open-with card's key; a QEMU boot asked
    // for the PDF open evidence would leave its card waiting for a person.
    if plan
        .extra_append
        .split_ascii_whitespace()
        .any(|token| token == PDF_OPEN_CMDLINE_TOKEN)
    {
        return Err("the PDF open evidence requires td-vmm".into());
    }
    let setup_input = plan
        .extra_append
        .split_ascii_whitespace()
        .any(|token| token == SETUP_INPUT_CMDLINE_TOKEN);
    if setup_input != matches!(source, BootSource::LiveSetup { .. }) {
        return Err(format!(
            "{SETUP_INPUT_CMDLINE_TOKEN} belongs to exactly the live setup boot"
        ));
    }
    if matches!(source, BootSource::LiveSetup { .. })
        && (plan.physical_input.is_some()
            || plan.kill_on_marker
            || !plan.disk.as_ref().is_some_and(|disk| disk.read_only))
    {
        return Err(
            "the live setup boot needs its read-only medium, no Firefox input, and the \
             restart its script asks for, not its marker, to end it"
                .into(),
        );
    }
    if matches!(
        source,
        BootSource::Firmware {
            attachment: FirmwareAttachment::InstalledFixtureReordered,
            installation_target: None,
            ..
        }
    ) {
        return Err("reordered fixture requires a private decoy disk".into());
    }
    if plan.capture_firefox_audio && (!plan.audio || plan.physical_input.is_none()) {
        return Err(
            "Firefox audio capture requires both system audio and physical input".to_string(),
        );
    }
    if plan.audio_switch.is_some() && (!plan.audio || plan.capture_firefox_audio) {
        return Err(
            "the two-output audio capture requires system audio and no Firefox capture".to_string(),
        );
    }
    // Per-invocation console/diag dir created EXCLUSIVELY (mkdir, not mkdir -p)
    // with 0700 under the runner's private scratch base — NOT world-writable
    // `/tmp`. Exclusive creation means this process is the sole creator (a stale or
    // attacker-planted dir at the same path fails the create and is rejected, so
    // the console file can never pre-exist with a stale marker); the private base
    // means no cross-user symlink can target our path in the first place. The dir
    // is removed on EVERY exit path (success or an early `?`) by the Scratch drop
    // guard, which is safe to remove precisely because we exclusively created it.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = create_scratch_dir(scratch_base, &SEQ)?;
    let _scratch = Scratch { dir: dir.clone() };
    let console_path = match plan.keep_console {
        // Created here, exclusively, empty and private: no stale marker.
        Some(path) => {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|error| format!("create the console {}: {error}", path.display()))?;
            path.to_path_buf()
        }
        None => dir.join("console.log"),
    };
    let diag_path = dir.join("diag.log");
    let firefox_audio_path = plan
        .capture_firefox_audio
        .then(|| dir.join("firefox-audio.wav"));
    let firefox_audio_ceiling = firefox_audio_path
        .as_ref()
        .map(|_| firefox_audio_capture_ceiling(timeout))
        .transpose()?;
    let captures = [firefox_audio_path.as_deref().zip(firefox_audio_ceiling)];
    let diag =
        File::create(&diag_path).map_err(|e| format!("create {}: {e}", diag_path.display()))?;
    let diag_err = diag
        .try_clone()
        .map_err(|e| format!("clone diag fd: {e}"))?;

    // -accel: `accel::headless_from_env`, KVM alone, a host gap without it;
    //   `TD_QEMU_ACCEL=tcg` pins software emulation, the accelerator these
    //   oracles' timings were first tuned under.
    // -cpu Nehalem: the default `qemu64` model has neither SSE4.2 nor POPCNT, and a
    //   modern userland binary that assumes the x86-64-v2 baseline dies on the first
    //   such instruction with SIGILL. Firefox's conservative distro build stays
    //   inside qemu64; an earlier foreign payload did not, and its oracle
    //   caught this. Nehalem is the lowest stock model that supplies that baseline,
    //   so it is the smallest change from qemu64 and leaves the finely timed HDA
    //   audio proof as close to its measured envelope as a CPU change allows. The
    //   payload's AVX/AVX2/AVX-512 paths stay behind its own CPUID dispatch and are
    //   not reached under this model.
    // -serial file:<console>: route ttyS0 straight to a file — deterministic, no
    //   tty/stdio games (unlike -nographic, which wants a terminal on stdin). A
    //   plan with a serial shell uses a socket chardev logging to that file.
    // -display none / -monitor none: fully headless. The attached virtio-vga still
    //   exercises KMS and the software compositor; only its host display is hidden.
    // -device virtio-tablet-pci: an ABSOLUTE pointer. With no QMP controller a
    //   headless run has no host cursor to drive it, but it still enumerates. The
    //   physical-input boot additionally injects acknowledged QMP events through
    //   this same device, proving both enumeration and delivery.
    // Networking is attached conditionally below (a user-mode NIC for
    // qemu-boot-net and for a boot served the host's feed, else `-nic none`) —
    // qemu's default is an implicit user-mode NIC, so every mode
    // sets one explicitly.
    // -no-user-config: ignore the host's qemu config files for a hermetic run.
    // -no-reboot: the guest's init ultimately issues reboot(2); qemu exits on the guest
    //   reset instead of looping, so a healthy boot terminates on its own.
    // console=ttyS0: kernel printk + the /init echo land on the 8250 UART.
    // panic=-1: on a kernel panic, reboot immediately (=> qemu exits) rather than
    //   wedge, so a failed boot reds promptly instead of riding out the ceiling.
    // The path is passed VERBATIM. Comma-doubling is WRONG here: `-serial file:PATH`
    // is qemu's legacy compat form (qemu_chr_parse_compat), which takes everything
    // after `file:` as the path directly (`qemu_opt_set(opts, "path", p)`) with NO
    // comma processing — commas are literal. Comma-splitting applies only to the
    // QemuOpts/`-chardev file,path=…` form. So doubling a comma would make qemu open
    // a different (doubled-comma) path than drain_console watches; verbatim opens the
    // exact path, correct even if the base dir contains a comma. (Do not "escape"
    // this.)
    let serial = format!("file:{}", console_path.display());
    static QMP_SEQ: AtomicU64 = AtomicU64::new(0);
    // QEMU's QMP socket serves one client at a time.
    let input = plan.physical_input.is_some() || matches!(source, BootSource::LiveSetup { .. });
    // The live wizard's greeter parks rather than log in on ttyS0.
    if plan.shell.is_some() && matches!(source, BootSource::LiveSetup { .. }) {
        return Err("a serial shell cannot drive the live wizard's boot".into());
    }
    if input && plan.screen.is_some() {
        return Err("a screen expectation cannot share QMP with an input controller".into());
    }
    if plan.screens.is_some()
        && (input || plan.screen.is_some() || plan.shell.is_some() || plan.answers.is_some())
    {
        return Err(
            "guest screens cannot share QMP or the serial console with another controller".into(),
        );
    }
    // Answers typed on the VT go through QMP's keyboard, and nothing is
    // typed on the serial line, which is then a plain file.
    let vt_answers = plan
        .answers
        .is_some_and(|answers| answers.line == serial_shell::AnswerLine::Vt);
    if vt_answers && (input || plan.screen.is_some()) {
        return Err("answers on the VT need the keyboard and QMP to themselves".into());
    }
    let serial_answers = plan.answers.is_some() && !vt_answers;
    // Only td-vmm leaves out the display or the keyboard.
    if plan.devices != Devices::ALL {
        return Err("a machine without the display or the keyboard needs td-vmm".into());
    }
    let qmp_scratch = if input
        || plan.screen.is_some()
        || plan.shell.is_some()
        || plan.answers.is_some()
        || plan.screens.is_some()
    {
        Some(Scratch {
            dir: create_qmp_scratch_dir(&env::temp_dir(), &QMP_SEQ)?,
        })
    } else {
        None
    };
    let qmp_path = qmp_scratch
        .as_ref()
        .filter(|_| input || plan.screen.is_some() || vt_answers || plan.screens.is_some())
        .map(|scratch| scratch.dir.join("qmp.sock"));
    let serial_path = qmp_scratch
        .as_ref()
        .filter(|_| plan.shell.is_some() || serial_answers || plan.screens.is_some())
        .map(|scratch| scratch.dir.join("tty.sock"));
    // Every non-audit oracle disables audit initialization explicitly. Merely
    // leaving the kernel's audit state off still permits unconditional seccomp
    // kill records to reach printk when CONFIG_AUDIT is compiled in.
    // A boot that starts the system's applications fetches them from a
    // feed of the host's (applications/updates.md#flathub-applications), reached over the user
    // network and named on its line. The guard outlives QEMU's reaping.
    let applications = !matches!(source, BootSource::LiveSetup { .. });
    let feed = if feed::serves(applications, plan.extra_append) {
        Some(feed::FeedServer::start()?)
    } else {
        None
    };
    let extra_append = match &feed {
        Some(server) => feed::append(plan.extra_append, server.endpoint()),
        None => plan.extra_append.to_string(),
    };
    let append = kernel_append(&extra_append);
    // Firmware passes no command line of its own; the live medium's tokens
    // reach its kernel as a boot entry's load options, written into this
    // boot's own copy of the variables, never the template.
    let live_vars = match source {
        BootSource::LiveSetup { vars, .. } => {
            let copy = dir.join("live-vars.fd");
            efi::copy_input(vars, &copy)?;
            efi::boot_entry(&copy, LIVE_ENTRY, &firmware_options(plan.extra_append))?;
            Some(copy)
        }
        _ => None,
    };
    let accel = crate::checks::accel::headless_from_env()?;
    announce_accel(&accel);
    let mut cmd = Command::new(qemu);
    let q35 = matches!(
        source,
        BootSource::Firmware { .. } | BootSource::LiveSetup { .. } | BootSource::Suspendable { .. }
    );
    cmd.args(["-M", if q35 { "q35" } else { "pc" }]);
    for name in accel.names {
        let arg = if q35 {
            crate::checks::accel::q35_accel_arg(name)
        } else {
            name.to_string()
        };
        cmd.arg("-accel").arg(arg);
    }
    // A named model under both accelerators, so the guest ISA does not follow
    // the host's CPU; KVM still adds its paravirt leaves (`run.rs`).
    cmd.args(["-cpu", "Nehalem", "-m", plan.mem, "-no-reboot"])
        .args(["-display", "none", "-monitor", "none"])
        .args(["-no-user-config", "-vga", "none"])
        .args(["-device", "virtio-tablet-pci", "-device", "virtio-vga"]);
    match &serial_path {
        // A socket the oracle types into, QEMU waiting for it so no console
        // byte is sent before, and logging ttyS0 to the same console file.
        Some(socket) => {
            cmd.arg("-chardev")
                .arg(format!(
                    "socket,id=ttys0,path={},server=on,wait=on,logfile={},logappend=off",
                    socket.display().to_string().replace(',', ",,"),
                    console_path.display().to_string().replace(',', ",,")
                ))
                .args(["-serial", "chardev:ttys0"]);
        }
        None => {
            cmd.args(["-serial", &serial]);
        }
    }
    if let Some(path) = plan.side_channel {
        // Created here, exclusively and private, so QEMU's open finds this
        // file and no other.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("create the side channel {}: {error}", path.display()))?;
        cmd.arg("-chardev").arg(format!(
            "file,id=oracle-side,path={}",
            path.display().to_string().replace(',', ",,")
        ));
        cmd.args(["-device", "virtio-serial-pci,id=oracle-side-bus"]);
        cmd.arg("-device").arg(format!(
            "virtserialport,bus=oracle-side-bus.0,chardev=oracle-side,name={}",
            install::protocol::ORACLE_SIDE_PORT
        ));
    }
    match source {
        BootSource::Direct { kernel, initramfs }
        | BootSource::DirectReordered { kernel, initramfs } => {
            cmd.arg("-kernel")
                .arg(kernel)
                .arg("-initrd")
                .arg(initramfs)
                .args(["-append", &append]);
        }
        BootSource::Suspendable { kernel, initramfs } => {
            cmd.arg("-kernel")
                .arg(kernel)
                .arg("-initrd")
                .arg(initramfs)
                .args(["-append", &append])
                .args(["-global", "ICH9-LPC.disable_s3=0"]);
        }
        BootSource::Firmware { code, vars, .. } => {
            cmd.arg("-drive").arg(efi::pflash_arg(code, 0, true));
            cmd.arg("-drive").arg(efi::pflash_arg(vars, 1, false));
        }
        BootSource::LiveSetup { code, .. } => {
            let vars = live_vars
                .as_deref()
                .ok_or("the live boot has no variables")?;
            cmd.arg("-drive").arg(efi::pflash_arg(code, 0, true));
            cmd.arg("-drive").arg(efi::pflash_arg(vars, 1, false));
        }
    }
    if let Some(path) = plan.tpm_socket {
        cmd.arg("-chardev").arg(tpm_chardev_arg(path));
        cmd.args(["-tpmdev", "emulator,id=secret-tpm,chardev=secret-tpm"]);
        cmd.args(["-device", "tpm-tis,tpmdev=secret-tpm"]);
    }
    if let Some(path) = qmp_path.as_deref() {
        cmd.arg("-qmp").arg(qmp_arg(path));
    }
    // Networking: a user-mode NIC for qemu-boot-net and for every boot that
    // fetches the applications from the host's feed, else none.
    // SLIRP's user net provides DHCP (10.0.2.15/24, gw 10.0.2.2) and a DNS forwarder
    // (10.0.2.3), so the guest's td-netd can DHCP-configure, resolve, and reach a host
    // with no host network config; 10.0.2.2 is the host's loopback, where the feed
    // listens. virtio-net-pci is the NIC the guest's VIRTIO_NET driver binds; the
    // guest autodetects it (eth0) and brings it up.
    if plan.user_net || feed.is_some() {
        cmd.arg("-netdev").arg(QEMU_USER_NETDEV);
        cmd.args(["-device", QEMU_USER_NET_DEVICE]);
    } else {
        // -nic none: offline; qemu's default is a user-mode NIC, so disable it.
        cmd.args(["-nic", "none"]);
    }
    if plan.audio {
        attach_system_audio(&mut cmd, firefox_audio_path.as_deref());
    }
    // Optional raw disk: if=none defines the backing store; the device selects
    // virtio or the installation fixture's AHCI transport.
    // drive_arg comma-doubles the image path so a scratch dir with a literal comma in
    // its path can't be misparsed as an extra -drive key=value pair.
    if let Some(disk) = plan.disk {
        if matches!(source, BootSource::DirectReordered { .. }) {
            let decoy = dir.join("preceding-disk.raw");
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&decoy)
                .and_then(|file| file.set_len(1024 * 1024))
                .map_err(|error| format!("create private preceding disk: {error}"))?;
            cmd.arg("-drive")
                .arg(drive_arg_with_id(&decoy, false, "preceding"));
            let prefix = crate::checks::vm_profile::DISK_DEVICE
                .strip_suffix(crate::checks::vm_profile::DRIVE_ID)
                .ok_or("VM disk device must end with its drive ID")?;
            cmd.arg("-device").arg(format!("{prefix}preceding"));
        }
        if let BootSource::Firmware {
            attachment: FirmwareAttachment::InstalledFixtureReordered,
            installation_target: Some(decoy),
            ..
        } = source
        {
            cmd.arg("-drive").arg(install::target_drive_arg(decoy));
            decoy.attach(&mut cmd, "td-install-decoy", Some(9))?;
        }
        match source {
            BootSource::Firmware {
                attachment: FirmwareAttachment::Optical,
                ..
            } => {
                cmd.arg("-drive").arg(media::optical_drive_arg(disk.path));
            }
            BootSource::Firmware {
                attachment: FirmwareAttachment::Usb,
                ..
            }
            | BootSource::LiveSetup { .. } => {
                cmd.args(["-device", "qemu-xhci,id=media-xhci"]);
                cmd.arg("-drive").arg(drive_arg(disk.path, true));
                cmd.arg("-device").arg(format!(
                    "usb-storage,bus=media-xhci.0,drive={},removable=on",
                    crate::checks::vm_profile::DRIVE_ID,
                ));
            }
            _ => {
                cmd.arg("-drive").arg(drive_arg(disk.path, disk.read_only));
                if matches!(
                    source,
                    BootSource::Firmware {
                        attachment: FirmwareAttachment::InstalledFixture
                            | FirmwareAttachment::InstalledFixtureReordered,
                        ..
                    }
                ) {
                    disk.bus.attach(
                        &mut cmd,
                        crate::checks::vm_profile::DRIVE_ID,
                        install::protocol::TARGET_SERIAL,
                        Some(1),
                        disk.sector_size,
                    )?;
                } else {
                    cmd.arg("-device").arg(format!(
                        "{}{}",
                        crate::checks::vm_profile::DISK_DEVICE,
                        disk.sector_size.device_suffix(),
                    ));
                }
            }
        }
    }
    if let BootSource::Firmware {
        attachment: FirmwareAttachment::Optical | FirmwareAttachment::Usb,
        installation_target: Some(target),
        ..
    } = source
    {
        cmd.arg("-drive").arg(install::target_drive_arg(target));
        target.attach(&mut cmd, install::protocol::TARGET_SERIAL, None)?;
    }
    // After the medium, which is USB storage: the target is the only virtio
    // disk.
    if let BootSource::LiveSetup { target, .. } = source {
        cmd.arg("-drive").arg(install::target_drive_arg(target));
        target.attach(&mut cmd, setup_input::TARGET_SERIAL, None)?;
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(diag))
        .stderr(Stdio::from(diag_err))
        .spawn()
        .map_err(|e| format!("spawn {qemu}: {e}"))?;
    let mut serial_port = match serial_path.as_deref().map(|path| {
        serial_shell::SerialPort::connect(path, &mut || matches!(child.try_wait(), Ok(None)))
    }) {
        Some(Ok(port)) => Some(port),
        Some(Err(error)) => {
            let _ = child.kill();
            let _ = child.wait();
            let diagnostics = read_tail(&diag_path, CAP).unwrap_or_default();
            return Err(format!(
                "{error}. qemu diagnostics:\n{}",
                tail(&diagnostics, 40)
            ));
        }
        None => None,
    };

    let start = Instant::now();
    let marker_bytes = plan.target_marker.as_bytes();
    let mut console_file: Option<File> = None;
    let mut buf: Vec<u8> = Vec::new();
    let mut evidence = ConsoleEvidence::for_input(plan.physical_input);
    let mut physical_input = qmp_path
        .clone()
        .filter(|_| plan.physical_input.is_some())
        .map(|path| PhysicalInputController::new(admission, path));
    let mut screen = plan
        .screen
        .zip(qmp_path.clone())
        .map(|(expect, path)| ScreenWatch::new(expect, path));
    let mut shell = plan.shell.map(serial_shell::SerialShell::new);
    let mut responder = plan
        .answers
        .map(|answers| serial_shell::ConsoleResponder::new(answers, CAP));
    let mut screens = plan
        .screens
        .zip(qmp_path.clone())
        .map(|(steps, path)| guest_screens::ScreenSteps::new(steps, path, CAP));
    let mut vt_typist = qmp_path.clone().filter(|_| vt_answers).map(VtTypist::new);
    let mut setup_input = match (source, qmp_path) {
        (BootSource::LiveSetup { script, .. }, Some(path)) => {
            let capture = path.with_file_name("attention.ppm");
            Some(setup_input::SetupInputController::new(
                path, capture, script,
            ))
        }
        _ => None,
    };
    let mut end;
    let mut marker_killed = false;
    let mut marker_seen_at: Option<Instant> = None;
    let mut restart_asked = None;
    loop {
        if let Err(error) = drain_console(
            &console_path,
            &mut console_file,
            &mut buf,
            marker_bytes,
            plan.kill_on_marker,
            &mut evidence,
        ) {
            let _ = child.kill();
            let _ = child.wait();
            let console = String::from_utf8_lossy(&buf);
            return Err(format!(
                "{error}. Last serial output:\n{}",
                tail(&console, 80)
            ));
        }
        if let Some(controller) = physical_input.as_mut() {
            if let Err(error) = controller.progress(&mut evidence) {
                let _ = child.kill();
                let _ = child.wait();
                if error.is_empty() {
                    return Err(error);
                }
                let console = String::from_utf8_lossy(&buf);
                return Err(format!(
                    "drive staged Firefox physical input: {error}. Last serial output:\n{}",
                    tail(&console, 80)
                ));
            }
        }
        // Its last key restarts the guest, whose own exit ends the boot;
        // a restart refused, or a guest still up past its bound, fails then.
        if let Some(asked) = restart_asked {
            if let Err(error) = setup_input::restart_progress(&evidence, asked, Instant::now()) {
                let _ = child.kill();
                let _ = child.wait();
                let console = String::from_utf8_lossy(&buf);
                return Err(format!(
                    "restart after the wizard's installation: {error}. Last serial output:\n{}",
                    tail(&console, 80)
                ));
            }
        }
        if let Some(controller) = setup_input
            .as_mut()
            .filter(|_| !evidence.td_setup_script_complete)
        {
            match controller.progress(admission, &evidence) {
                Ok(true) => {
                    evidence.td_setup_script_complete = true;
                    restart_asked = Some(Instant::now());
                }
                Ok(false) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if error.is_empty() {
                        return Err(error);
                    }
                    let console = String::from_utf8_lossy(&buf);
                    return Err(format!(
                        "drive the installer wizard: {error}. Last compositor and setup \
                         markers:\n{}\nLast serial output:\n{}",
                        setup_input::markers(&console),
                        tail(&console, 80)
                    ));
                }
            }
        }
        if let Some(watch) = screen.as_mut() {
            if let Err(error) = watch.poll(admission, evidence.target) {
                let _ = child.kill();
                let _ = child.wait();
                if error.is_empty() {
                    return Err(error);
                }
                let console = String::from_utf8_lossy(&buf);
                return Err(format!(
                    "{error}. Last serial output:\n{}",
                    tail(&console, 80)
                ));
            }
        }
        if let (Some(controller), Some(port)) = (shell.as_mut(), serial_port.as_mut()) {
            let mut slot = |_| Err("slot action requires the native PCIe port".into());
            if let Err(error) =
                controller.poll(port, &mut slot, evidence.target, evidence.greeter, &buf)
            {
                let _ = child.kill();
                let _ = child.wait();
                let console = String::from_utf8_lossy(&buf);
                return Err(format!(
                    "{error}. Last serial output:\n{}",
                    tail(&console, 80)
                ));
            }
        }
        // On the VT when the plan says so, else on the serial line.
        let answered = match (responder.as_mut(), vt_typist.as_mut(), serial_port.as_mut()) {
            (Some(responder), Some(typist), _) => {
                responder.poll(&mut |reply| typist.type_line(reply), &buf)
            }
            (Some(responder), None, Some(port)) => {
                responder.poll(&mut |reply| port.answer(reply), &buf)
            }
            _ => Ok(()),
        };
        if let Err(error) = answered {
            let _ = child.kill();
            let _ = child.wait();
            let console = String::from_utf8_lossy(&buf);
            return Err(format!(
                "{error}. Last serial output:\n{}",
                tail(&console, 80)
            ));
        }
        if let (Some(steps), Some(port)) = (screens.as_mut(), serial_port.as_mut()) {
            // A capture lost after the guest's last request is QEMU's own
            // exit when QEMU has already exited, or, once the guest's
            // persistent shutdown marker is on the console, when it exits
            // within the grace; the exit is judged below like any other.
            let grace = if evidence.shutdown {
                SCREEN_EXIT_GRACE
            } else {
                Duration::ZERO
            };
            if let Err(error) = steps.poll(port, &buf).or_else(|error| {
                if steps.lost_after_last() && exits_within(&mut child, grace) {
                    Ok(())
                } else {
                    Err(error)
                }
            }) {
                let _ = child.kill();
                let _ = child.wait();
                let console = String::from_utf8_lossy(&buf);
                return Err(format!(
                    "{error}. Last serial output:\n{}",
                    tail(&console, 80)
                ));
            }
        }
        // The marker kill waits for the display, the shell and the answers,
        // and briefly for the side channel: QEMU drains the guest's virtio
        // queue on its own schedule, so a write the guest made before its
        // marker may not have reached the file yet.
        if evidence.target && marker_seen_at.is_none() {
            marker_seen_at = Some(Instant::now());
        }
        let draining = plan.side_channel.is_some_and(|path| {
            fs::metadata(path).map_or(true, |meta| meta.len() == 0)
                && marker_seen_at.is_some_and(|seen| seen.elapsed() < SIDE_CHANNEL_GRACE)
        });
        let waits = screen.as_ref().is_some_and(|watch| !watch.seen)
            || shell.as_ref().is_some_and(|controller| !controller.done())
            || responder
                .as_ref()
                .is_some_and(|responder| !responder.done())
            || screens.as_ref().is_some_and(|steps| !steps.done())
            || draining;
        if evidence.target && plan.kill_on_marker && !waits {
            let sent = child.kill().is_ok();
            marker_killed = child
                .wait()
                .is_ok_and(|status| sent && status.signal() == Some(9));
            end = EndReason::MarkerSeen;
            break;
        }
        match child.try_wait() {
            // qemu exited on its own (guest reboot, panic-reboot, or a failure).
            Ok(Some(status)) => {
                end = EndReason::QemuExited(status);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait on qemu: {e}"));
            }
        }
        // Abort a guest that floods without panicking: the in-memory capture is
        // trimmed to CAP, but BOTH on-disk sinks keep growing — `-serial file:`
        // (or a serial shell's logfile) appends ttyS0 to console.log, and qemu's own stdout/stderr append to
        // diag.log. Bound their COMBINED size so neither path can fill the scratch
        // fs (a chatty-but-not-panicking guest floods ttyS0; a misconfigured qemu
        // floods stderr).
        let on_disk = fs::metadata(&console_path).map(|m| m.len()).unwrap_or(0)
            + fs::metadata(&diag_path).map(|m| m.len()).unwrap_or(0);
        if on_disk > MAX_CONSOLE_BYTES {
            let _ = child.kill();
            let _ = child.wait();
            end = EndReason::Flooded(on_disk);
            break;
        }
        let flooded = captures.iter().flatten().find_map(|(path, ceiling)| {
            let capture_bytes = fs::metadata(path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            (capture_bytes > *ceiling).then_some((capture_bytes, *ceiling))
        });
        if let Some((bytes, ceiling)) = flooded {
            let _ = child.kill();
            let _ = child.wait();
            end = EndReason::AudioFlooded { bytes, ceiling };
            break;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            end = EndReason::TimedOut(timeout.as_secs());
            break;
        }
        // A screen being watched is captured as fast as QMP gives captures.
        let watching = screens
            .as_ref()
            .is_some_and(guest_screens::ScreenSteps::watching);
        thread::sleep(if plan.cut {
            CUT_POLL
        } else if watching {
            WATCH_POLL
        } else {
            POLL
        });
    }

    // Drain all final bytes qemu flushed before it was reaped. A marker-killed
    // mode succeeds if its target appears here; persistent modes retain the exit,
    // timeout, or flood reason because reaching the greeter is not their finish.
    let target_before_final_drain = evidence.target;
    let final_on_disk = fs::metadata(&console_path).map(|m| m.len()).unwrap_or(0)
        + fs::metadata(&diag_path).map(|m| m.len()).unwrap_or(0);
    let final_flooded = final_on_disk > MAX_CONSOLE_BYTES;
    let final_drain_error = if final_flooded {
        end = EndReason::Flooded(final_on_disk);
        None
    } else {
        drain_console_to_eof(
            &console_path,
            &mut console_file,
            &mut buf,
            marker_bytes,
            &mut evidence,
        )
        .err()
    };

    // Capture a clean self-exit after the final flood check but before a
    // marker-only mode realigns its diagnostic end reason.
    let exited_clean = matches!(&end, EndReason::QemuExited(status) if status.success());
    if plan.kill_on_marker && !target_before_final_drain && evidence.target {
        end = EndReason::MarkerSeen;
    }

    let mut console = if final_flooded {
        read_tail(&console_path, CAP).unwrap_or_else(|_| String::from_utf8_lossy(&buf).into_owned())
    } else {
        String::from_utf8_lossy(&buf).into_owned()
    };
    if console.trim().is_empty() {
        // ttyS0 produced nothing — qemu likely failed before the guest ran; surface
        // its own diagnostics (bad args, missing accelerator, unreadable image),
        // bounded to the last CAP bytes.
        if let Ok(d) = read_tail(&diag_path, CAP) {
            if !d.trim().is_empty() {
                console = format!("(no ttyS0 output; qemu diagnostics)\n{d}");
            }
        }
    }

    let audio_flooded = matches!(&end, EndReason::AudioFlooded { .. });
    let awaiting = setup_input
        .as_ref()
        .and_then(|controller| controller.awaiting().map(str::to_string));
    let mut reason = format_end_reason(end, evidence.target);
    if let Some(state) = awaiting {
        reason.push_str(&format!("; the wizard script still awaited {state:?}"));
    }
    if let Some(port) = serial_port.take() {
        port.finish();
    }
    // A boot that never reached its marker fails on that, not on its display
    // or its shell.
    if let Some(controller) = shell
        .as_ref()
        .filter(|controller| controller.until.is_some() || evidence.target)
    {
        if !controller.done() {
            return Err(format!(
                "{reason}; the serial shell never reported {}. Last serial output:\n{}",
                controller.awaiting().unwrap_or("its steps"),
                tail(&console, 80)
            ));
        }
        if let Err(error) = controller.verify(&console) {
            return Err(format!(
                "{reason}; {error}. Last serial output:\n{}",
                tail(&console, 80)
            ));
        }
    }
    // The final drain's lines too: a request after the last answer, or
    // one the display can no longer be checked for, fails.
    if let Some(Err(error)) = screens.as_mut().map(|steps| steps.finish(&buf)) {
        return Err(format!(
            "{reason}; {error}. Last serial output:\n{}",
            tail(&console, 80)
        ));
    }
    if let Some(watch) = screen
        .as_ref()
        .filter(|watch| !watch.seen && (watch.until.is_some() || evidence.target))
    {
        let (prefix, detail) = watch.failure();
        return Err(format!(
            "{reason}; the display never showed {}{prefix}{detail}. Last serial output:\n{}",
            watch.expect.what,
            tail(&console, 80)
        ));
    }
    if final_flooded || audio_flooded {
        return Err(format!(
            "{reason}. Last serial output:\n{}",
            tail(&console, 80)
        ));
    }
    if let Some(error) = final_drain_error {
        return Err(format!(
            "{error}. Last serial output:\n{}",
            tail(&console, 80)
        ));
    }
    let firefox_audio = match firefox_audio_path.as_deref().zip(firefox_audio_ceiling) {
        Some((path, ceiling)) => match verify_firefox_audio(path, ceiling) {
            Ok(evidence) => FirefoxAudioCapture::Verified(evidence),
            Err(error) => FirefoxAudioCapture::Invalid(error),
        },
        None => FirefoxAudioCapture::NotRequested,
    };
    Ok(BootResult {
        evidence,
        exited_clean,
        marker_killed,
        reason,
        console,
        elapsed: start.elapsed(),
        firefox_audio,
    })
}

fn attach_system_audio(command: &mut Command, capture: Option<&Path>) {
    let capturing = capture.is_some();
    command.arg("-audiodev");
    match capture {
        Some(path) => {
            command.arg(wav_audiodev_arg("audio0", path));
        }
        None => {
            command.arg("none,id=audio0");
        }
    }
    command.args(["-device", "intel-hda"]).args([
        "-device",
        if capturing {
            // Linux initializes the emulated codec mixer independently of
            // the PCM stream. The deterministic capture bypasses QEMU's
            // gain/mute emulation, so the measured level is the audio
            // daemon's own, while retaining the HDA PCM transport.
            "hda-output,audiodev=audio0,mixer=off"
        } else {
            "hda-output,audiodev=audio0"
        },
    ]);
}

/// Private WAV paths for the two playback outputs.
#[derive(Clone, Copy)]
struct AudioSwitch<'a> {
    primary: &'a Path,
    secondary: &'a Path,
    hotplug: bool,
}

fn wav_audiodev_arg(id: &str, path: &Path) -> OsString {
    let mut argument = OsString::from(format!("wav,id={id},path="));
    let mut escaped = Vec::with_capacity(path.as_os_str().as_bytes().len());
    for byte in path.as_os_str().as_bytes() {
        if *byte == b',' {
            escaped.push(b',');
        }
        escaped.push(*byte);
    }
    argument.push(OsString::from_vec(escaped));
    argument.push(",out.frequency=48000,out.channels=2,out.format=s16");
    argument
}

fn wav_u16(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let field = bytes
        .get(offset..offset.saturating_add(2))
        .ok_or_else(|| "the QEMU WAV header is truncated".to_string())?;
    let array: [u8; 2] = field
        .try_into()
        .map_err(|_| "the QEMU WAV u16 field is truncated".to_string())?;
    Ok(u16::from_le_bytes(array))
}

fn wav_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let field = bytes
        .get(offset..offset.saturating_add(4))
        .ok_or_else(|| "the QEMU WAV header is truncated".to_string())?;
    let array: [u8; 4] = field
        .try_into()
        .map_err(|_| "the QEMU WAV u32 field is truncated".to_string())?;
    Ok(u32::from_le_bytes(array))
}

fn wav_sample(data: &[u8], frame: usize, channel: usize) -> Result<i16, String> {
    let offset = frame
        .checked_mul(usize::from(FIREFOX_AUDIO_CHANNELS).saturating_mul(2))
        .and_then(|value| value.checked_add(channel.saturating_mul(2)))
        .ok_or_else(|| "the QEMU WAV sample offset overflowed".to_string())?;
    let sample = data
        .get(offset..offset.saturating_add(2))
        .ok_or_else(|| "the QEMU WAV sample data is truncated".to_string())?;
    let array: [u8; 2] = sample
        .try_into()
        .map_err(|_| "the QEMU WAV sample is truncated".to_string())?;
    Ok(i16::from_le_bytes(array))
}

fn phase_independent_tone_correlation(
    data: &[u8],
    frames: usize,
    channel: usize,
    hertz: f64,
) -> Result<(f64, f64), String> {
    let count = frames as f64;
    if frames == 0 {
        return Ok((0.0, 0.0));
    }
    let mut sum_sample = 0.0_f64;
    let mut sum_sample_sq = 0.0_f64;
    let mut sum_sine = 0.0_f64;
    let mut sum_sine_sq = 0.0_f64;
    let mut sum_cosine = 0.0_f64;
    let mut sum_cosine_sq = 0.0_f64;
    let mut sum_sample_sine = 0.0_f64;
    let mut sum_sample_cosine = 0.0_f64;
    for relative in 0..frames {
        let sample = f64::from(wav_sample(data, relative, channel)?);
        let angle = std::f64::consts::TAU * hertz * relative as f64 / f64::from(FIREFOX_AUDIO_RATE);
        let sine = angle.sin();
        let cosine = angle.cos();
        sum_sample += sample;
        sum_sample_sq += sample * sample;
        sum_sine += sine;
        sum_sine_sq += sine * sine;
        sum_cosine += cosine;
        sum_cosine_sq += cosine * cosine;
        sum_sample_sine += sample * sine;
        sum_sample_cosine += sample * cosine;
    }
    let sample_variance = sum_sample_sq - sum_sample * sum_sample / count;
    let sine_variance = sum_sine_sq - sum_sine * sum_sine / count;
    let cosine_variance = sum_cosine_sq - sum_cosine * sum_cosine / count;
    if sample_variance <= 0.0 || sine_variance <= 0.0 || cosine_variance <= 0.0 {
        return Ok((0.0, 0.0));
    }
    let sine_covariance = sum_sample_sine - sum_sample * sum_sine / count;
    let cosine_covariance = sum_sample_cosine - sum_sample * sum_cosine / count;
    let sine_correlation = sine_covariance / (sample_variance * sine_variance).sqrt();
    let cosine_correlation = cosine_covariance / (sample_variance * cosine_variance).sqrt();
    let correlation = (sine_correlation * sine_correlation
        + cosine_correlation * cosine_correlation)
        .sqrt()
        .min(1.0);
    Ok((correlation, (sample_variance / count).sqrt()))
}

#[derive(Clone, Copy, Debug)]
struct FirefoxToneFit {
    hertz: f64,
    left_correlation: f64,
    right_correlation: f64,
    left_ac_rms: f64,
    right_ac_rms: f64,
    left_transient_windows: usize,
    right_transient_windows: usize,
    left_transient_runs: usize,
    right_transient_runs: usize,
}

fn channel_ac_rms(data: &[u8], frames: usize, channel: usize) -> Result<f64, String> {
    if frames == 0 {
        return Ok(0.0);
    }
    let mut sum = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    for frame in 0..frames {
        let sample = f64::from(wav_sample(data, frame, channel)?);
        sum += sample;
        sum_sq += sample * sample;
    }
    let count = frames as f64;
    Ok((sum_sq - sum * sum / count).max(0.0).sqrt() / count.sqrt())
}

fn firefox_audio_window_layout(frames: usize) -> Result<(usize, usize, usize), String> {
    let Some(after_first) = frames.checked_sub(FIREFOX_AUDIO_FIT_WINDOW_FRAMES) else {
        return Err("the bounded Firefox audio analysis has no complete window".to_string());
    };
    let regular = after_first / FIREFOX_AUDIO_FIT_STRIDE_FRAMES + 1;
    let last_regular_start = regular
        .saturating_sub(1)
        .saturating_mul(FIREFOX_AUDIO_FIT_STRIDE_FRAMES);
    let terminal_start = frames.saturating_sub(FIREFOX_AUDIO_FIT_WINDOW_FRAMES);
    let windows = regular.saturating_add(usize::from(terminal_start != last_regular_start));
    Ok((regular, terminal_start, windows))
}

fn firefox_audio_window_start(window: usize, regular: usize, terminal_start: usize) -> usize {
    if window < regular {
        window.saturating_mul(FIREFOX_AUDIO_FIT_STRIDE_FRAMES)
    } else {
        terminal_start
    }
}

fn fit_firefox_tone(data: &[u8], frames: usize) -> Result<FirefoxToneFit, String> {
    let (regular_windows, terminal_start, windows) = firefox_audio_window_layout(frames)?;
    let left_ac_rms = channel_ac_rms(data, frames, 0)?;
    let right_ac_rms = channel_ac_rms(data, frames, 1)?;
    let steps =
        ((FIREFOX_AUDIO_MAX_HZ - FIREFOX_AUDIO_MIN_HZ) / FIREFOX_AUDIO_HZ_STEP).round() as u32;
    let mut best: Option<FirefoxToneFit> = None;
    for step in 0..=steps {
        let hertz = FIREFOX_AUDIO_MIN_HZ + f64::from(step) * FIREFOX_AUDIO_HZ_STEP;
        let mut left_correlation = 0.0;
        let mut right_correlation = 0.0;
        let mut left_transient_windows = 0usize;
        let mut right_transient_windows = 0usize;
        let mut left_transient_runs = 0usize;
        let mut right_transient_runs = 0usize;
        let mut left_transient = false;
        let mut right_transient = false;
        for window in 0..windows {
            let first = firefox_audio_window_start(window, regular_windows, terminal_start);
            let first_byte = first.saturating_mul(4);
            let last_byte = first
                .saturating_add(FIREFOX_AUDIO_FIT_WINDOW_FRAMES)
                .saturating_mul(4);
            let samples = data
                .get(first_byte..last_byte)
                .ok_or_else(|| "the bounded Firefox tone window is truncated".to_string())?;
            let left_window = phase_independent_tone_correlation(
                samples,
                FIREFOX_AUDIO_FIT_WINDOW_FRAMES,
                0,
                hertz,
            )?
            .0;
            let right_window = phase_independent_tone_correlation(
                samples,
                FIREFOX_AUDIO_FIT_WINDOW_FRAMES,
                1,
                hertz,
            )?
            .0;
            left_correlation += left_window;
            right_correlation += right_window;
            if left_window < FIREFOX_AUDIO_MIN_WINDOW_CORRELATION {
                left_transient_windows = left_transient_windows.saturating_add(1);
                if !left_transient {
                    left_transient_runs = left_transient_runs.saturating_add(1);
                }
                left_transient = true;
            } else {
                left_transient = false;
            }
            if right_window < FIREFOX_AUDIO_MIN_WINDOW_CORRELATION {
                right_transient_windows = right_transient_windows.saturating_add(1);
                if !right_transient {
                    right_transient_runs = right_transient_runs.saturating_add(1);
                }
                right_transient = true;
            } else {
                right_transient = false;
            }
        }
        left_correlation /= windows as f64;
        right_correlation /= windows as f64;
        let candidate = FirefoxToneFit {
            hertz,
            left_correlation,
            right_correlation,
            left_ac_rms,
            right_ac_rms,
            left_transient_windows,
            right_transient_windows,
            left_transient_runs,
            right_transient_runs,
        };
        let candidate_score = left_correlation.min(right_correlation);
        let best_score = best
            .map(|fit| fit.left_correlation.min(fit.right_correlation))
            .unwrap_or(-1.0);
        if candidate_score > best_score {
            best = Some(candidate);
        }
    }
    best.ok_or_else(|| "the bounded Firefox tone fit had no candidates".to_string())
}

fn validate_firefox_tone_correlation(fit: FirefoxToneFit) -> Result<(), String> {
    if fit.left_correlation < FIREFOX_AUDIO_MIN_MEAN_CORRELATION
        || fit.right_correlation < FIREFOX_AUDIO_MIN_MEAN_CORRELATION
    {
        return Err(format!(
            "QEMU WAV best {FIREFOX_AUDIO_MIN_HZ:.0}..={FIREFOX_AUDIO_MAX_HZ:.0} Hz fit is \
             {:.2} Hz with mean window correlations {:.4}/{:.4}, below \
             {FIREFOX_AUDIO_MIN_MEAN_CORRELATION:.2}",
            fit.hertz, fit.left_correlation, fit.right_correlation
        ));
    }
    if fit.left_transient_windows > FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS
        || fit.right_transient_windows > FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS
        || fit.left_transient_runs > FIREFOX_AUDIO_MAX_TRANSIENT_RUNS
        || fit.right_transient_runs > FIREFOX_AUDIO_MAX_TRANSIENT_RUNS
    {
        return Err(format!(
            "QEMU WAV fit has {}/{} windows below {:.1} in {}/{} runs; limits are \
             {FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS} windows and \
             {FIREFOX_AUDIO_MAX_TRANSIENT_RUNS} runs per channel",
            fit.left_transient_windows,
            fit.right_transient_windows,
            FIREFOX_AUDIO_MIN_WINDOW_CORRELATION,
            fit.left_transient_runs,
            fit.right_transient_runs
        ));
    }
    Ok(())
}

fn window_zero_crossing_hertz(data: &[u8], frames: usize, channel: usize) -> Result<f64, String> {
    let mut prior = wav_sample(data, 0, channel)?;
    let mut first = None;
    let mut last = None;
    let mut crossings = 0_u64;
    for frame in 1..frames {
        let sample = wav_sample(data, frame, channel)?;
        if prior <= 0 && sample > 0 {
            first.get_or_insert(frame);
            last = Some(frame);
            crossings = crossings.saturating_add(1);
        }
        if sample != 0 {
            prior = sample;
        }
    }
    let (Some(first), Some(last)) = (first, last) else {
        return Err("QEMU WAV active span has no positive zero crossings".to_string());
    };
    let intervals = crossings.saturating_sub(1);
    let distance = last.saturating_sub(first);
    if intervals == 0 || distance == 0 {
        return Err("QEMU WAV active span has too few positive zero crossings".to_string());
    }
    Ok(intervals as f64 * f64::from(FIREFOX_AUDIO_RATE) / distance as f64)
}

fn zero_crossing_hertz(data: &[u8], frames: usize, channel: usize) -> Result<f64, String> {
    let (regular_windows, terminal_start, windows) = firefox_audio_window_layout(frames)?;
    let mut estimates = Vec::new();
    estimates
        .try_reserve_exact(windows)
        .map_err(|_| "could not reserve the bounded zero-crossing estimates".to_string())?;
    for window in 0..windows {
        let first = firefox_audio_window_start(window, regular_windows, terminal_start);
        let first_byte = first.saturating_mul(4);
        let last_byte = first
            .saturating_add(FIREFOX_AUDIO_FIT_WINDOW_FRAMES)
            .saturating_mul(4);
        let samples = data
            .get(first_byte..last_byte)
            .ok_or_else(|| "the bounded zero-crossing window is truncated".to_string())?;
        estimates.push(window_zero_crossing_hertz(
            samples,
            FIREFOX_AUDIO_FIT_WINDOW_FRAMES,
            channel,
        )?);
    }
    estimates.sort_by(f64::total_cmp);
    let middle = estimates.len() / 2;
    let upper = estimates
        .get(middle)
        .copied()
        .ok_or_else(|| "the bounded zero-crossing analysis had no estimates".to_string())?;
    if estimates.len() % 2 == 1 {
        return Ok(upper);
    }
    let lower = estimates
        .get(middle.saturating_sub(1))
        .copied()
        .ok_or_else(|| "the bounded zero-crossing analysis had no lower median".to_string())?;
    Ok((lower + upper) / 2.0)
}

fn firefox_audio_capture_ceiling(timeout: Duration) -> Result<u64, String> {
    let bytes_per_second = u64::from(FIREFOX_AUDIO_RATE)
        .saturating_mul(u64::from(FIREFOX_AUDIO_CHANNELS))
        .saturating_mul(2);
    let required = timeout
        .as_secs()
        .saturating_add(FIREFOX_AUDIO_CAPTURE_MARGIN_SECS)
        .saturating_mul(bytes_per_second)
        .saturating_add(44);
    if required > MAX_AUDIO_CAPTURE_BYTES {
        return Err(format!(
            "the selected {}-second QEMU boot timeout requires a {required}-byte WAV ceiling, \
             over the absolute {MAX_AUDIO_CAPTURE_BYTES}-byte capture bound",
            timeout.as_secs()
        ));
    }
    Ok(required)
}

fn verify_firefox_audio(path: &Path, ceiling: u64) -> Result<FirefoxAudioEvidence, String> {
    verify_tone_capture(path, ceiling, FIREFOX_AUDIO_ACTIVE_MS, false).map(|tone| tone.evidence)
}

/// A verified tone and where in its capture it was: the frames of its
/// first and last sample above the floor.
#[derive(Debug)]
struct ToneCapture {
    evidence: FirefoxAudioEvidence,
    first: usize,
    last: usize,
}

/// A WAV QEMU captured holds one span of the 440 Hz tone, `active_ms` long
/// within the inclusive bounds, and silence around it. The tone checks are
/// Firefox's; only the span's length is the caller's, and whether QEMU was
/// `killed` before it could finish the header (`validate_wav_header`).
fn verify_tone_capture(
    path: &Path,
    ceiling: u64,
    active_ms: (u64, u64),
    killed: bool,
) -> Result<ToneCapture, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() || metadata.len() < 44 {
        return Err(
            "QEMU did not produce a regular WAV capture with a complete header".to_string(),
        );
    }
    if metadata.len() > ceiling {
        return Err(format!(
            "QEMU WAV capture is {} bytes, over the {ceiling}-byte ceiling",
            metadata.len()
        ));
    }
    let mut file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let mut header = [0_u8; 44];
    file.read_exact(&mut header)
        .map_err(|error| format!("read {} header: {error}", path.display()))?;
    let data_len = validate_wav_header(&header, metadata.len(), killed)?;

    // A timeout-sized capture is hundreds of MiB because QEMU writes silence
    // for the whole boot. Scan it in one fixed buffer, then seek back and retain
    // only the already-bounded active span for the correlation calculation.
    let mut scratch = [0_u8; 64 * 1024];
    let mut remaining = data_len;
    let mut frame_base = 0_usize;
    let mut scan = FirefoxAudioScan::default();
    while remaining > 0 {
        let take = remaining.min(scratch.len());
        let window = scratch
            .get_mut(..take)
            .ok_or_else(|| "QEMU WAV scan window is out of bounds".to_string())?;
        file.read_exact(window)
            .map_err(|error| format!("read {} samples: {error}", path.display()))?;
        for (relative, frame) in window.chunks_exact(4).enumerate() {
            let left = i32::from(i16::from_le_bytes([
                frame.first().copied().unwrap_or(0),
                frame.get(1).copied().unwrap_or(0),
            ]))
            .abs();
            let right = i32::from(i16::from_le_bytes([
                frame.get(2).copied().unwrap_or(0),
                frame.get(3).copied().unwrap_or(0),
            ]))
            .abs();
            let frame_peak = left.max(right);
            scan.observe(frame_base.saturating_add(relative), frame_peak);
        }
        remaining -= take;
        frame_base = frame_base.saturating_add(take / 4);
    }
    let span = scan.finish()?;
    let first = span.first;
    let last = span.last;
    let active_frames = last
        .checked_sub(first)
        .and_then(|span| span.checked_add(1))
        .ok_or_else(|| "QEMU WAV active-frame span overflowed".to_string())?;
    let detail = span.detail();
    validate_tone_shape(
        active_frames,
        span.peak,
        span.longest_internal_quiet,
        active_ms,
    )
    .map_err(|error| format!("{error}; {detail}"))?;
    let active_bytes = active_frames
        .checked_mul(4)
        .ok_or_else(|| "QEMU WAV active-byte span overflowed".to_string())?;
    let active_offset = first
        .checked_mul(4)
        .and_then(|offset| offset.checked_add(44))
        .ok_or_else(|| "QEMU WAV active offset overflowed".to_string())?;
    let active_offset = u64::try_from(active_offset)
        .map_err(|_| "QEMU WAV active offset does not fit the host file API".to_string())?;
    file.seek(SeekFrom::Start(active_offset))
        .map_err(|error| format!("seek {} active samples: {error}", path.display()))?;
    let mut active = Vec::new();
    active
        .try_reserve_exact(active_bytes)
        .map_err(|_| "could not reserve the bounded QEMU WAV active span".to_string())?;
    active.resize(active_bytes, 0);
    file.read_exact(&mut active)
        .map_err(|error| format!("read {} active samples: {error}", path.display()))?;
    let evidence = verify_tone_active(&active, span.peak, span.longest_internal_quiet, active_ms)
        .map_err(|error| format!("{error}; {detail}"))?;
    Ok(ToneCapture {
        evidence,
        first,
        last,
    })
}

#[cfg(test)]
fn verify_firefox_audio_bytes(bytes: &[u8]) -> Result<FirefoxAudioEvidence, String> {
    let data_len = validate_wav_header(bytes, bytes.len() as u64, false)?;
    let data = bytes
        .get(44..)
        .ok_or_else(|| "QEMU WAV capture has no sample data".to_string())?;
    if data.len() != data_len {
        return Err("QEMU WAV data length is inconsistent".to_string());
    }
    let span = firefox_audio_active_span(data)?;
    let first = span.first;
    let last = span.last;
    let active_end = last
        .checked_add(1)
        .and_then(|frame| frame.checked_mul(4))
        .ok_or_else(|| "QEMU WAV active end overflowed".to_string())?;
    let active_start = first
        .checked_mul(4)
        .ok_or_else(|| "QEMU WAV active start overflowed".to_string())?;
    let active = data
        .get(active_start..active_end)
        .ok_or_else(|| "QEMU WAV active span is truncated".to_string())?;
    verify_tone_active(
        active,
        span.peak,
        span.longest_internal_quiet,
        FIREFOX_AUDIO_ACTIVE_MS,
    )
    .map_err(|error| format!("{error}; {}", span.detail()))
}

/// The capture's data length, from a header that must be QEMU's exact
/// 48 kHz stereo S16 one. QEMU writes the two sizes when it closes the file;
/// a QEMU this run `killed` first leaves the zeros it opened with, and then
/// the file's own length, cut to whole frames, is what it wrote.
fn validate_wav_header(bytes: &[u8], actual_file: u64, killed: bool) -> Result<usize, String> {
    if bytes.get(..4) != Some(b"RIFF")
        || bytes.get(8..12) != Some(b"WAVE")
        || bytes.get(12..16) != Some(b"fmt ")
        || bytes.get(36..40) != Some(b"data")
    {
        return Err("QEMU WAV capture does not have the canonical RIFF/PCM layout".to_string());
    }
    let unfinished = killed && wav_u32(bytes, 4)? == 0 && wav_u32(bytes, 40)? == 0;
    let declared_file = if unfinished {
        actual_file
    } else {
        u64::from(wav_u32(bytes, 4)?).saturating_add(8)
    };
    if declared_file != actual_file
        || wav_u32(bytes, 16)? != 16
        || wav_u16(bytes, 20)? != 1
        || wav_u16(bytes, 22)? != FIREFOX_AUDIO_CHANNELS
        || wav_u32(bytes, 24)? != FIREFOX_AUDIO_RATE
        || wav_u32(bytes, 28)? != FIREFOX_AUDIO_RATE.saturating_mul(4)
        || wav_u16(bytes, 32)? != 4
        || wav_u16(bytes, 34)? != 16
    {
        return Err("QEMU WAV capture is not exact 48 kHz stereo signed 16-bit PCM".to_string());
    }
    if killed && !unfinished {
        return Err(
            "QEMU was killed before closing its WAV, which then keeps zero sizes, and this one \
             has others"
                .to_string(),
        );
    }
    if unfinished {
        let written = actual_file.saturating_sub(44);
        return usize::try_from(written - written % 4)
            .map_err(|_| "QEMU WAV data length does not fit memory".to_string());
    }
    let data_len = usize::try_from(wav_u32(bytes, 40)?)
        .map_err(|_| "QEMU WAV data length does not fit memory".to_string())?;
    if (data_len as u64).saturating_add(44) != actual_file || !data_len.is_multiple_of(4) {
        return Err("QEMU WAV data length is inconsistent or not frame-aligned".to_string());
    }
    Ok(data_len)
}

#[derive(Debug, Default)]
struct FirefoxAudioScan {
    first: Option<usize>,
    last: Option<usize>,
    peak: i32,
    above_floor: usize,
    quiet_after_active: usize,
    longest_internal_quiet: usize,
}

impl FirefoxAudioScan {
    fn observe(&mut self, frame: usize, frame_peak: i32) {
        self.peak = self.peak.max(frame_peak);
        if frame_peak >= FIREFOX_AUDIO_ACTIVE_FLOOR {
            if self.first.is_none() {
                self.first = Some(frame);
            } else {
                self.longest_internal_quiet =
                    self.longest_internal_quiet.max(self.quiet_after_active);
            }
            self.last = Some(frame);
            self.above_floor = self.above_floor.saturating_add(1);
            self.quiet_after_active = 0;
        } else if self.first.is_some() {
            self.quiet_after_active = self.quiet_after_active.saturating_add(1);
        }
    }

    fn finish(self) -> Result<FirefoxAudioSpan, String> {
        let first = self
            .first
            .ok_or_else(|| "QEMU WAV capture is silent".to_string())?;
        let last = self
            .last
            .ok_or_else(|| "QEMU WAV capture has no active tail".to_string())?;
        Ok(FirefoxAudioSpan {
            first,
            last,
            peak: self.peak,
            above_floor: self.above_floor,
            longest_internal_quiet: self.longest_internal_quiet,
        })
    }
}

#[derive(Debug)]
struct FirefoxAudioSpan {
    first: usize,
    last: usize,
    peak: i32,
    above_floor: usize,
    longest_internal_quiet: usize,
}

impl FirefoxAudioSpan {
    fn detail(&self) -> String {
        format!(
            "active frames span {}..={}; {} frames reached the {}-sample floor; longest internal quiet run was {} frames",
            self.first,
            self.last,
            self.above_floor,
            FIREFOX_AUDIO_ACTIVE_FLOOR,
            self.longest_internal_quiet
        )
    }
}

#[cfg(test)]
fn firefox_audio_active_span(data: &[u8]) -> Result<FirefoxAudioSpan, String> {
    let frames = data.len() / 4;
    let mut scan = FirefoxAudioScan::default();
    for frame in 0..frames {
        let left = i32::from(wav_sample(data, frame, 0)?).abs();
        let right = i32::from(wav_sample(data, frame, 1)?).abs();
        scan.observe(frame, left.max(right));
    }
    scan.finish()
}

fn validate_tone_shape(
    active_frames: usize,
    peak: i32,
    longest_internal_quiet: usize,
    (min_ms, max_ms): (u64, u64),
) -> Result<u64, String> {
    let active_ms = (active_frames as u64).saturating_mul(1_000) / u64::from(FIREFOX_AUDIO_RATE);
    if !(min_ms..=max_ms).contains(&active_ms) {
        return Err(format!(
            "QEMU WAV active span is {active_ms} ms, outside {min_ms}..={max_ms} ms"
        ));
    }
    if peak < FIREFOX_AUDIO_MIN_PEAK {
        return Err(format!(
            "QEMU WAV peak {peak} is below the {FIREFOX_AUDIO_MIN_PEAK}-sample floor"
        ));
    }
    if longest_internal_quiet > FIREFOX_AUDIO_MAX_INTERNAL_QUIET_FRAMES {
        return Err(format!(
            "QEMU WAV internal quiet run is {longest_internal_quiet} frames, over the \
             {FIREFOX_AUDIO_MAX_INTERNAL_QUIET_FRAMES}-frame bound"
        ));
    }
    Ok(active_ms)
}

/// Whether the tone played at the level the volume keys left: each channel's
/// AC RMS within `FIREFOX_AUDIO_KEYED_RMS_TOLERANCE` of the unity tone's
/// times the cubic taper td-audio applies to its output.
fn firefox_audio_keyed_level(
    admission: &Alloc,
    left_ac_rms: f64,
    right_ac_rms: f64,
) -> Result<(), String> {
    let expected = FIREFOX_AUDIO_UNITY_AC_RMS * FIREFOX_AUDIO_KEYED_LEVEL.powi(3);
    let (low, high) = (
        expected * (1.0 - FIREFOX_AUDIO_KEYED_RMS_TOLERANCE),
        expected * (1.0 + FIREFOX_AUDIO_KEYED_RMS_TOLERANCE),
    );
    if [left_ac_rms, right_ac_rms]
        .iter()
        .all(|rms| (low..=high).contains(rms))
    {
        return Ok(());
    }
    Err(td_engine::allocation::format_in(
        admission,
        format_args!(
            "QEMU WAV per-channel AC RMS is {left_ac_rms:.1}/{right_ac_rms:.1}, not the \
         {expected:.1} the volume keys' {:.0}% output plays a quarter-gain tone at \
         ({low:.1}-{high:.1})",
            FIREFOX_AUDIO_KEYED_LEVEL * 100.0
        ),
    )
    .unwrap_or_default())
}

fn verify_tone_active(
    data: &[u8],
    peak: i32,
    longest_internal_quiet: usize,
    bounds: (u64, u64),
) -> Result<FirefoxAudioEvidence, String> {
    if !data.len().is_multiple_of(4) {
        return Err("QEMU WAV active span is not frame-aligned".to_string());
    }
    let active_frames = data.len() / 4;
    let active_ms = validate_tone_shape(active_frames, peak, longest_internal_quiet, bounds)?;
    let fit = fit_firefox_tone(data, active_frames)?;
    if fit.left_ac_rms < FIREFOX_AUDIO_MIN_AC_RMS || fit.right_ac_rms < FIREFOX_AUDIO_MIN_AC_RMS {
        return Err(format!(
            "QEMU WAV per-channel AC RMS is {:.1}/{:.1}, below \
             {FIREFOX_AUDIO_MIN_AC_RMS:.1}",
            fit.left_ac_rms, fit.right_ac_rms
        ));
    }
    let left_crossing_hz = zero_crossing_hertz(data, active_frames, 0)?;
    let right_crossing_hz = zero_crossing_hertz(data, active_frames, 1)?;
    if !(FIREFOX_AUDIO_MIN_HZ..=FIREFOX_AUDIO_MAX_HZ).contains(&left_crossing_hz)
        || !(FIREFOX_AUDIO_MIN_HZ..=FIREFOX_AUDIO_MAX_HZ).contains(&right_crossing_hz)
    {
        return Err(format!(
            "QEMU WAV zero-crossing frequency is {left_crossing_hz:.2}/{right_crossing_hz:.2} \
             Hz, outside {FIREFOX_AUDIO_MIN_HZ:.0}..={FIREFOX_AUDIO_MAX_HZ:.0} Hz"
        ));
    }
    validate_firefox_tone_correlation(fit)?;
    Ok(FirefoxAudioEvidence {
        active_ms,
        peak,
        fitted_hz: fit.hertz,
        left_crossing_hz,
        right_crossing_hz,
        left_ac_rms: fit.left_ac_rms,
        right_ac_rms: fit.right_ac_rms,
        left_correlation: fit.left_correlation,
        right_correlation: fit.right_correlation,
        left_transient_windows: fit.left_transient_windows,
        right_transient_windows: fit.right_transient_windows,
        left_transient_runs: fit.left_transient_runs,
        right_transient_runs: fit.right_transient_runs,
    })
}

fn validate_boot_plan_tokens(extra_append: &str) -> Result<(), String> {
    let has = |token| {
        extra_append
            .split_ascii_whitespace()
            .any(|candidate| candidate == token)
    };
    if has(NETTEST_CMDLINE_TOKEN) && has(FIREFOX_INPUT_CMDLINE_TOKEN) {
        return Err(format!(
            "the {NETTEST_CMDLINE_TOKEN} public-navigation plan and \
             {FIREFOX_INPUT_CMDLINE_TOKEN} local-fixture input plan are mutually exclusive"
        ));
    }
    // While the open-with card is up every key is the card's, so the PDF open
    // evidence and Firefox's keyboard input never share a boot.
    if has(PDF_OPEN_CMDLINE_TOKEN)
        && (has(FIREFOX_INPUT_CMDLINE_TOKEN) || !has(AUTOTEST_CMDLINE_TOKEN))
    {
        return Err(
            "the PDF open evidence's token requires the autotest token and \
                    excludes Firefox's input token"
                .into(),
        );
    }
    let autotest = has(AUTOTEST_CMDLINE_TOKEN);
    let input = has(FIREFOX_INPUT_CMDLINE_TOKEN);
    let audit = has(FIREFOX_AUDIT_CMDLINE_TOKEN);
    let kernel_audit = has(KERNEL_AUDIT_CMDLINE_TOKEN);
    let kernel_audit_off = has(KERNEL_AUDIT_OFF_CMDLINE_TOKEN);
    let backlog = has(FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN);
    let log_buffer = has(FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN);
    if audit != kernel_audit
        || audit != backlog
        || audit != log_buffer
        || (kernel_audit && kernel_audit_off)
        || (audit && (!autotest || !input))
    {
        return Err(format!(
            "{FIREFOX_AUDIT_CMDLINE_TOKEN}, \
             {KERNEL_AUDIT_CMDLINE_TOKEN}, \
             {FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN}, and \
             {FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN} must be complete and require \
             {AUTOTEST_CMDLINE_TOKEN} plus {FIREFOX_INPUT_CMDLINE_TOKEN}"
        ));
    }
    Ok(())
}

/// Whether what follows a marker on its line is a kernel record. Kernel output
/// can arrive between a program's line and its newline, and Linux 7.3's threaded
/// 8250 console appears to make that routine. A record opens with a letter,
/// unlike a further field, a suffix or a digit running a value on, and has ": "
/// or ", " in it. A value that runs on in letters and then meets a record cannot
/// be told from this; that takes a wrong value and a splice at once.
fn is_kernel_record(tail: &[u8]) -> bool {
    tail.first().is_some_and(u8::is_ascii_alphabetic)
        && tail.windows(2).any(|pair| pair == b": " || pair == b", ")
}

/// Whether a console line reports exactly `marker`, with or without a kernel
/// record on the end of it.
fn reports_marker(line: &str, marker: &str) -> bool {
    match line.trim_end().strip_prefix(marker) {
        Some("") => true,
        Some(record) => is_kernel_record(record.as_bytes()),
        None => false,
    }
}

/// `lines`, in order, are `markers` and no others, each as `reports_marker`
/// reads it.
fn reports_markers(lines: &[&str], markers: &[impl AsRef<str>]) -> bool {
    lines.len() == markers.len()
        && lines
            .iter()
            .zip(markers)
            .all(|(line, marker)| reports_marker(line, marker.as_ref()))
}

fn format_end_reason(end: EndReason, target_seen: bool) -> String {
    match end {
        EndReason::MarkerSeen => "the marker was seen".to_string(),
        EndReason::QemuExited(status) if target_seen => {
            format!("qemu exited on its own after the marker ({status})")
        }
        EndReason::QemuExited(status) => {
            format!("qemu exited on its own before the marker ({status})")
        }
        EndReason::TimedOut(secs) if target_seen => {
            format!("qemu did not finish within the {secs}s ceiling after the marker; it was killed")
        }
        EndReason::TimedOut(secs) => {
            format!("no marker within the {secs}s ceiling; qemu was killed")
        }
        EndReason::Flooded(bytes) if target_seen => format!(
            "console+diagnostic output flooded past the {MAX_CONSOLE_BYTES}-byte on-disk ceiling \
             after the marker ({bytes} bytes across console.log + diag.log); qemu was killed"
        ),
        EndReason::Flooded(bytes) => format!(
            "console+diagnostic output flooded past the {MAX_CONSOLE_BYTES}-byte on-disk ceiling \
             without reaching the marker ({bytes} bytes across console.log + diag.log); qemu was killed"
        ),
        EndReason::AudioFlooded { bytes, ceiling } if target_seen => format!(
            "Firefox QEMU WAV capture exceeded its {ceiling}-byte timeout-derived ceiling after \
             the marker ({bytes} bytes); qemu was killed"
        ),
        EndReason::AudioFlooded { bytes, ceiling } => format!(
            "Firefox QEMU WAV capture exceeded its {ceiling}-byte timeout-derived ceiling without \
             reaching the marker ({bytes} bytes); qemu was killed"
        ),
    }
}

/// Read whatever new bytes are available on the console file into `buf`, opening
/// it lazily (qemu creates it after spawn). Keeps only the last CAP bytes and
/// latches protocol evidence before trimming so early boot markers remain
/// authoritative. Bounded by DRAIN_BUDGET per call so a flooding guest can't
/// starve the outer deadline check. Marker-killed modes may return on a newly
/// seen target; persistent and final drains consume the whole available budget.
enum DrainProgress {
    Complete,
    More,
}

fn drain_console(
    path: &Path,
    file: &mut Option<File>,
    buf: &mut Vec<u8>,
    marker: &[u8],
    stop_on_new_target: bool,
    evidence: &mut ConsoleEvidence,
) -> Result<DrainProgress, String> {
    if file.is_none() {
        match File::open(path) {
            Ok(opened) => *file = Some(opened),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DrainProgress::Complete);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Ok(DrainProgress::More);
            }
            Err(error) => {
                return Err(format!("open qemu console {}: {error}", path.display()));
            }
        }
    }
    let target_was_seen = evidence.target;
    let overlap = evidence_marker_max_len(marker).saturating_sub(1);
    let Some(f) = file.as_mut() else {
        return Ok(DrainProgress::Complete);
    };
    let mut chunk = [0u8; 8192];
    let mut drained = 0usize;
    while drained < DRAIN_BUDGET {
        match f.read(&mut chunk) {
            Ok(0) => return Ok(DrainProgress::Complete),
            Ok(n) => {
                if let Some(slice) = chunk.get(..n) {
                    let prior_len = buf.len();
                    buf.extend_from_slice(slice);
                    drained += n;
                    let scan_from = prior_len.saturating_sub(overlap).saturating_sub(1);
                    // Read before the widening below: a window that begins
                    // at the stream's first byte began there before it was
                    // widened, and the flag must not depend on where a line
                    // happens to start.
                    let at_stream_start = scan_from == 0;
                    // Back to the start of that line, so a screen record the
                    // seam split is presented with its prefix and blanked.
                    let scan_from = line_start(buf, scan_from, SCREEN_RECORD_LOOKBACK);
                    let scan = buf.get(scan_from..).unwrap_or(buf.as_slice());
                    latch_console_evidence_from(evidence, scan, marker, at_stream_start);
                    if buf.len() > CAP {
                        let drop = buf.len() - CAP;
                        buf.drain(..drop);
                    }
                    if stop_on_new_target && !target_was_seen && evidence.target {
                        // Return once when the target first appears so marker-killed
                        // modes react immediately. Persistent modes resume draining
                        // normally on the next poll.
                        return Ok(DrainProgress::More);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Ok(DrainProgress::More);
            }
            Err(error) => {
                return Err(format!("read qemu console {}: {error}", path.display()));
            }
        }
    }
    Ok(DrainProgress::More)
}

fn drain_console_to_eof(
    path: &Path,
    file: &mut Option<File>,
    buf: &mut Vec<u8>,
    marker: &[u8],
    evidence: &mut ConsoleEvidence,
) -> Result<(), String> {
    for _ in 0..FINAL_DRAIN_PASSES {
        match drain_console(path, file, buf, marker, false, evidence)? {
            DrainProgress::Complete => return Ok(()),
            DrainProgress::More => {}
        }
    }
    Err(format!(
        "qemu console {} did not reach EOF within {FINAL_DRAIN_PASSES} bounded final-drain passes",
        path.display()
    ))
}

fn evidence_marker_max_len(target: &[u8]) -> usize {
    [
        target.len(),
        GREETER_MARKER.len(),
        td_boot_protocol::CURRENT_REJECTED_MARKER.len(),
        td_boot_protocol::ATTEMPT_CONSUMED_MARKER.len(),
        td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER.len(),
        BOOKKEEPING_UNAVAILABLE_MARKER.len(),
        td_boot_protocol::SELECTED_CURRENT_MARKER.len() + 1 + 64,
        td_boot_protocol::SELECTED_PREVIOUS_MARKER.len() + 1 + 64,
        SYSTEM_ROOT_RO_MARKER.len(),
        SYSTEM_ETC_RO_MARKER.len(),
        SYSTEM_ETC_MUTABLE_MARKER.len(),
        SYSTEM_LOGIN_DIRECTORY_MARKER.len(),
        TD_FIRSTBOOT_NEW_MARKER.len(),
        TD_FIRSTBOOT_STABLE_MARKER.len(),
        TD_PRINCIPALS_MARKER.len(),
        exact_line_window(TD_COMPOSITOR_DEVICES_PRIVATE_MARKER),
        TD_FIRSTBOOT_HOST_KEY_PREFIX.len() + HOST_KEY_MAX,
        OS_RELEASE_BUILD_PREFIX.len() + HOST_KEY_MAX,
        SYSTEM_STATE_WRITABLE_MARKER.len(),
        SYSTEM_STATE_OWNER_MARKER.len(),
        UUTILS_RUNTIME_MARKER.len(),
        RIPGREP_FD_RUNTIME_MARKER.len(),
        GIT_RUNTIME_MARKER.len(),
        SSHD_MARKER.len(),
        ROOT_SSH_REFUSED_MARKER.len(),
        SSHD_JAIL_MARKER.len(),
        SU_ABSENT_MARKER.len(),
        TD_UTIL_RUNTIME_MARKER.len(),
        TD_TXT_RUNTIME_MARKER.len(),
        TD_INIT_RUNTIME_MARKER.len(),
        TD_LOGIN_RUNTIME_MARKER.len(),
        TD_BUSD_RUNTIME_MARKER.len(),
        // One entry each, not one doing double duty: a report longer than
        // the window is dropped at a chunk boundary and surfaces as "the
        // marker was absent", which reads as a broken card rather than as a
        // retention bug.
        WAYLAND_CONSOLE_PREFIX.len() + TD_COMPOSITOR_KMS_MARKER.len() + 1 + DRM_REPORT_MAX,
        WAYLAND_CONSOLE_PREFIX.len() + TD_COMPOSITOR_FLIP_MARKER.len() + 1 + DRM_REPORT_MAX,
        exact_line_window(TD_SECRET_CONSOLE_MARKER),
        exact_line_window(TD_PORTAL_CONSOLE_MARKER),
        exact_line_window(TD_PORTAL_REQUEST_CONSOLE_MARKER),
        exact_line_window(TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER),
        TD_SANDBOX_KERNEL_MARKER.len(),
        TD_JAIL_TRANSITION_MARKER.len(),
        exact_line_window(TD_JAIL_SECCOMP_PROBE_MARKER),
        exact_line_window(TD_JAIL_KILL_REAPS_MARKER),
        exact_line_window(TD_FIREFOX_BOOT_MARKER),
        exact_line_window(TD_FIREFOX_CONTENT_MARKER),
        exact_line_window(TD_FIREFOX_SUPPORT_MARKER),
        exact_line_window(TD_TERMINAL_AUTHORITY_ARMED_MARKER),
        exact_line_window(TD_TERMINAL_AUTHORITY_READY_MARKER),
        exact_line_window(TD_TERMINAL_AUTHORITY_MARKER),
        exact_line_window(TD_FIREFOX_INPUT_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_INPUT_FOCUSED_MARKER),
        exact_line_window(TD_FIREFOX_INPUT_MENU_MARKER),
        exact_line_window(TD_FIREFOX_INPUT_MARKER),
        TD_TERM_CLIPBOARD_FOCUS_PREFIX.len().saturating_add(12),
        TD_TERM_CLIPBOARD_TARGET_PREFIX.len().saturating_add(96),
        exact_line_window(TD_TERM_CLIPBOARD_SELECTION_MARKER),
        exact_line_window(TD_TERM_CLIPBOARD_MARKER),
        exact_line_window(TD_TERM_CLIPBOARD_SENT_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER),
        exact_line_window(TD_FIREFOX_INPUT_FAILED_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_RETRY_MARKER),
        exact_line_window(TD_FIREFOX_CLIPBOARD_MARKER),
        exact_line_window(TD_FIREFOX_DOWNLOAD_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_DOWNLOAD_MARKER),
        exact_line_window(TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER),
        exact_line_window(TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER),
        TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX
            .len()
            .saturating_add(256),
        exact_line_window(TD_FIREFOX_FILE_CHOOSER_MARKER),
        exact_line_window(TD_FIREFOX_SOAK_MARKER),
        exact_line_window(TD_FIREFOX_SECCOMP_AUDIT_MARKER),
        (WAYLAND_CONSOLE_PREFIX.len() + TD_APPLICATION_CURSOR_PREFIX.len()).saturating_add(32),
        WAYLAND_CONSOLE_PREFIX.len() + exact_line_window(TD_VOLUME_UNAVAILABLE_MARKER),
        WAYLAND_CONSOLE_PREFIX.len() + exact_line_window("TD-VOLUME level=100 muted=yes"),
        TD_PROFILER_EVIDENCE_CONSOLE_PREFIX
            .len()
            .saturating_add(exact_line_window(TD_PROFILER_ATTRIBUTION_MARKER)),
        INITRAMFS_FREED_MARKER.len(),
        TD_WAYLAND_RUNTIME_MARKER.len(),
        TD_POINTER_ABSOLUTE_MARKER.len(),
        TD_TERM_RUNTIME_MARKER.len(),
        exact_line_window(TD_FETCH_BOOT_MARKER),
        exact_line_window(TD_SOFTWARE_INSTALL_MARKER),
        exact_line_window(TD_GRANT_REQUEST_MARKER),
        exact_line_window(TD_SANDBOX_ACCOUNT_MARKER),
        exact_line_window(TD_AGENT_WORKSPACE_MARKER),
        exact_line_window(TD_MAIL_BOOT_MARKER),
        exact_line_window(TD_NEWS_BOOT_MARKER),
        exact_line_window(TD_WEB_BOOT_MARKER),
        exact_line_window(TD_WEB_LINK_MARKER),
        exact_line_window(TD_PDF_BOOT_MARKER),
        exact_line_window(TD_PDF_CARD_READY_MARKER),
        exact_line_window(TD_PDF_OPENED_MARKER),
        exact_line_window(TD_APPLICATIONS_PLACED_MARKER),
        SYSTEM_PERSIST_WRITE_MARKER.len(),
        SYSTEM_PERSIST_READ_MARKER.len(),
        SYSTEM_BOOT_SUCCESS_MARKER.len(),
        SYSTEM_DEPLOY_INSTALL_MARKER.len(),
        SYSTEM_DEPLOY_ROLLBACK_MARKER.len(),
        SYSTEM_SHUTDOWN_MARKER.len(),
        SYSTEM_NET_UP_MARKER.len(),
        SYSTEM_NET_RESOLVE_MARKER.len(),
        SYSTEM_NET_REACH_MARKER.len(),
        GIT_HTTPS_RUNTIME_MARKER.len(),
        exact_line_window(FIREFOX_NETWORK_RUNTIME_MARKER),
        KEXEC_STAGE1_MARKER.len(),
        "Kernel panic".len(),
    ]
    .into_iter()
    .fold(0, usize::max)
}

/// td-term copies a `--command` child's last screen to the console when the
/// child ends badly, one record per row, each beginning so and naming the
/// program in parentheses after it. A screen is a jailed application's
/// text.
const TD_TERM_LAST_SCREEN_PREFIX: &str = "td-term: last screen";

/// How far back a scan window is widened to reach the start of its first
/// line: the widest row td-term can carry, at four bytes a cell, plus its
/// widest program name at four bytes a character, plus the prefix around
/// the name. A line longer than that is not a screen record; the test pins
/// the two widths to the compositor's constants.
const SCREEN_RECORD_LOOKBACK: usize = 4 * 16_384 + 4 * 32 + 32;

/// The start of the line `from` is on: one past the last newline before it,
/// looking back at most `bound` bytes, and `bound` bytes back when there is
/// none.
fn line_start(buf: &[u8], from: usize, bound: usize) -> usize {
    let floor = from.saturating_sub(bound);
    buf.get(floor..from)
        .and_then(|span| span.iter().rposition(|&byte| byte == b'\n'))
        .map_or(floor, |at| floor.saturating_add(at).saturating_add(1))
}

/// The window with every screen record blanked: a marker on a jailed
/// application's screen is not evidence, and a program that printed
/// `Kernel panic` before dying did not panic the kernel. Blanked to spaces
/// in a copy, so every offset and line terminator stays where it was and
/// the line-anchored latches see the framing they saw; the retained console
/// keeps the records, which are the diagnostic. A record runs from its
/// prefix to the end of the line, wherever in the line the prefix stands:
/// td-term begins a report on a fresh line, but a writer whose line was
/// unfinished when the report went out leaves the first record after its
/// text, and nothing but td-term writes the prefix. `drain_console` widens
/// its window back to the start of its first line, so a record the read
/// seam split is seen with its prefix.
fn without_screen_records(window: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let prefix = TD_TERM_LAST_SCREEN_PREFIX.as_bytes();
    let mut blanked: Option<Vec<u8>> = None;
    let mut at = 0;
    while at < window.len() {
        let rest = window.get(at..).unwrap_or_default();
        let line_end = rest
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(window.len(), |length| at.saturating_add(length));
        let line = rest.get(..line_end.saturating_sub(at)).unwrap_or_default();
        // `windows` wants a width above zero; the prefix is a non-empty constant.
        if let Some(begins) = line.windows(prefix.len()).position(|word| word == prefix) {
            let copy = blanked.get_or_insert_with(|| window.to_vec());
            if let Some(record) = copy.get_mut(at.saturating_add(begins)..line_end) {
                record.fill(b' ');
            }
        }
        at = line_end.saturating_add(1);
    }
    blanked.map_or(std::borrow::Cow::Borrowed(window), std::borrow::Cow::Owned)
}

/// The marker, its line ending, and a kernel record that may land before it.
fn exact_line_window(marker: &str) -> usize {
    marker
        .len()
        .saturating_add(3)
        .saturating_add(KERNEL_RECORD_MAX)
}

#[cfg(test)]
fn latch_console_evidence(evidence: &mut ConsoleEvidence, buf: &[u8], target: &[u8]) {
    latch_console_evidence_from(evidence, buf, target, true);
}

fn latch_console_evidence_from(
    evidence: &mut ConsoleEvidence,
    buf: &[u8],
    target: &[u8],
    starts_at_stream_boundary: bool,
) {
    let buf = without_screen_records(buf);
    let buf: &[u8] = &buf;
    latch_marker(&mut evidence.target, buf, target);
    latch_marker(&mut evidence.greeter, buf, GREETER_MARKER.as_bytes());
    latch_marker(
        &mut evidence.current_rejected,
        buf,
        td_boot_protocol::CURRENT_REJECTED_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.attempt_consumed,
        buf,
        td_boot_protocol::ATTEMPT_CONSUMED_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.attempts_exhausted,
        buf,
        td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.bookkeeping_unavailable,
        buf,
        BOOKKEEPING_UNAVAILABLE_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.selected_current,
        buf,
        td_boot_protocol::SELECTED_CURRENT_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.selected_previous,
        buf,
        td_boot_protocol::SELECTED_PREVIOUS_MARKER.as_bytes(),
    );
    latch_selection_id(
        &mut evidence.selected_current_id,
        buf,
        td_boot_protocol::SELECTED_CURRENT_MARKER.as_bytes(),
    );
    latch_selection_id(
        &mut evidence.selected_previous_id,
        buf,
        td_boot_protocol::SELECTED_PREVIOUS_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.root_read_only,
        buf,
        SYSTEM_ROOT_RO_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.etc_read_only,
        buf,
        SYSTEM_ETC_RO_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.etc_mutable,
        buf,
        SYSTEM_ETC_MUTABLE_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.login_directory,
        buf,
        SYSTEM_LOGIN_DIRECTORY_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.firstboot_new,
        buf,
        TD_FIRSTBOOT_NEW_MARKER.as_bytes(),
    );
    latch_line_marker(
        &mut evidence.compositor_devices_private,
        buf,
        TD_COMPOSITOR_DEVICES_PRIVATE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_marker(
        &mut evidence.principals_enrolled,
        buf,
        TD_PRINCIPALS_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.firstboot_stable,
        buf,
        TD_FIRSTBOOT_STABLE_MARKER.as_bytes(),
    );
    latch_host_key(
        &mut evidence.host_key,
        buf,
        TD_FIRSTBOOT_HOST_KEY_PREFIX.as_bytes(),
    );
    latch_os_release_build(
        &mut evidence.os_release_build,
        buf,
        OS_RELEASE_BUILD_PREFIX.as_bytes(),
    );
    latch_marker(
        &mut evidence.state_writable,
        buf,
        SYSTEM_STATE_WRITABLE_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.state_owner,
        buf,
        SYSTEM_STATE_OWNER_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.uutils_runtime,
        buf,
        UUTILS_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.ripgrep_fd_runtime,
        buf,
        RIPGREP_FD_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.git_runtime,
        buf,
        GIT_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(&mut evidence.sshd, buf, SSHD_MARKER.as_bytes());
    latch_marker(
        &mut evidence.root_ssh_refused,
        buf,
        ROOT_SSH_REFUSED_MARKER.as_bytes(),
    );
    latch_marker(&mut evidence.sshd_jail, buf, SSHD_JAIL_MARKER.as_bytes());
    latch_marker(&mut evidence.su_absent, buf, SU_ABSENT_MARKER.as_bytes());
    latch_marker(
        &mut evidence.td_util_runtime,
        buf,
        TD_UTIL_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_txt_runtime,
        buf,
        TD_TXT_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_init_runtime,
        buf,
        TD_INIT_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_login_runtime,
        buf,
        TD_LOGIN_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_busd_runtime,
        buf,
        TD_BUSD_RUNTIME_MARKER.as_bytes(),
    );
    latch_line_marker(
        &mut evidence.td_portal_runtime,
        buf,
        TD_PORTAL_CONSOLE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_secret_runtime,
        buf,
        TD_SECRET_CONSOLE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_portal_request_runtime,
        buf,
        TD_PORTAL_REQUEST_CONSOLE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_portal_unavailable_runtime,
        buf,
        TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_marker(
        &mut evidence.td_sandbox_kernel,
        buf,
        TD_SANDBOX_KERNEL_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_jail_transition,
        buf,
        TD_JAIL_TRANSITION_MARKER.as_bytes(),
    );
    latch_line_marker(
        &mut evidence.td_jail_seccomp,
        buf,
        TD_JAIL_SECCOMP_PROBE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_reported_line(
        &mut evidence.td_compositor_kms,
        buf,
        WAYLAND_CONSOLE_PREFIX.as_bytes(),
        TD_COMPOSITOR_KMS_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_marker(
        &mut evidence.td_compositor_kms_anywhere,
        buf,
        TD_COMPOSITOR_KMS_MARKER.as_bytes(),
    );
    latch_reported_line(
        &mut evidence.td_compositor_flip,
        buf,
        WAYLAND_CONSOLE_PREFIX.as_bytes(),
        TD_COMPOSITOR_FLIP_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_jail_kill_reaps,
        buf,
        TD_JAIL_KILL_REAPS_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox,
        buf,
        TD_FIREFOX_BOOT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_content,
        buf,
        TD_FIREFOX_CONTENT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_support,
        buf,
        TD_FIREFOX_SUPPORT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_terminal_authority_armed,
        buf,
        TD_TERMINAL_AUTHORITY_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_terminal_authority_ready,
        buf,
        TD_TERMINAL_AUTHORITY_READY_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_terminal_authority,
        buf,
        TD_TERMINAL_AUTHORITY_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_input_armed,
        buf,
        TD_FIREFOX_INPUT_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_input_focused,
        buf,
        TD_FIREFOX_INPUT_FOCUSED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_input_menu,
        buf,
        TD_FIREFOX_INPUT_MENU_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_input,
        buf,
        TD_FIREFOX_INPUT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_terminal_clipboard_focus(
        &mut evidence.td_term_clipboard_focus,
        buf,
        starts_at_stream_boundary,
    );
    latch_setup_shown(
        &mut evidence.td_setup_shown,
        &mut evidence.td_setup_lost,
        buf,
        starts_at_stream_boundary,
    );
    latch_terminal_clipboard_target(
        &mut evidence.td_term_clipboard_target,
        buf,
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_term_clipboard_selection,
        buf,
        TD_TERM_CLIPBOARD_SELECTION_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_term_clipboard,
        buf,
        TD_TERM_CLIPBOARD_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_term_clipboard_sent,
        buf,
        TD_TERM_CLIPBOARD_SENT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_refocus_armed,
        buf,
        TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_window_armed,
        buf,
        TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_session_ready,
        buf,
        TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_input_failed,
        buf,
        TD_FIREFOX_INPUT_FAILED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_focus_retry_one,
        buf,
        TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_focus_retry_two,
        buf,
        TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_armed,
        buf,
        TD_FIREFOX_CLIPBOARD_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard_retry,
        buf,
        TD_FIREFOX_CLIPBOARD_RETRY_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_clipboard,
        buf,
        TD_FIREFOX_CLIPBOARD_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_download_armed,
        buf,
        TD_FIREFOX_DOWNLOAD_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_download,
        buf,
        TD_FIREFOX_DOWNLOAD_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_file_chooser_refocus_armed,
        buf,
        TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_file_chooser_armed,
        buf,
        TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_file_chooser_focused,
        buf,
        TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_portal_file_chooser_presentation(
        &mut evidence.td_firefox_file_chooser_presented,
        buf,
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_file_chooser,
        buf,
        TD_FIREFOX_FILE_CHOOSER_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_soak,
        buf,
        TD_FIREFOX_SOAK_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_firefox_seccomp_audit,
        buf,
        TD_FIREFOX_SECCOMP_AUDIT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_application_cursor(
        &mut evidence.td_application_cursor,
        buf,
        starts_at_stream_boundary,
    );
    let steps = evidence.volume_from.steps();
    for (found, marker) in evidence.td_volume_steps.iter_mut().zip(steps) {
        latch_prefixed_line_marker(
            found,
            buf,
            WAYLAND_CONSOLE_PREFIX.as_bytes(),
            marker.as_bytes(),
            starts_at_stream_boundary,
        );
    }
    latch_prefixed_line_marker(
        &mut evidence.td_volume_unavailable,
        buf,
        WAYLAND_CONSOLE_PREFIX.as_bytes(),
        TD_VOLUME_UNAVAILABLE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_unexpected_volume(
        &mut evidence.td_volume_unexpected,
        buf,
        steps,
        starts_at_stream_boundary,
    );
    latch_prefixed_line_marker(
        &mut evidence.td_profiler_attribution,
        buf,
        TD_PROFILER_EVIDENCE_CONSOLE_PREFIX.as_bytes(),
        TD_PROFILER_ATTRIBUTION_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_marker(
        &mut evidence.initramfs_freed,
        buf,
        INITRAMFS_FREED_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_wayland_runtime,
        buf,
        TD_WAYLAND_RUNTIME_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_pointer_absolute,
        buf,
        TD_POINTER_ABSOLUTE_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.td_term_runtime,
        buf,
        TD_TERM_RUNTIME_MARKER.as_bytes(),
    );
    latch_line_marker(
        &mut evidence.td_fetch_ok,
        buf,
        TD_FETCH_BOOT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_software_install,
        buf,
        TD_SOFTWARE_INSTALL_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_grant_request,
        buf,
        TD_GRANT_REQUEST_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_agent_workspace,
        buf,
        TD_AGENT_WORKSPACE_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_sandbox_account,
        buf,
        TD_SANDBOX_ACCOUNT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_mail_running,
        buf,
        TD_MAIL_BOOT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_news_running,
        buf,
        TD_NEWS_BOOT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_web_running,
        buf,
        TD_WEB_BOOT_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_line_marker(
        &mut evidence.td_web_link_opened,
        buf,
        TD_WEB_LINK_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    for (seen, marker) in [
        (&mut evidence.td_pdf_running, TD_PDF_BOOT_MARKER),
        (&mut evidence.td_pdf_card_ready, TD_PDF_CARD_READY_MARKER),
        (&mut evidence.td_pdf_opened, TD_PDF_OPENED_MARKER),
    ] {
        latch_line_marker(seen, buf, marker.as_bytes(), starts_at_stream_boundary);
    }
    latch_line_marker(
        &mut evidence.td_applications_placed,
        buf,
        TD_APPLICATIONS_PLACED_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_marker(
        &mut evidence.persist_write,
        buf,
        SYSTEM_PERSIST_WRITE_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.persist_read,
        buf,
        SYSTEM_PERSIST_READ_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.boot_success,
        buf,
        SYSTEM_BOOT_SUCCESS_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.deploy_install,
        buf,
        SYSTEM_DEPLOY_INSTALL_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.deploy_rollback,
        buf,
        SYSTEM_DEPLOY_ROLLBACK_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.shutdown,
        buf,
        SYSTEM_SHUTDOWN_MARKER.as_bytes(),
    );
    latch_marker(&mut evidence.net_up, buf, SYSTEM_NET_UP_MARKER.as_bytes());
    latch_marker(
        &mut evidence.net_resolve,
        buf,
        SYSTEM_NET_RESOLVE_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.net_reach,
        buf,
        SYSTEM_NET_REACH_MARKER.as_bytes(),
    );
    latch_marker(
        &mut evidence.git_https,
        buf,
        GIT_HTTPS_RUNTIME_MARKER.as_bytes(),
    );
    latch_line_marker(
        &mut evidence.firefox_network,
        buf,
        FIREFOX_NETWORK_RUNTIME_MARKER.as_bytes(),
        starts_at_stream_boundary,
    );
    latch_marker(
        &mut evidence.kexec_stage1,
        buf,
        KEXEC_STAGE1_MARKER.as_bytes(),
    );
    latch_marker(&mut evidence.kernel_panic, buf, KERNEL_PANIC);
}

const KERNEL_PANIC: &[u8] = b"Kernel panic";

fn latch_marker(found: &mut bool, haystack: &[u8], marker: &[u8]) {
    if !*found {
        *found = contains(haystack, marker);
    }
}

/// The longest kernel record a marker latch is sure to read when a read's seam
/// falls inside it. A longer one can leave the marker unlatched.
const KERNEL_RECORD_MAX: usize = 1024;

fn latch_line_marker(
    found: &mut bool,
    haystack: &[u8],
    marker: &[u8],
    starts_at_stream_boundary: bool,
) {
    latch_prefixed_line_marker(found, haystack, b"", marker, starts_at_stream_boundary);
}

fn latch_prefixed_line_marker(
    found: &mut bool,
    haystack: &[u8],
    prefix: &[u8],
    marker: &[u8],
    starts_at_stream_boundary: bool,
) {
    if *found {
        return;
    }
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let Some(marker_at) = start.checked_add(prefix.len()) else {
            return;
        };
        let Some(after) = marker_at.checked_add(marker.len()) else {
            return;
        };
        if haystack.get(start..marker_at) != Some(prefix)
            || haystack.get(marker_at..after) != Some(marker)
        {
            continue;
        }
        let Some(rest) = haystack.get(after..) else {
            continue;
        };
        // A line not yet ended waits for the next read, which the window keeps it for.
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let line = rest.get(..end).unwrap_or_default();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || is_kernel_record(line) {
            *found = true;
            return;
        }
    }
}

/// Latch a whole `wayland: TD-VOLUME level=N muted=yes|no` line that is none
/// of the expected steps. Only a line that ends and reads exactly so counts:
/// one torn by a kernel record, or not yet ended, is left to the step latches
/// and the phase's deadline rather than read as a wrong level.
fn latch_unexpected_volume(
    found: &mut bool,
    haystack: &[u8],
    steps: &[&str],
    starts_at_stream_boundary: bool,
) {
    if *found {
        return;
    }
    let prefix = WAYLAND_CONSOLE_PREFIX.as_bytes();
    let level = TD_VOLUME_LEVEL_PREFIX.as_bytes();
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let Some(rest) = haystack.get(start..) else {
            return;
        };
        let Some(line) = rest.strip_prefix(prefix) else {
            continue;
        };
        let Some(end) = line.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let line = line.get(..end).unwrap_or_default();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(reading) = line.strip_prefix(level) else {
            continue;
        };
        let digits = reading
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let well_formed = (1..=3).contains(&digits)
            && matches!(
                reading.get(digits..),
                Some(b" muted=no") | Some(b" muted=yes")
            );
        if well_formed && !steps.iter().any(|marker| marker.as_bytes() == line) {
            *found = true;
            return;
        }
    }
}

/// Latch a whole line that follows a marker, rather than the fact of one.
///
/// Modelled on `latch_prefixed_line_marker`: the marker must begin a line. What
/// differs is that the rest of the line is kept, because for this marker the
/// rest of the line IS the evidence.
///
/// That rule stops a marker printed MID-LINE and nothing more. It is not an
/// anti-forgery property and an earlier comment here said it was: anything that
/// can write to this console can write a newline followed by the marker. What
/// actually makes the genuine report the one that is read is that this latches
/// the FIRST match and the probe runs before anything a client could drive --
/// the same standing of every boolean marker beside it, no weaker and no
/// stronger.
///
/// A line longer than `DRM_REPORT_MAX` is skipped rather than truncated. A
/// truncated report would be read as a shorter, well-formed one, and the
/// fields the check goes on to assert would come from a line nobody wrote.
fn latch_reported_line(
    found: &mut Option<String>,
    haystack: &[u8],
    prefix: &[u8],
    marker: &[u8],
    starts_at_stream_boundary: bool,
) {
    if found.is_some() {
        return;
    }
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let (Some(marker_at), Some(after)) = (
            start.checked_add(prefix.len()),
            start.checked_add(prefix.len() + marker.len()),
        ) else {
            return;
        };
        if haystack.get(start..marker_at) != Some(prefix)
            || haystack.get(marker_at..after) != Some(marker)
        {
            continue;
        }
        let Some(rest) = haystack.get(after..) else {
            continue;
        };
        // No terminator yet: this is the end of what has been read, not a
        // malformed line. The rescan will present it again once the rest
        // arrives, which is what the overlap above is sized for.
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        if end > DRM_REPORT_MAX {
            continue;
        }
        let body = rest.get(..end).unwrap_or_default();
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Ok(body) = std::str::from_utf8(body) else {
            continue;
        };
        *found = Some(body.trim().to_string());
        return;
    }
}

fn latch_application_cursor(found: &mut bool, haystack: &[u8], starts_at_stream_boundary: bool) {
    if *found {
        return;
    }
    let unit = WAYLAND_CONSOLE_PREFIX.as_bytes();
    let prefix = TD_APPLICATION_CURSOR_PREFIX.as_bytes();
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let (Some(prefix_at), Some(body_start)) = (
            start.checked_add(unit.len()),
            start.checked_add(unit.len() + prefix.len()),
        ) else {
            return;
        };
        if haystack.get(start..prefix_at) != Some(unit)
            || haystack.get(prefix_at..body_start) != Some(prefix)
        {
            continue;
        }
        let Some(rest) = haystack.get(body_start..) else {
            continue;
        };
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let body = rest.get(..end).unwrap_or_default();
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Ok(body) = std::str::from_utf8(body) else {
            continue;
        };
        let Some((width, height)) = body.split_once(" height=") else {
            continue;
        };
        let Some(width) = width.strip_prefix("width=") else {
            continue;
        };
        let Some(width) = width.parse::<usize>().ok() else {
            continue;
        };
        let Some(height) = height.parse::<usize>().ok() else {
            continue;
        };
        if (1..=td_recipe::shared::FIREFOX_CURSOR_MAX_DIMENSION).contains(&width)
            && (1..=td_recipe::shared::FIREFOX_CURSOR_MAX_DIMENSION).contains(&height)
        {
            *found = true;
            return;
        }
    }
}

fn latch_portal_file_chooser_presentation(
    found: &mut Option<PortalPresentation>,
    haystack: &[u8],
    starts_at_stream_boundary: bool,
) {
    if found.is_some() {
        return;
    }
    let prefix = TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX.as_bytes();
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let Some(body_start) = start.checked_add(prefix.len()) else {
            return;
        };
        if haystack.get(start..body_start) != Some(prefix) {
            continue;
        }
        let Some(rest) = haystack.get(body_start..) else {
            continue;
        };
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let body = rest.get(..end).unwrap_or_default();
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Ok(body) = std::str::from_utf8(body) else {
            continue;
        };
        let fields = body.split(' ').collect::<Vec<_>>();
        let [path, size, checksum] = fields.as_slice() else {
            continue;
        };
        let Some(path) = path.strip_prefix("path=") else {
            continue;
        };
        let Some(size) = size.strip_prefix("size=") else {
            continue;
        };
        let Some(checksum) = checksum.strip_prefix("checksum=") else {
            continue;
        };
        if !valid_portal_request_path(path) {
            continue;
        }
        let Some((width, height)) = size.split_once('x') else {
            continue;
        };
        let Some(width) = width.parse::<usize>().ok() else {
            continue;
        };
        let Some(height) = height.parse::<usize>().ok() else {
            continue;
        };
        if width != PORTAL_CLIENT_WIDTH || height != PORTAL_CLIENT_HEIGHT {
            continue;
        }
        if checksum.len() != 16
            || !checksum
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            continue;
        }
        let Some(checksum) = u64::from_str_radix(checksum, 16)
            .ok()
            .filter(|checksum| *checksum != 0)
        else {
            continue;
        };
        *found = Some(PortalPresentation {
            width,
            height,
            checksum,
        });
        return;
    }
}

fn valid_portal_request_path(path: &str) -> bool {
    let Some(relative) = path.strip_prefix("/org/freedesktop/portal/desktop/request/") else {
        return false;
    };
    let Some((owner, token)) = relative.split_once('/') else {
        return false;
    };
    if token.contains('/') || token.is_empty() || token.len() > 64 {
        return false;
    }
    let Some(owner_number) = owner.strip_prefix("1_") else {
        return false;
    };
    owner_number
        .parse::<u32>()
        .ok()
        .is_some_and(|number| number != 0 && number.to_string() == owner_number)
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn latch_terminal_clipboard_focus(
    found: &mut Option<u32>,
    haystack: &[u8],
    starts_at_stream_boundary: bool,
) {
    let prefix = TD_TERM_CLIPBOARD_FOCUS_PREFIX.as_bytes();
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let Some(body_start) = start.checked_add(prefix.len()) else {
            return;
        };
        if haystack.get(start..body_start) != Some(prefix) {
            continue;
        }
        let Some(rest) = haystack.get(body_start..) else {
            continue;
        };
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let body = rest.get(..end).unwrap_or_default();
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Ok(text) = std::str::from_utf8(body) else {
            continue;
        };
        let Some(serial) = text.parse::<u32>().ok().filter(|serial| *serial != 0) else {
            continue;
        };
        if serial.to_string() == text {
            *found = Some(serial);
        }
    }
}

/// Appends each complete `TD-SETUP-SHOWN n=SEQ STATE` line whose sequence
/// is one past the last kept; a line rescanned at a seam is kept once, and
/// a sequence that skips one records the loss, since td-setup says each
/// state only once and a lost one would never come again.
fn latch_setup_shown(
    found: &mut Vec<(u32, String)>,
    lost: &mut Option<String>,
    haystack: &[u8],
    starts_at_stream_boundary: bool,
) {
    let prefix = TD_SETUP_SHOWN_PREFIX.as_bytes();
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let Some(body_start) = start.checked_add(prefix.len()) else {
            return;
        };
        if haystack.get(start..body_start) != Some(prefix) {
            continue;
        }
        let Some(rest) = haystack.get(body_start..) else {
            continue;
        };
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let body = rest.get(..end).unwrap_or_default();
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Ok(text) = std::str::from_utf8(body) else {
            continue;
        };
        let Some((sequence, state)) = text
            .strip_prefix("n=")
            .and_then(|text| text.split_once(' '))
        else {
            continue;
        };
        let Some(sequence) = sequence.parse::<u32>().ok().filter(|n| *n != 0) else {
            continue;
        };
        let last = found.last().map_or(0, |(last, _)| *last);
        if sequence <= last {
            continue;
        }
        if lost.is_some() {
            return;
        }
        if sequence != last.saturating_add(1) {
            *lost = Some(format!(
                "td-setup's evidence line {} was lost before {sequence}",
                last.saturating_add(1)
            ));
        } else if !state
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
        {
            *lost = Some(format!("td-setup's evidence line {sequence} was garbled"));
        } else if found.len() >= MAX_SETUP_SHOWN {
            *lost = Some(format!("td-setup said more than {MAX_SETUP_SHOWN} states"));
        } else {
            found.push((sequence, state.to_string()));
        }
    }
}

/// The sum of the write, discard and zone append counters in `drive`'s
/// entry of a `query-blockstats` reply, from its `"device"` key to the next
/// entry's. Every entry has `wr_operations`; the others are summed where
/// this QEMU reports them.
fn drive_writes(response: &str, drive: &str) -> Result<u64, String> {
    const DEVICE: &str = "\"device\": \"";
    const WRITES: &str = "\"wr_operations\": ";
    const CHANGES: &[&str] = &[
        WRITES,
        "\"unmap_operations\": ",
        "\"zone_append_operations\": ",
    ];
    let key = format!("{DEVICE}{drive}\"");
    let mut entries = response.match_indices(&key);
    let (start, _) = entries
        .next()
        .ok_or_else(|| format!("QMP block statistics name no drive {drive}"))?;
    if entries.next().is_some() {
        return Err(format!("QMP block statistics name drive {drive} twice"));
    }
    let entry = response
        .get(start.saturating_add(key.len())..)
        .unwrap_or_default();
    let entry = entry.split(DEVICE).next().unwrap_or_default();
    if !entry.contains(WRITES) {
        return Err(format!("QMP block statistics for {drive} count no writes"));
    }
    let mut writes = 0u64;
    for counter in CHANGES {
        for rest in entry.split(counter).skip(1) {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let count = digits
                .parse::<u64>()
                .map_err(|_| format!("QMP block statistics for {drive} have a bad change count"))?;
            writes = writes
                .checked_add(count)
                .ok_or("QMP write count overflow")?;
        }
    }
    Ok(writes)
}

fn latch_terminal_clipboard_target(
    found: &mut Option<TerminalClipboardTarget>,
    haystack: &[u8],
    starts_at_stream_boundary: bool,
) {
    if found.is_some() {
        return;
    }
    let prefix = TD_TERM_CLIPBOARD_TARGET_PREFIX.as_bytes();
    for start in 0..haystack.len() {
        if (start != 0 || !starts_at_stream_boundary)
            && haystack.get(start.wrapping_sub(1)) != Some(&b'\n')
        {
            continue;
        }
        let Some(body_start) = start.checked_add(prefix.len()) else {
            return;
        };
        if haystack.get(start..body_start) != Some(prefix) {
            continue;
        }
        let Some(rest) = haystack.get(body_start..) else {
            continue;
        };
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let body = rest.get(..end).unwrap_or_default();
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Ok(body) = std::str::from_utf8(body) else {
            continue;
        };
        let fields: Vec<&str> = body.split(' ').collect();
        let [rows, columns, row, column, bytes] = fields.as_slice() else {
            continue;
        };
        let parsed = [
            rows.strip_prefix("rows="),
            columns.strip_prefix("columns="),
            row.strip_prefix("row="),
            column.strip_prefix("column="),
            bytes.strip_prefix("bytes="),
        ];
        let Some(values) = parsed
            .into_iter()
            .map(|value| {
                let text = value?;
                let number = text.parse::<u16>().ok()?;
                (number.to_string() == text).then_some(number)
            })
            .collect::<Option<Vec<u16>>>()
        else {
            continue;
        };
        let [rows, columns, row, column, bytes] = values.as_slice() else {
            continue;
        };
        if *rows == TERMINAL_ROWS
            && *columns == TERMINAL_COLUMNS
            && *bytes == TERMINAL_CLIPBOARD_CELLS
            && *row < *rows
            && column
                .checked_add(*bytes)
                .is_some_and(|end| end <= *columns)
        {
            *found = Some(TerminalClipboardTarget {
                row: *row,
                column: *column,
            });
        }
    }
}

/// Longest token `terminated_token` or `quoted_token` will accept, quotes counted.
/// An ed25519 SHA-256 fingerprint is `SHA256:` plus 43 base64 characters; the
/// ceiling is generous enough for another hash without letting a console line of
/// `x`s become an unbounded String.
const HOST_KEY_MAX: usize = 64;
/// What `/etc/rootcheck` prints before an assembled deployment's `BUILD_ID`
/// value. Spelled here and in the recipe rather than in `td_recipe::shared`,
/// which every recipe check is keyed on; `qemu-boot-live` reds if they part.
const OS_RELEASE_BUILD_PREFIX: &str = "TD-OS-RELEASE BUILD_ID=";

/// The graphic-character token `rest` opens with, if it ends its line within the
/// ceiling: for a variable-length value, rather than the fixed-width hex deployment ids
/// `latch_selection_id` reads. Anything else is still being written (its newline has not
/// arrived), longer than the ceiling, or carrying a kernel record whose first word would
/// run on from the token — and latching other than the whole value would compare unequal
/// against the same key next boot, reporting a rotation that did not happen. The scan
/// window carries `evidence_marker_max_len` bytes of overlap (which counts the prefix
/// plus `HOST_KEY_MAX`), so a line skipped for that reason is re-examined intact.
fn terminated_token(rest: &[u8]) -> Option<&str> {
    let graphic = rest
        .iter()
        .take(HOST_KEY_MAX)
        .take_while(|byte| byte.is_ascii_graphic())
        .count();
    if graphic == 0 || !matches!(rest.get(graphic), Some(b'\r' | b'\n')) {
        return None;
    }
    std::str::from_utf8(rest.get(..graphic)?).ok()
}

/// `SHA256:` and the 43 base64 characters of an unpadded digest.
const SHA256_FINGERPRINT_LEN: usize = 50;

/// The fingerprint `rest` opens with, read by its width once a byte follows it.
fn sha256_fingerprint(rest: &[u8]) -> Option<&str> {
    rest.get(SHA256_FINGERPRINT_LEN)?;
    let fingerprint = rest.get(..SHA256_FINGERPRINT_LEN)?;
    let digest = fingerprint.strip_prefix(b"SHA256:")?;
    digest
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
        .then(|| std::str::from_utf8(fingerprint).ok())?
}

/// A kernel record can land between the fingerprint and its newline (see
/// `is_kernel_record`), and its first word then runs on from the last base64
/// character, so a whole token would compare unequal against the same key next
/// boot, or pass `HOST_KEY_MAX` and not latch. A SHA-256 fingerprint has one width,
/// so it is read by that width, whatever follows it, a longer base64 run included.
/// A line that does not fill that width, which no shipped key prints, keeps
/// `terminated_token`'s rule. The first line either rule can read wins.
fn latch_host_key(found: &mut Option<String>, haystack: &[u8], prefix: &[u8]) {
    latch_first_read(found, haystack, prefix, |rest| {
        sha256_fingerprint(rest).or_else(|| terminated_token(rest))
    });
}

/// The double-quoted value `rest` opens with, quotes included, however its line goes on.
fn quoted_token(rest: &[u8]) -> Option<&str> {
    let graphic = rest
        .iter()
        .take(HOST_KEY_MAX)
        .take_while(|byte| byte.is_ascii_graphic())
        .count();
    let run = rest.get(..graphic)?;
    let inner = run.strip_prefix(b"\"")?;
    let close = inner.iter().position(|byte| *byte == b'"')?;
    std::str::from_utf8(rest.get(..close.checked_add(2)?)?).ok()
}

/// `BUILD_ID`'s value is quoted, so its closing quote ends it, whatever kernel record
/// ran on from there (see `is_kernel_record`). A quote that never closes is no value,
/// even if its line ends. An unquoted line, which no shipped `os-release` holds, keeps
/// `terminated_token`'s rule.
fn latch_os_release_build(found: &mut Option<String>, haystack: &[u8], prefix: &[u8]) {
    latch_first_read(found, haystack, prefix, |rest| {
        if rest.first() == Some(&b'"') {
            quoted_token(rest)
        } else {
            terminated_token(rest)
        }
    });
}

fn latch_first_read(
    found: &mut Option<String>,
    haystack: &[u8],
    prefix: &[u8],
    read: fn(&[u8]) -> Option<&str>,
) {
    if found.is_some() {
        return;
    }
    for start in 0..haystack.len() {
        let Some(rest) = haystack.get(start..).and_then(|at| at.strip_prefix(prefix)) else {
            continue;
        };
        if let Some(token) = read(rest) {
            *found = Some(token.to_string());
            return;
        }
    }
}

fn latch_selection_id(found: &mut Option<String>, haystack: &[u8], marker: &[u8]) {
    if found.is_some() {
        return;
    }
    for start in 0..haystack.len() {
        let Some(after_marker) = start.checked_add(marker.len()) else {
            return;
        };
        if haystack.get(start..after_marker) != Some(marker) {
            continue;
        }
        let Some(id_start) = after_marker.checked_add(1) else {
            return;
        };
        if haystack.get(after_marker) != Some(&b' ') {
            continue;
        }
        let Some(id_end) = id_start.checked_add(64) else {
            return;
        };
        let Some(id) = haystack.get(id_start..id_end) else {
            continue;
        };
        if !id
            .iter()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(id) {
            *found = Some(text.to_string());
            return;
        }
    }
}

/// Byte-substring search — marker detection without a UTF-8 decode, so a non-UTF-8
/// serial byte can neither hide the marker nor empty the capture.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && needle.len() <= haystack.len()
        && haystack.windows(needle.len()).any(|w| w == needle)
}

/// The `-drive` value attaching `disk` as a raw backing store with the `disk0`
/// id the `virtio-blk-pci` device references. `if=none` keeps qemu from
/// auto-attaching it to an implicit controller so only the explicit -device wires it.
///
/// qemu splits `-drive`'s key=value pairs on commas, so a literal comma in the image
/// PATH (e.g. a repo cloned under `/home/user/code,td/…`) must be doubled (`,,`) or
/// qemu would misparse the path tail as a spurious extra key. Only the path's commas
/// are doubled — the option-separator commas in the fixed prefix stay single. Built
/// byte-wise off the raw path bytes and returned as an `OsString` so a non-UTF-8 path
/// survives without a lossy round-trip. Shared with the interactive `run` tool
/// (checks/run.rs), which attaches the same persistent volume over virtio-blk.
pub(crate) fn drive_arg(disk: &Path, read_only: bool) -> OsString {
    drive_arg_with_id(disk, read_only, crate::checks::vm_profile::DRIVE_ID)
}

fn drive_arg_with_id(disk: &Path, read_only: bool, id: &str) -> OsString {
    drive_arg_with_format(disk, read_only, id, "raw")
}

fn drive_arg_with_format(disk: &Path, read_only: bool, id: &str, format: &str) -> OsString {
    let mut out = OsString::from(format!("if=none,format={format},id={id}"));
    if read_only {
        out.push(",readonly=on");
    }
    out.push(",file=");
    let path_bytes = disk.as_os_str().as_bytes();
    let mut escaped: Vec<u8> = Vec::with_capacity(path_bytes.len());
    for &b in path_bytes {
        if b == b',' {
            escaped.push(b',');
        }
        escaped.push(b);
    }
    out.push(OsString::from_vec(escaped));
    out
}

fn tpm_chardev_arg(path: &Path) -> OsString {
    let mut out = OsString::from("socket,id=secret-tpm,path=");
    let mut escaped = Vec::new();
    for byte in path.as_os_str().as_bytes() {
        if *byte == b',' {
            escaped.push(b',');
        }
        escaped.push(*byte);
    }
    out.push(OsString::from_vec(escaped));
    out
}

fn qmp_arg(path: &Path) -> OsString {
    // Unlike the neighbouring legacy `-serial file:` value, `-qmp unix:` is
    // parsed as QemuOpts: double literal path commas so they are not separators.
    let mut out = OsString::from("unix:");
    let mut escaped = Vec::with_capacity(path.as_os_str().as_bytes().len());
    for byte in path.as_os_str().as_bytes() {
        if *byte == b',' {
            escaped.push(b',');
        }
        escaped.push(*byte);
    }
    out.push(OsString::from_vec(escaped));
    out.push(",server=on,wait=off");
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PhysicalInputPhase {
    AuthorityArm,
    AuthorityLaunch,
    AuthorityClose,
    Arm,
    Cursor,
    Focus,
    Volume,
    Menu,
    Final,
    TerminalPrepare,
    TerminalSelection,
    TerminalCopy,
    FirefoxFocus,
    FirefoxPasteArm,
    FirefoxPaste,
    FirefoxPasteRetried,
    FirefoxDownload,
    FirefoxFileChooserFocus,
    FirefoxFileChooserInputFocus,
    FirefoxFileChooserOpen,
    FirefoxFileChooserSelect,
}

fn qmp_absolute_pixel(pixel: u32, extent: u32) -> Result<u16, String> {
    if extent == 0 || pixel >= extent {
        return Err(format!("QMP pixel {pixel} is outside extent {extent}"));
    }
    let scaled = pixel
        .checked_mul(QMP_ABSOLUTE_EXTENT)
        .ok_or_else(|| "QMP absolute coordinate overflow".to_string())?
        .div_ceil(extent);
    if scaled >= QMP_ABSOLUTE_EXTENT {
        return Err(format!(
            "QMP absolute coordinate {scaled} is outside its extent"
        ));
    }
    u16::try_from(scaled).map_err(|_| "QMP absolute coordinate escaped u16".to_string())
}

fn terminal_clipboard_coordinates(
    target: TerminalClipboardTarget,
) -> Result<(u16, u16, u16), String> {
    let end_column = target
        .column
        .checked_add(TERMINAL_CLIPBOARD_CELLS.saturating_sub(1))
        .ok_or_else(|| "terminal clipboard column overflow".to_string())?;
    if target.row >= TERMINAL_ROWS || end_column >= TERMINAL_COLUMNS {
        return Err("terminal clipboard target escaped the fixed tile".to_string());
    }
    let center = |origin: u32, cell: u32, index: u16| {
        u32::from(index)
            .checked_mul(cell)
            .and_then(|offset| origin.checked_add(offset))
            .and_then(|edge| edge.checked_add(cell / 2))
            .ok_or_else(|| "terminal clipboard pixel coordinate overflow".to_string())
    };
    let start_x = center(TERMINAL_CONTENT_X, TERMINAL_CELL_WIDTH, target.column)?;
    let end_x = center(TERMINAL_CONTENT_X, TERMINAL_CELL_WIDTH, end_column)?;
    let y = center(TERMINAL_CONTENT_Y, TERMINAL_CELL_HEIGHT, target.row)?;
    Ok((
        qmp_absolute_pixel(start_x, QMP_OUTPUT_WIDTH)?,
        qmp_absolute_pixel(end_x, QMP_OUTPUT_WIDTH)?,
        qmp_absolute_pixel(y, QMP_OUTPUT_HEIGHT)?,
    ))
}

enum PhysicalSeat<'a> {
    Qmp(Qmp),
    Native {
        admission: &'a Alloc,
        seat: native_input::Seat,
        frame: Vec<u8>,
    },
}
impl PhysicalSeat<'_> {
    fn key_chord_until(&mut self, keys: &[&str], end: Instant) -> Result<(), String> {
        match self {
            Self::Qmp(q) => q.key_chord_until(keys, end),
            Self::Native {
                admission, seat: n, ..
            } => n.key(admission, keys, end),
        }
    }
    fn move_absolute_until(&mut self, x: u16, y: u16, end: Instant) -> Result<(), String> {
        match self {
            Self::Qmp(q) => q.move_absolute_until(x, y, end),
            Self::Native {
                admission, seat: n, ..
            } => n.move_to(admission, x, y, end),
        }
    }
    fn button_state_until(&mut self, button: &str, down: bool, end: Instant) -> Result<(), String> {
        match self {
            Self::Qmp(q) => q.button_state_until(button, down, end),
            Self::Native {
                admission, seat: n, ..
            } => n.button(admission, button, down, end),
        }
    }
    fn button_until(&mut self, button: &str, end: Instant) -> Result<(), String> {
        match self {
            Self::Qmp(q) => q.button_until(button, end),
            Self::Native {
                admission, seat: n, ..
            } => {
                n.button(admission, button, true, end)?;
                n.button(admission, button, false, end)
            }
        }
    }
    fn capture_portal_frame_until(
        &mut self,
        path: &Path,
        presentation: PortalPresentation,
        end: Instant,
    ) -> Result<(), String> {
        match self {
            Self::Qmp(q) => q.capture_portal_frame_until(path, presentation, end),
            Self::Native {
                admission, frame, ..
            } => {
                native_console::screen(admission, path, end, frame)?;
                validate_portal_frame(frame, presentation)
            }
        }
    }
    fn key_x_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.key_chord_until(&["x"], deadline)
    }

    fn type_clipboard_target_until(&mut self, deadline: Instant) -> Result<(), String> {
        for byte in TERMINAL_CLIPBOARD_TEXT {
            let chord: &[&str] = match byte {
                b'W' => &["shift", "w"],
                b'c' => &["c"],
                b'e' => &["e"],
                b'l' => &["l"],
                b'm' => &["m"],
                b'o' => &["o"],
                _ => return Err("terminal clipboard text escaped the closed key set".to_string()),
            };
            self.key_chord_until(chord, deadline)?;
        }
        Ok(())
    }

    fn clipboard_paste_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.key_chord_until(&["ctrl", "v"], deadline)?;
        // This harmless modifier tap follows every key event in the QEMU
        // command. Firefox observes its keyup before it may classify the
        // attempt, so no host sleep guesses when TCG finished the batch.
        self.key_chord_until(&["shift"], deadline)
    }

    fn download_activate_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.key_chord_until(&["ret"], deadline)?;
        // As with paste, a distinct modifier keyup is the guest-observed end
        // of every event in the activation command.
        self.key_chord_until(&["shift"], deadline)
    }

    fn file_chooser_open_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.move_absolute_until(24_576, 16_384, deadline)?;
        self.button_until("left", deadline)?;
        // The click lands inside the chooser's rectangle, and the compositor
        // paints its cursor into the screenshot the portal's checksum cannot
        // include. Park it in the gap below the tiles, where focus stays put.
        self.move_absolute_until(
            qmp_absolute_pixel(PORTAL_POINTER_PARK.0, QMP_OUTPUT_WIDTH)?,
            qmp_absolute_pixel(PORTAL_POINTER_PARK.1, QMP_OUTPUT_HEIGHT)?,
            deadline,
        )
    }

    fn file_chooser_command_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.key_chord_until(&["ctrl", "o"], deadline)
    }

    fn file_chooser_select_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.key_chord_until(&["ret"], deadline)
    }
}

struct PhysicalInputController<'a> {
    admission: &'a Alloc,
    boot_deadline: Option<Instant>,
    path: PathBuf,
    qmp: Option<PhysicalSeat<'a>>,
    phase: PhysicalInputPhase,
    terminal_focus_floor: Option<u32>,
    clipboard_focus_retries: u8,
    /// The volume-down presses sent so far in the `Volume` phase.
    volume_pressed: usize,
    /// When the volume presses must be done by, from the first.
    volume_until: Option<Instant>,
}

impl<'a> PhysicalInputController<'a> {
    fn new(admission: &'a Alloc, path: PathBuf) -> Self {
        Self {
            admission,
            path,
            qmp: None,
            boot_deadline: None,
            phase: PhysicalInputPhase::AuthorityArm,
            terminal_focus_floor: None,
            clipboard_focus_retries: 0,
            volume_pressed: 0,
            volume_until: None,
        }
    }

    fn progress(&mut self, evidence: &mut ConsoleEvidence) -> Result<(), String> {
        let admission = self.admission;
        let outer = self.boot_deadline;
        let exchange_deadline = || {
            let end = qmp_deadline(QMP_IO_TIMEOUT)?;
            Ok::<_, String>(outer.map_or(end, |boot| end.min(boot)))
        };
        if evidence.td_firefox_input_failed {
            return Err(format!(
                "the guest's firefox-input unit gave up ({TD_FIREFOX_INPUT_FAILED_MARKER}); \
                 the console tail says which stage"
            ));
        }
        if self.phase == PhysicalInputPhase::AuthorityArm && evidence.td_terminal_authority_armed {
            let deadline = exchange_deadline()?;
            if self.qmp.is_none() {
                self.qmp = Some(PhysicalSeat::Qmp(Qmp::connect_until(&self.path, deadline)?));
            }
            if let Some(input) = &mut self.qmp {
                input.key_chord_until(&["meta_l", "t"], deadline)?;
            }
            self.phase = PhysicalInputPhase::AuthorityLaunch;
        }
        if self.phase == PhysicalInputPhase::AuthorityLaunch && evidence.td_terminal_authority_ready
        {
            let deadline = exchange_deadline()?;
            self.qmp
                .as_mut()
                .ok_or_else(|| {
                    "QMP controller disappeared before authority terminal close".to_string()
                })?
                .key_chord_until(&["ctrl", "d"], deadline)?;
            self.phase = PhysicalInputPhase::AuthorityClose;
        }
        if self.phase == PhysicalInputPhase::AuthorityClose && evidence.td_terminal_authority {
            self.phase = PhysicalInputPhase::Arm;
        }
        if self.phase == PhysicalInputPhase::Arm && evidence.td_firefox_input_armed {
            let deadline = exchange_deadline()?;
            if self.qmp.is_none() {
                self.qmp = Some(PhysicalSeat::Qmp(Qmp::connect_until(&self.path, deadline)?));
            }
            self.qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox input".to_string())?
                .move_absolute_until(24_576, 16_384, deadline)?;
            self.phase = PhysicalInputPhase::Cursor;
        }
        if self.phase == PhysicalInputPhase::Cursor && evidence.td_application_cursor {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox motion".to_string())?;
            // The first absolute position enters Firefox. Wait for Firefox's
            // compositor-observed cursor before moving inside that surface;
            // back-to-back tablet reports may otherwise coalesce into enter.
            qmp.move_absolute_until(26_112, 16_384, deadline)?;
            self.phase = PhysicalInputPhase::Focus;
        }
        if self.phase == PhysicalInputPhase::Focus && evidence.td_firefox_input_focused {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox typing".to_string())?;
            // DOM focus alone does not prove the compositor's keyboard focus:
            // the audit boot reproduced a key delivered outside Firefox while
            // the following pointer frames still reached it. Click the already
            // attested input point before crossing from tablet to PS/2 input.
            qmp.button_until("left", deadline)?;
            // Lower td-audio's output through the compositor's volume key
            // before the tone, so the WAV proves the key reached the output.
            qmp.key_chord_until(&["volumedown"], deadline)?;
            self.volume_pressed = 1;
            self.volume_until = Instant::now().checked_add(TD_VOLUME_KEYS_TIMEOUT);
            self.phase = PhysicalInputPhase::Volume;
        }
        if self.phase == PhysicalInputPhase::Volume {
            if evidence.td_volume_unavailable {
                // Refused, the complaint is empty, which still fails the boot.
                return Err(td_engine::allocation::format_in(
                    admission,
                    format_args!(
                    "the compositor's volume key found no audio ({TD_VOLUME_UNAVAILABLE_MARKER})"
                ),
                )
                .unwrap_or_default());
            }
            if evidence.td_volume_unexpected {
                return Err(td_engine::allocation::format_in(admission, format_args!(
                    "the compositor's volume key left a level other than the steps from {:?} {:?}{}; \
                     the console tail has its TD-VOLUME line",
                    evidence.volume_from,
                    evidence.volume_from.steps(),
                    evidence.volume_from.why()
                ))
                .unwrap_or_default());
            }
            let awaited = self.volume_pressed.checked_sub(1);
            let applied = awaited
                .and_then(|step| evidence.td_volume_steps.get(step))
                .copied()
                .unwrap_or(false);
            if !applied
                && self
                    .volume_until
                    .is_none_or(|until| Instant::now() >= until)
            {
                let marker = awaited
                    .and_then(|step| evidence.volume_from.steps().get(step))
                    .copied()
                    .unwrap_or_default();
                return Err(td_engine::allocation::format_in(
                    admission,
                    format_args!(
                    "volume-down press {} of {FIREFOX_AUDIO_VOLUME_STEPS} was not applied within \
                     {}s: no {WAYLAND_CONSOLE_PREFIX}{marker:?} line",
                    self.volume_pressed,
                    TD_VOLUME_KEYS_TIMEOUT.as_secs()
                ),
                )
                .unwrap_or_default());
            }
            if applied {
                let deadline = exchange_deadline()?;
                let qmp = self.qmp.as_mut().ok_or_else(|| {
                    td_engine::allocation::format_in(
                        admission,
                        format_args!("QMP controller disappeared before the volume keys"),
                    )
                    .unwrap_or_default()
                })?;
                if self.volume_pressed < FIREFOX_AUDIO_VOLUME_STEPS {
                    qmp.key_chord_until(&["volumedown"], deadline)?;
                    self.volume_pressed = self.volume_pressed.saturating_add(1);
                } else {
                    qmp.key_x_until(deadline)?;
                    qmp.button_until("wheel-down", deadline)?;
                    qmp.button_until("right", deadline)?;
                    self.phase = PhysicalInputPhase::Menu;
                }
            }
        }
        if self.phase == PhysicalInputPhase::Menu && evidence.td_firefox_input_menu {
            let deadline = exchange_deadline()?;
            self.terminal_focus_floor = evidence.td_term_clipboard_focus;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before menu dismissal".to_string())?;
            qmp.move_absolute_until(8_192, 16_384, deadline)?;
            qmp.button_until("left", deadline)?;
            self.phase = PhysicalInputPhase::Final;
        }
        if self.phase == PhysicalInputPhase::Final
            && evidence.td_firefox_input
            && evidence
                .td_term_clipboard_focus
                .is_some_and(|serial| Some(serial) != self.terminal_focus_floor)
        {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before terminal input".to_string())?;
            qmp.key_chord_until(&["ctrl", "l"], deadline)?;
            qmp.type_clipboard_target_until(deadline)?;
            self.phase = PhysicalInputPhase::TerminalPrepare;
        }
        if self.phase == PhysicalInputPhase::TerminalPrepare {
            let Some(target) = evidence.td_term_clipboard_target else {
                return Ok(());
            };
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before terminal copy".to_string())?;
            let (start_x, end_x, y) = terminal_clipboard_coordinates(target)?;
            qmp.move_absolute_until(start_x, y, deadline)?;
            qmp.button_state_until("left", true, deadline)?;
            qmp.move_absolute_until(end_x, y, deadline)?;
            qmp.button_state_until("left", false, deadline)?;
            self.phase = PhysicalInputPhase::TerminalSelection;
        }
        if self.phase == PhysicalInputPhase::TerminalSelection
            && evidence.td_term_clipboard_selection
        {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before terminal copy".to_string())?;
            qmp.key_chord_until(&["ctrl", "shift", "c"], deadline)?;
            self.phase = PhysicalInputPhase::TerminalCopy;
        }
        if self.phase == PhysicalInputPhase::TerminalCopy
            && evidence.td_term_clipboard
            && evidence.td_firefox_clipboard_refocus_armed
        {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox paste".to_string())?;
            qmp.move_absolute_until(24_576, 16_384, deadline)?;
            qmp.button_until("left", deadline)?;
            self.phase = PhysicalInputPhase::FirefoxFocus;
        }
        // Keyed on the clipboard probe's own session, not the window arm
        // before it: opening a Marionette session moves Firefox's focus into
        // the page, and a Control+L sent earlier is undone.
        if self.phase == PhysicalInputPhase::FirefoxFocus
            && evidence.td_firefox_clipboard_session_ready
        {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox URL focus".to_string())?;
            qmp.key_chord_until(&["ctrl", "l"], deadline)?;
            self.phase = PhysicalInputPhase::FirefoxPasteArm;
        }
        if self.phase == PhysicalInputPhase::FirefoxPasteArm
            && evidence.td_firefox_clipboard_focus_retry_one
            && self.clipboard_focus_retries == 0
        {
            let deadline = exchange_deadline()?;
            let qmp = self.qmp.as_mut().ok_or_else(|| {
                "QMP controller disappeared before Firefox URL-focus retry".to_string()
            })?;
            qmp.key_chord_until(&["ctrl", "l"], deadline)?;
            self.clipboard_focus_retries = 1;
        }
        if self.phase == PhysicalInputPhase::FirefoxPasteArm
            && evidence.td_firefox_clipboard_focus_retry_two
            && self.clipboard_focus_retries == 1
        {
            let deadline = exchange_deadline()?;
            let qmp = self.qmp.as_mut().ok_or_else(|| {
                "QMP controller disappeared before Firefox URL-focus retry".to_string()
            })?;
            qmp.key_chord_until(&["ctrl", "l"], deadline)?;
            self.clipboard_focus_retries = 2;
        }
        if self.phase == PhysicalInputPhase::FirefoxPasteArm && evidence.td_firefox_clipboard_armed
        {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox paste".to_string())?;
            qmp.clipboard_paste_until(deadline)?;
            self.phase = PhysicalInputPhase::FirefoxPaste;
        }
        if self.phase == PhysicalInputPhase::FirefoxPaste
            && evidence.td_firefox_clipboard_retry
            && evidence.td_term_clipboard_sent
        {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox retry".to_string())?;
            qmp.clipboard_paste_until(deadline)?;
            self.phase = PhysicalInputPhase::FirefoxPasteRetried;
        }
        if download_is_armed(self.phase, evidence) {
            let deadline = exchange_deadline()?;
            let qmp = self
                .qmp
                .as_mut()
                .ok_or_else(|| "QMP controller disappeared before Firefox download".to_string())?;
            qmp.download_activate_until(deadline)?;
            self.phase = PhysicalInputPhase::FirefoxDownload;
        }
        if self.phase == PhysicalInputPhase::FirefoxDownload
            && evidence.td_firefox_download
            && evidence.td_firefox_file_chooser_refocus_armed
        {
            let deadline = exchange_deadline()?;
            let qmp = self.qmp.as_mut().ok_or_else(|| {
                "QMP controller disappeared before Firefox FileChooser refocus".to_string()
            })?;
            qmp.file_chooser_open_until(deadline)?;
            self.phase = PhysicalInputPhase::FirefoxFileChooserFocus;
        }
        if self.phase == PhysicalInputPhase::FirefoxFileChooserFocus
            && evidence.td_firefox_file_chooser_armed
        {
            self.phase = PhysicalInputPhase::FirefoxFileChooserInputFocus;
        }
        if self.phase == PhysicalInputPhase::FirefoxFileChooserInputFocus
            && evidence.td_firefox_file_chooser_focused
        {
            let deadline = exchange_deadline()?;
            let qmp = self.qmp.as_mut().ok_or_else(|| {
                "QMP controller disappeared before Firefox Open File command".to_string()
            })?;
            qmp.file_chooser_command_until(deadline)?;
            self.phase = PhysicalInputPhase::FirefoxFileChooserOpen;
        }
        if self.phase == PhysicalInputPhase::FirefoxFileChooserOpen
            && evidence.td_firefox_file_chooser_presented.is_some()
        {
            let presentation = evidence
                .td_firefox_file_chooser_presented
                .ok_or_else(|| "FileChooser presentation disappeared".to_string())?;
            let deadline = exchange_deadline()?;
            let qmp = self.qmp.as_mut().ok_or_else(|| {
                "QMP controller disappeared before FileChooser selection".to_string()
            })?;
            qmp.capture_portal_frame_until(&self.path, presentation, deadline)?;
            evidence.td_firefox_file_chooser_pixels = true;
            let selection_deadline = exchange_deadline()?;
            qmp.file_chooser_select_until(selection_deadline)?;
            self.phase = PhysicalInputPhase::FirefoxFileChooserSelect;
        }
        Ok(())
    }
}

fn download_is_armed(phase: PhysicalInputPhase, evidence: &ConsoleEvidence) -> bool {
    matches!(
        phase,
        PhysicalInputPhase::FirefoxPaste | PhysicalInputPhase::FirefoxPasteRetried
    ) && evidence.td_firefox_clipboard
        && evidence.td_firefox_download_armed
}

/// Types console answers on the guest's VT through QMP key events to its
/// PS/2 keyboard, one key at a time, `VT_KEY_PACE` apart so that the
/// controller's small queue never overflows.
struct VtTypist {
    path: PathBuf,
    qmp: Option<Qmp>,
}

/// The gap after each key a `VtTypist` or the wizard's key entry presses.
const VT_KEY_PACE: Duration = Duration::from_millis(50);

impl VtTypist {
    fn new(path: PathBuf) -> Self {
        Self { path, qmp: None }
    }

    /// `line`'s keys and then Return.
    fn type_line(&mut self, line: &[u8]) -> Result<(), String> {
        let keys = line
            .iter()
            .map(|byte| setup_input::console_key(*byte))
            .collect::<Option<Vec<_>>>()
            .ok_or("an answer escapes the VT's typed set")?;
        if self.qmp.is_none() {
            self.qmp = Some(Qmp::connect_until(
                &self.path,
                qmp_deadline(QMP_IO_TIMEOUT)?,
            )?);
        }
        let qmp = self
            .qmp
            .as_mut()
            .ok_or("QMP disappeared before the VT's answer")?;
        for key in keys.into_iter().chain(["ret"]) {
            qmp.press_until(key, qmp_deadline(QMP_IO_TIMEOUT)?)?;
            thread::sleep(VT_KEY_PACE);
        }
        Ok(())
    }
}

struct Qmp {
    stream: UnixStream,
}

impl Qmp {
    fn connect_until(path: &Path, deadline: Instant) -> Result<Self, String> {
        let stream = UnixStream::connect(path)
            .map_err(|error| format!("connect QMP socket {}: {error}", path.display()))?;
        let mut qmp = Self { stream };
        let greeting = qmp.read_line_until(deadline)?;
        if !greeting.starts_with(b"{\"QMP\":") {
            return Err(format!(
                "QMP sent an unexpected greeting: {}",
                String::from_utf8_lossy(&greeting)
            ));
        }
        qmp.exchange_until(r#"{"execute":"qmp_capabilities"}"#, deadline)?;
        Ok(qmp)
    }

    fn move_absolute_until(&mut self, x: u16, y: u16, deadline: Instant) -> Result<(), String> {
        self.exchange_until(&format!(
            "{{\"execute\":\"input-send-event\",\"arguments\":{{\"events\":[{{\"type\":\"abs\",\"data\":{{\"axis\":\"x\",\"value\":{x}}}}},{{\"type\":\"abs\",\"data\":{{\"axis\":\"y\",\"value\":{y}}}}}]}}}}"
        ), deadline)
    }

    fn capture_portal_frame_until(
        &mut self,
        socket: &Path,
        presentation: PortalPresentation,
        deadline: Instant,
    ) -> Result<(), String> {
        let directory = socket
            .parent()
            .ok_or_else(|| "QMP socket has no screenshot directory".to_string())?
            .to_path_buf();
        let screenshot = directory.join("portal-file-chooser.ppm");
        if screenshot.exists() {
            return Err(format!(
                "QMP portal screenshot already exists: {}",
                screenshot.display()
            ));
        }
        let filename = qmp_json_path(&screenshot)?;
        self.exchange_until(
            &format!("{{\"execute\":\"screendump\",\"arguments\":{{\"filename\":{filename}}}}}"),
            deadline,
        )?;
        validate_portal_screenshot(&screenshot, presentation)
    }

    fn key_chord_until(&mut self, keys: &[&str], deadline: Instant) -> Result<(), String> {
        if keys.is_empty()
            || keys.len() > 3
            || keys.iter().any(|key| {
                !matches!(
                    *key,
                    "ctrl"
                        | "alt"
                        | "esc"
                        | "i"
                        | "shift"
                        | "meta_l"
                        | "c"
                        | "d"
                        | "e"
                        | "l"
                        | "m"
                        | "o"
                        | "ret"
                        | "t"
                        | "v"
                        | "w"
                        | "x"
                        // `native-deploy-rollback`'s `B` and `H`, and the
                        // letter that ends a request unapproved.
                        | "b"
                        | "h"
                        | "q"
                        // `native-admin-update`'s trusted-main update.
                        | "u"
                        // The compositor's volume key, before Firefox's tone.
                        | "volumedown"
                        // `native-deploy-rollback`'s Ctrl+Alt+Delete, the
                        // second attention chord.
                        | "delete"
                )
            })
        {
            return Err("QMP input chord is outside the closed set".to_string());
        }
        let mut events = Vec::with_capacity(keys.len().saturating_mul(2));
        for key in keys {
            events.push(format!(
                "{{\"type\":\"key\",\"data\":{{\"down\":true,\"key\":{{\"type\":\"qcode\",\"data\":\"{key}\"}}}}}}"
            ));
        }
        for key in keys.iter().rev() {
            events.push(format!(
                "{{\"type\":\"key\",\"data\":{{\"down\":false,\"key\":{{\"type\":\"qcode\",\"data\":\"{key}\"}}}}}}"
            ));
        }
        self.exchange_until(
            &format!(
                "{{\"execute\":\"input-send-event\",\"arguments\":{{\"events\":[{}]}}}}",
                events.join(",")
            ),
            deadline,
        )
    }

    /// Presses and releases one key of the wizard oracle's closed set.
    fn press_until(&mut self, key: &str, deadline: Instant) -> Result<(), String> {
        if !setup_input::setup_key(key) {
            return Err(format!("QMP wizard key {key:?} is outside the closed set"));
        }
        self.exchange_until(
            &format!(
                "{{\"execute\":\"input-send-event\",\"arguments\":{{\"events\":[\
                 {{\"type\":\"key\",\"data\":{{\"down\":true,\"key\":{{\"type\":\"qcode\",\"data\":\"{key}\"}}}}}},\
                 {{\"type\":\"key\",\"data\":{{\"down\":false,\"key\":{{\"type\":\"qcode\",\"data\":\"{key}\"}}}}}}]}}}}"
            ),
            deadline,
        )
    }

    fn button_until(&mut self, button: &str, deadline: Instant) -> Result<(), String> {
        if !matches!(button, "left" | "right" | "wheel-down") {
            return Err("QMP input button is outside the closed set".to_string());
        }
        self.exchange_until(&format!(
            "{{\"execute\":\"input-send-event\",\"arguments\":{{\"events\":[{{\"type\":\"btn\",\"data\":{{\"down\":true,\"button\":\"{button}\"}}}},{{\"type\":\"btn\",\"data\":{{\"down\":false,\"button\":\"{button}\"}}}}]}}}}"
        ), deadline)
    }

    fn button_state_until(
        &mut self,
        button: &str,
        down: bool,
        deadline: Instant,
    ) -> Result<(), String> {
        if !matches!(button, "left" | "right") {
            return Err("QMP held input button is outside the closed set".to_string());
        }
        self.exchange_until(
            &format!(
                "{{\"execute\":\"input-send-event\",\"arguments\":{{\"events\":[{{\"type\":\"btn\",\"data\":{{\"down\":{down},\"button\":\"{button}\"}}}}]}}}}"
            ),
            deadline,
        )
    }

    fn exchange_until(&mut self, command: &str, deadline: Instant) -> Result<(), String> {
        self.query_until(command, deadline).map(|_| ())
    }

    /// Changes completed on drive `drive`, by QEMU's own count: every
    /// write, discard and zone append counter in that drive's entry, its
    /// protocol node's included.
    fn drive_writes_until(&mut self, drive: &str, deadline: Instant) -> Result<u64, String> {
        let response = self.query_until(r#"{"execute":"query-blockstats"}"#, deadline)?;
        let response = String::from_utf8(response)
            .map_err(|_| "QMP block statistics are not UTF-8".to_string())?;
        drive_writes(&response, drive)
    }

    fn query_until(&mut self, command: &str, deadline: Instant) -> Result<Vec<u8>, String> {
        if command.len() > MAX_QMP_LINE_BYTES || command.contains(['\n', '\r']) {
            return Err("QMP command is over limit or multiline".to_string());
        }
        let mut wire = Vec::with_capacity(command.len().saturating_add(1));
        wire.extend_from_slice(command.as_bytes());
        wire.push(b'\n');
        self.write_all_until(&wire, deadline)?;
        for _ in 0..MAX_QMP_RESPONSE_LINES {
            let response = self.read_line_until(deadline)?;
            if contains(&response, b"\"return\"") {
                return Ok(response);
            }
            if contains(&response, b"\"error\"") {
                return Err(format!(
                    "QMP refused a command: {}",
                    String::from_utf8_lossy(&response)
                ));
            }
        }
        Err("QMP response exceeded its line-count bound".to_string())
    }

    fn write_all_until(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), String> {
        let mut written = 0usize;
        while written < bytes.len() {
            let remaining = qmp_remaining(deadline)?;
            self.stream
                .set_write_timeout(Some(remaining))
                .map_err(|error| format!("set QMP write timeout: {error}"))?;
            let pending = bytes
                .get(written..)
                .ok_or_else(|| "QMP write accounting escaped its buffer".to_string())?;
            match self.stream.write(pending) {
                Ok(0) => return Err("QMP command socket closed during write".to_string()),
                Ok(count) => {
                    written = written
                        .checked_add(count)
                        .ok_or_else(|| "QMP write accounting overflow".to_string())?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err("QMP I/O deadline expired during write".to_string());
                }
                Err(error) => return Err(format!("write QMP command: {error}")),
            }
        }
        Ok(())
    }

    fn read_line_until(&mut self, deadline: Instant) -> Result<Vec<u8>, String> {
        let mut line = Vec::new();
        loop {
            if line.len() >= MAX_QMP_LINE_BYTES {
                return Err("QMP line exceeded its byte bound".to_string());
            }
            let remaining = qmp_remaining(deadline)?;
            self.stream
                .set_read_timeout(Some(remaining))
                .map_err(|error| format!("set QMP read timeout: {error}"))?;
            let mut byte = [0_u8; 1];
            if let Err(error) = self.stream.read_exact(&mut byte) {
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) {
                    return Err("QMP I/O deadline expired during read".to_string());
                }
                return Err(format!("read QMP line: {error}"));
            }
            if byte[0] == b'\n' {
                return Ok(line);
            }
            if byte[0] != b'\r' {
                line.push(byte[0]);
            }
        }
    }
}

fn qmp_json_path(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("QMP screenshot path is not UTF-8: {}", path.display()))?;
    let mut escaped = String::with_capacity(text.len().saturating_add(2));
    escaped.push('"');
    for character in text.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            value if (value as u32) < 0x20 => {
                escaped.push_str(&format!("\\u{:04x}", value as u32));
            }
            value => escaped.push(value),
        }
    }
    escaped.push('"');
    Ok(escaped)
}

fn validate_portal_screenshot(path: &Path, presentation: PortalPresentation) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("inspect QMP portal screenshot {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_SCREENSHOT_BYTES as u64 {
        return Err("QMP portal screenshot is not a bounded regular file".to_string());
    }
    let file = File::open(path)
        .map_err(|error| format!("open QMP portal screenshot {}: {error}", path.display()))?;
    let mut bytes = Vec::with_capacity(
        usize::try_from(metadata.len())
            .unwrap_or(MAX_SCREENSHOT_BYTES)
            .saturating_add(1),
    );
    file.take(MAX_SCREENSHOT_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read QMP portal screenshot {}: {error}", path.display()))?;
    if bytes.len() > MAX_SCREENSHOT_BYTES {
        return Err("QMP portal screenshot grew beyond its byte ceiling".to_string());
    }
    validate_portal_frame(&bytes, presentation)
}

fn validate_portal_frame(bytes: &[u8], presentation: PortalPresentation) -> Result<(), String> {
    let (width, height, pixels) = parse_ppm(bytes)?;
    if width != QMP_OUTPUT_WIDTH as usize || height != QMP_OUTPUT_HEIGHT as usize {
        return Err(format!(
            "QMP portal screenshot has unexpected dimensions {width}x{height}"
        ));
    }
    if presentation.width != PORTAL_CLIENT_WIDTH || presentation.height != PORTAL_CLIENT_HEIGHT {
        return Err("portal presentation dimensions escaped the configured client".to_string());
    }
    // The chooser fills its window with the chrome ground, floats the filter
    // field on paper three rows down, and highlights the first list row a row
    // below that. Sample the client-local origin for the ground, (300, 94) for
    // the filter field, and (300, 118) for the selected row.
    let corner = ppm_pixel(pixels, width, PORTAL_CLIENT_X, PORTAL_CLIENT_Y)?;
    let field = ppm_pixel(
        pixels,
        width,
        PORTAL_CLIENT_X.saturating_add(300),
        PORTAL_CLIENT_Y.saturating_add(94),
    )?;
    let selected = ppm_pixel(
        pixels,
        width,
        PORTAL_CLIENT_X.saturating_add(300),
        PORTAL_CLIENT_Y.saturating_add(118),
    )?;
    if corner != PORTAL_GROUND_RGB || field != PORTAL_FIELD_RGB || selected != PORTAL_SELECTED_RGB {
        return Err(format!(
            "QMP portal screenshot missed its centred palette: corner={corner:02x?} field={field:02x?} selected={selected:02x?}"
        ));
    }
    let mut ground = 0usize;
    let mut fields = 0usize;
    let mut selections = 0usize;
    let (pixel_rows, remainder) = pixels.as_chunks::<3>();
    if !remainder.is_empty() {
        return Err("QMP portal screenshot has a partial pixel".to_string());
    }
    for pixel in pixel_rows {
        if *pixel == PORTAL_GROUND_RGB {
            ground = ground.saturating_add(1);
        } else if *pixel == PORTAL_FIELD_RGB {
            fields = fields.saturating_add(1);
        } else if *pixel == PORTAL_SELECTED_RGB {
            selections = selections.saturating_add(1);
        }
    }
    if ground < 150_000 || fields < 10_000 || selections < 5_000 {
        return Err(format!(
            "QMP portal screenshot has too few chooser pixels: ground={ground} field={fields} selected={selections}"
        ));
    }
    let checksum = portal_client_checksum(pixels, width)?;
    if checksum != presentation.checksum {
        return Err(format!(
            "QMP portal pixels have checksum {checksum:016x}, expected {:016x}",
            presentation.checksum
        ));
    }
    Ok(())
}

fn portal_client_checksum(pixels: &[u8], stride: usize) -> Result<u64, String> {
    let mut checksum = 0xcbf2_9ce4_8422_2325u64;
    for y in PORTAL_CLIENT_Y..PORTAL_CLIENT_Y.saturating_add(PORTAL_CLIENT_HEIGHT) {
        for x in PORTAL_CLIENT_X..PORTAL_CLIENT_X.saturating_add(PORTAL_CLIENT_WIDTH) {
            let [red, green, blue] = ppm_pixel(pixels, stride, x, y)?;
            // td-ui's raster writes each pixel opaque as [B, G, R, 0xff]; the
            // dialog's self-reported checksum folds every buffer byte, so the
            // alpha lane the PPM drops back is 0xff, not zero.
            for byte in [blue, green, red, 0xff] {
                checksum = (checksum ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    Ok(checksum)
}

fn parse_ppm(bytes: &[u8]) -> Result<(usize, usize, &[u8]), String> {
    let mut cursor = 0usize;
    let magic = ppm_token(bytes, &mut cursor)?;
    let width = ppm_number(ppm_token(bytes, &mut cursor)?, "width")?;
    let height = ppm_number(ppm_token(bytes, &mut cursor)?, "height")?;
    let maximum = ppm_number(ppm_token(bytes, &mut cursor)?, "maximum")?;
    if magic != b"P6" || maximum != 255 {
        return Err("QMP screenshot is not an eight-bit binary PPM".to_string());
    }
    let separator = bytes
        .get(cursor)
        .copied()
        .ok_or_else(|| "QMP screenshot omits its pixel separator".to_string())?;
    if !separator.is_ascii_whitespace() {
        return Err("QMP screenshot has an invalid pixel separator".to_string());
    }
    cursor = cursor.saturating_add(1);
    if separator == b'\r' && bytes.get(cursor) == Some(&b'\n') {
        cursor = cursor.saturating_add(1);
    }
    let pixels = bytes
        .get(cursor..)
        .ok_or_else(|| "QMP screenshot pixel offset escaped its bytes".to_string())?;
    let expected = width
        .checked_mul(height)
        .and_then(|count| count.checked_mul(3))
        .ok_or_else(|| "QMP screenshot dimensions overflow".to_string())?;
    if pixels.len() != expected {
        return Err(format!(
            "QMP screenshot carries {} pixel bytes, expected {expected}",
            pixels.len()
        ));
    }
    Ok((width, height, pixels))
}

fn ppm_token<'a>(bytes: &'a [u8], cursor: &mut usize) -> Result<&'a [u8], String> {
    loop {
        while bytes.get(*cursor).is_some_and(u8::is_ascii_whitespace) {
            *cursor = cursor.saturating_add(1);
        }
        if bytes.get(*cursor) != Some(&b'#') {
            break;
        }
        while bytes.get(*cursor).is_some_and(|byte| *byte != b'\n') {
            *cursor = cursor.saturating_add(1);
        }
        if *cursor > MAX_SCREENSHOT_HEADER_BYTES {
            return Err("QMP screenshot header exceeded its byte ceiling".to_string());
        }
    }
    let start = *cursor;
    while bytes
        .get(*cursor)
        .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'#')
    {
        *cursor = cursor.saturating_add(1);
    }
    if *cursor == start || *cursor > MAX_SCREENSHOT_HEADER_BYTES {
        return Err("QMP screenshot has a missing or oversized header token".to_string());
    }
    bytes
        .get(start..*cursor)
        .ok_or_else(|| "QMP screenshot header token escaped its bytes".to_string())
}

fn ppm_number(token: &[u8], name: &str) -> Result<usize, String> {
    let text =
        std::str::from_utf8(token).map_err(|_| format!("QMP screenshot {name} is not ASCII"))?;
    let number = text
        .parse::<usize>()
        .map_err(|_| format!("QMP screenshot {name} is not decimal"))?;
    if number.to_string() != text || number == 0 {
        return Err(format!("QMP screenshot {name} is not canonical"));
    }
    Ok(number)
}

fn ppm_pixel(pixels: &[u8], width: usize, x: usize, y: usize) -> Result<[u8; 3], String> {
    let offset = y
        .checked_mul(width)
        .and_then(|row| row.checked_add(x))
        .and_then(|pixel| pixel.checked_mul(3))
        .ok_or_else(|| "QMP screenshot pixel offset overflow".to_string())?;
    let Some([red, green, blue]) = pixels.get(offset..offset.saturating_add(3)) else {
        return Err("QMP screenshot sample escaped its pixels".to_string());
    };
    Ok([*red, *green, *blue])
}

fn qmp_deadline(timeout: Duration) -> Result<Instant, String> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| "QMP I/O deadline overflow".to_string())
}

fn qmp_remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "QMP I/O deadline expired".to_string())
}

/// Read at most the last `cap` bytes of `path`, decoded lossily — bounds memory
/// if qemu floods its diagnostics. A failed seek is propagated (not swallowed), and
/// the read is itself capped at `cap`, so this can never fall through to an
/// unbounded whole-file read.
fn read_tail(path: &Path, cap: usize) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let len = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?
        .len();
    let cap64 = cap as u64;
    if len > cap64 {
        f.seek(SeekFrom::Start(len - cap64))
            .map_err(|e| format!("seek {}: {e}", path.display()))?;
    }
    let mut bytes = Vec::new();
    // Cap the read at `cap` bytes even if the file grew since the stat, so a seek
    // that succeeded but landed short of EOF still can't read unboundedly.
    Read::take(&mut f, cap64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Create a fresh per-boot directory under `base` with 0700 permissions using
/// EXCLUSIVE creation (`mkdir`, which fails if the path already exists) so this
/// process is provably the sole creator. `AlreadyExists` — a leftover from a
/// crashed run, or a racing concurrent boot in the same process — is rejected and
/// retried under a fresh sequence number; any other error is fatal. `base` is the
/// runner's private scratch, already created by `setup()`.
fn create_scratch_dir(base: &Path, seq: &AtomicU64) -> Result<PathBuf, String> {
    for _ in 0..64 {
        let n = seq.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("qemu-boot-{n}"));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create {}: {e}", dir.display())),
        }
    }
    Err(format!(
        "could not create a fresh qemu-boot scratch dir under {} after 64 attempts",
        base.display()
    ))
}

fn qmp_scratch_path(base: &Path, pid: u32, sequence: u64) -> PathBuf {
    base.join(format!("td-qmp-{pid}-{sequence}"))
}

/// Keep QMP below `sockaddr_un.sun_path` independently of the checkout and
/// build scratch lengths while honoring the host's selected temporary
/// directory. The exclusive 0700 directory also prevents another host user
/// from connecting to the unauthenticated control socket.
fn create_qmp_scratch_dir(base: &Path, seq: &AtomicU64) -> Result<PathBuf, String> {
    for _ in 0..64 {
        let n = seq.fetch_add(1, Ordering::Relaxed);
        let dir = qmp_scratch_path(base, std::process::id(), n);
        let socket = dir.join("qmp.sock");
        let bytes = socket.as_os_str().as_bytes().len();
        if bytes > MAX_UNIX_SOCKET_PATH_BYTES {
            return Err(format!(
                "QMP socket path is {bytes} bytes, above the {}-byte Unix limit; set TMPDIR to a shorter private or sticky directory",
                MAX_UNIX_SOCKET_PATH_BYTES
            ));
        }
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("create {}: {error}", dir.display())),
        }
    }
    Err("could not create a fresh bounded QMP directory after 64 attempts".to_string())
}

/// Removes its scratch directory on drop, so `boot` leaves no temp files on ANY
/// return path — the happy path, an early `?` (e.g. a failed `spawn`), or a
/// mid-loop error return.
struct Scratch {
    dir: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Last `n` lines, for error context.
fn last_lines(text: &str, n: usize) -> &str {
    let Some(skip) = n.checked_sub(1) else {
        return "";
    };
    let last = text.strip_suffix('\n').unwrap_or(text);
    let start = last
        .rmatch_indices('\n')
        .nth(skip)
        .map_or(0, |(i, _)| i + 1);
    text.get(start..).unwrap_or_default()
}

struct ConsoleLines<'a>(&'a str);

impl std::fmt::Display for ConsoleLines<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, line) in self.0.lines().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            f.write_str(line)?;
        }
        Ok(())
    }
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = last_lines(text, n).lines().collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    static TEST_ADMISSION: Alloc = Alloc::UNLIMITED;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    /// Firefox's memory scales with the machine, but on these guests both
    /// shares stay under their floors, so the boot's soak runs against 1 GiB
    /// and 1.75 GiB and the hard cap stays below the guest's RAM.
    #[test]
    fn firefox_memory_resolves_to_its_floors_below_the_guests_ram() {
        let resources = td_recipe::catalog::lookup("firefox")
            .unwrap()
            .application_permissions
            .unwrap()
            .resources()
            .complete_or_default()
            .unwrap();
        for guest_mib in [
            SYSTEM_GUEST_MEMORY_MIB,
            install::INSTALLED_SYSTEM_MEMORY_MIB,
        ] {
            let guest = guest_mib.parse::<u64>().unwrap() * 1024 * 1024;
            let (high, max) = resources.resolve_memory(Some(guest)).unwrap();
            assert_eq!((high, max), (1 << 30, 1792 << 20), "{guest_mib} MiB");
            assert!(max < guest, "{guest_mib} MiB");
        }
    }

    // The first three spliced lines are as Linux 7.3.1 guests printed them, and
    // the next joins a marker to a record those boots printed.
    #[test]
    fn a_marker_line_may_carry_a_kernel_record_but_not_another_value() {
        for (line, marker) in [
            ("TD-SHUTDOWN-OK", "TD-SHUTDOWN-OK"),
            ("TD-SHUTDOWN-OK\r", "TD-SHUTDOWN-OK"),
            (
                "TD-SHUTDOWN-OKBTRFS info (device ram0): last unmount of filesystem 659de014",
                "TD-SHUTDOWN-OK",
            ),
            (
                "TD-METADATA-SKIPPED 1 key(s) other than plain ssh-ed25519sr 2:0:0:0: [sr1] \
                 tag#16 UNKNOWN(0x2003) Result: hostbyte=0x00 driverbyte=DRIVER_OK cmd_age=0s",
                "TD-METADATA-SKIPPED 1 key(s) other than plain ssh-ed25519",
            ),
            (
                "td-firstboot: machine-id presentrandom: crng init done",
                "td-firstboot: machine-id present",
            ),
            (
                "TD-SHUTDOWN-OKBuffer I/O error on dev sr1, logical block 66, async page read",
                "TD-SHUTDOWN-OK",
            ),
        ] {
            assert!(reports_marker(line, marker), "{line}");
        }
        for (line, marker) in [
            ("TD-METADATA-APPLIED keys=10", "TD-METADATA-APPLIED keys=1"),
            (
                "TD-METADATA-APPLIED keys=10random: crng init done",
                "TD-METADATA-APPLIED keys=1",
            ),
            (
                "TD-BOOT-VOLUME 1111 /dev/vdb2BTRFS info (device vdb2): first mount",
                "TD-BOOT-VOLUME 1111 /dev/vdb",
            ),
            (
                "TD-HOSTNAME-READY td-seeded2",
                "TD-HOSTNAME-READY td-seeded",
            ),
            ("TD-X one two", "TD-X one"),
            ("TD-X one: two", "TD-X one"),
            ("TD-SHUTDOWN-OK-LATER", "TD-SHUTDOWN-OK"),
            ("sr 2:0:0:0: [sr1] TD-SHUTDOWN-OK", "TD-SHUTDOWN-OK"),
            ("", "TD-SHUTDOWN-OK"),
        ] {
            assert!(!reports_marker(line, marker), "{line}");
        }
    }

    #[test]
    fn a_line_latch_reads_a_record_on_its_marker_across_reads() {
        let marker = b"TD-MARK";
        let latched = |haystack: &[u8]| {
            let mut found = false;
            latch_line_marker(&mut found, haystack, marker, true);
            found
        };
        assert!(latched(b"TD-MARK\n"));
        assert!(latched(b"TD-MARK\r\n"));
        assert!(latched(b"noise\nTD-MARK\r\n"));
        assert!(latched(b"TD-MARKrandom: crng init done\n"));
        assert!(latched(
            b"TD-MARKBuffer I/O error on dev sr1, logical block 66\r\n"
        ));
        // Not ended yet: this read says nothing, and a later one holding it decides.
        assert!(!latched(b"TD-MARK"));
        assert!(!latched(b"TD-MARKrandom: crng in"));
        for wrong in [
            &b"TD-MARK-LATER\n"[..],
            b"TD-MARK2\n",
            b"TD-MARK2random: crng init done\n",
            b"TD-MARK one: two\n",
            b"noise TD-MARK\n",
        ] {
            assert!(!latched(wrong), "{}", String::from_utf8_lossy(wrong));
        }
    }

    // The read's seam lands `into_record` bytes into the record, so the first read
    // holds the marker and no line end, and only the second can decide.
    fn latches_across_a_seam(record: &str, into_record: usize) -> bool {
        const CHUNK: usize = 8192;
        let dir = crate::test_temp::TempDir::new("td-console-splice").unwrap();
        let path = dir.path().join("console.log");
        let start = CHUNK - (TD_JAIL_SECCOMP_PROBE_MARKER.len() + into_record);
        let mut bytes = vec![b'x'; start];
        *bytes.last_mut().unwrap() = b'\n';
        bytes.extend_from_slice(TD_JAIL_SECCOMP_PROBE_MARKER.as_bytes());
        bytes.extend_from_slice(record.as_bytes());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            &mut evidence,
        )
        .unwrap();
        evidence.td_jail_seccomp
    }

    #[test]
    fn a_spliced_marker_line_survives_a_read_boundary() {
        let record = "sr 2:0:0:0: [sr1] tag#16 UNKNOWN(0x2003) Result: hostbyte=0x00";
        assert!(latches_across_a_seam(record, record.len() / 2));
        // By value, so a window too small for 1024 bytes on this marker fails here.
        // It is shared, so the longest marker's leaves this one some slack.
        let longest = format!("random: {}", "x".repeat(1024 - "random: ".len()));
        assert!(latches_across_a_seam(&longest, longest.len() - 1));
    }

    #[test]
    fn marker_lines_must_all_match_in_order() {
        let expected = ["TD-A", "TD-B"];
        assert!(reports_markers(&["TD-A", "TD-B"], &expected));
        assert!(reports_markers(
            &["TD-Arandom: crng init done", "TD-B"],
            &expected
        ));
        assert!(!reports_markers(&["TD-B", "TD-A"], &expected));
        assert!(!reports_markers(&["TD-A"], &expected));
        assert!(!reports_markers(&["TD-A", "TD-B", "TD-B"], &expected));
        assert!(!reports_markers(&["TD-A", "TD-C"], &expected));
    }

    #[test]
    fn volume_uuids_are_version_4_and_drawn_per_run() {
        let a = volume_uuid([0; 16]);
        let b = volume_uuid([255; 16]);
        assert_eq!(a, "00000000-0000-4000-8000-000000000000");
        assert_eq!(b, "ffffffff-ffff-4fff-bfff-ffffffffffff");
        let first = RunVolume::generate().unwrap();
        let second = RunVolume::generate().unwrap();
        assert_ne!(first.uuid(), second.uuid(), "each run draws its own UUID");
        for uuid in [first.uuid(), second.uuid()] {
            assert_eq!(uuid.len(), 36);
            assert_eq!(uuid.as_bytes()[14], b'4', "{uuid} is not version 4");
            assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        }
    }

    #[test]
    fn only_an_installation_is_an_installation_volume() {
        assert!(!RunVolume::generate().unwrap().installation);
        let builder = PathBuf::from("/builder");
        let root_owned = RunVolume::generate_root_owned(builder.clone()).unwrap();
        assert!(!root_owned.installation);
        assert_eq!(root_owned.root_owner.as_deref(), Some(builder.as_path()));
        let installation = RunVolume::installation(builder.clone()).unwrap();
        assert!(installation.installation);
        assert_eq!(installation.root_owner.as_deref(), Some(builder.as_path()));
    }

    #[test]
    fn system_audio_uses_one_explicit_silent_backend_and_hda_codec() {
        let mut command = Command::new("qemu-system-x86_64");
        attach_system_audio(&mut command, None);
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [
                "-audiodev",
                "none,id=audio0",
                "-device",
                "intel-hda",
                "-device",
                "hda-output,audiodev=audio0",
            ]
        );
    }

    #[test]
    fn firefox_audio_uses_one_bounded_exact_wav_backend() {
        let mut command = Command::new("qemu-system-x86_64");
        attach_system_audio(&mut command, Some(Path::new("/tmp/td,audio.wav")));
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [
                "-audiodev",
                "wav,id=audio0,path=/tmp/td,,audio.wav,out.frequency=48000,out.channels=2,out.format=s16",
                "-device",
                "intel-hda",
                "-device",
                "hda-output,audiodev=audio0,mixer=off",
            ]
        );
    }

    /// The outputs step passes only two outputs, primary active first.
    #[test]
    fn the_switch_needs_both_outputs_primary_active_first() {
        let listed =
            "output 0 soundcard-0 active Generic Analog;output 1 soundcard-1-0 - USB Audio;";
        assert!(switch_outputs_listed(listed).is_ok());
        for refused in [
            "",
            "output 0 soundcard-1-0 active USB Audio;output 1 soundcard-0 - Generic Analog;",
            "output 0 soundcard-0 active Generic Analog;output 1 card2-0 - USB Audio;",
            "output 0 soundcard-0 active HDA Intel;",
            "output 0 soundcard-0 - HDA Intel;output 1 soundcard-1-0 active USB Audio;",
            "output 0 soundcard-0 active HDA Intel;output 2 soundcard-1-0 - USB Audio;",
            "output 0 soundcard-0 active A;output 1 soundcard-1-0 - B;output 2 c-0 - C;",
            "td-audio: connect /run/td-audio/native: No such file or directory (os error 2);",
        ] {
            assert!(switch_outputs_listed(refused).is_err(), "{refused:?}");
        }
    }

    /// The switch step passes only a switch that succeeded and a tone sent
    /// whole, drained and never overflowed, both exiting 0.
    #[test]
    fn the_switch_needs_the_whole_tone_and_a_clean_switch() {
        let good = "output soundcard-1-0 exit 0 | stream 2 frames 192000 started 1 underflows 0 \
                    overflows 0 exit 0 ";
        assert!(switch_played(good).is_ok());
        for refused in [
            "output soundcard-0 exit 0 | stream 2 frames 192000 started 1 underflows 0 overflows 0 exit 0",
            "output soundcard-1-0 exit 0 | stream 2 frames 192000 started 2 underflows 0 overflows 0 exit 0",
            "output soundcard-1-0 exit 0 | stream 2 frames 192000 started 1 underflows 1 overflows 0 exit 0",
            "output soundcard-1-0 exit 1 | stream 2 frames 192000 started 1 underflows 0 overflows 0 exit 0",
            "td-audio: the daemon refused: not supported exit 1 | stream 2 frames 192000 \
             started 1 underflows 0 overflows 0 exit 0",
            "output soundcard-1-0 exit 0 | stream 2 frames 96000 started 1 underflows 0 overflows 0 exit 0",
            "output soundcard-1-0 exit 0 | stream 2 frames +192000 started 1 underflows 0 overflows 0 exit 0",
            "output soundcard-1-0 exit 0 | stream 2 frames 0192000 started 1 underflows 0 overflows 0 exit 0",
            "output soundcard-1-0 exit 0 | stream 2 frames 192000 started 1 underflows 0 overflows 1 exit 0",
            "output soundcard-1-0 exit 0 | td-audio: the daemon ended the stream: no output is left \
             to play it exit 1",
            "output soundcard-1-0 exit 0 stream 2 frames 192000 started 1 underflows 0 overflows 0 exit 0",
        ] {
            assert!(switch_played(refused).is_err(), "{refused:?}");
        }
    }

    /// The hot-plug steps: one line each, the machine changed before the
    /// adding, removing and returning steps alone, and QMP's device the
    /// native PCIe slot and capture.
    #[test]
    fn the_hotplug_steps_plug_in_out_and_back_in() {
        let steps = audio_hotplug_steps();
        for step in &steps {
            assert!(!step.command.contains('\n'), "{:?}", step.command);
            assert!(!step.command.starts_with(&step.report));
            assert!(step.command.contains(&format!("\\n{} ", step.report)));
        }
        let changes: Vec<_> = steps
            .iter()
            .map(|step| (step.report.as_str(), step.slot))
            .collect();
        assert_eq!(
            changes,
            [
                (HOTPLUG_BOOT_REPORT, None),
                (HOTPLUG_ADDED_REPORT, Some(SlotAction::Attach)),
                (HOTPLUG_CHOSEN_REPORT, None),
                (HOTPLUG_REMOVED_REPORT, Some(SlotAction::Detach)),
                (HOTPLUG_RETURNED_REPORT, Some(SlotAction::Attach)),
                (HOTPLUG_PLAYED_REPORT, None),
            ]
        );
        let removed = &steps[3].command;
        assert!(removed.contains(&format!("*' {SECONDARY_PCM} '*) ;; *) break;;")));
        assert!(steps[4]
            .command
            .contains(&format!("*' {SECONDARY_PCM} active '*) break;;")));
        assert!(steps
            .iter()
            .filter(|step| step.command.contains("do td-audio outputs "))
            .all(|step| step
                .command
                .contains(&format!("$(seq {HOTPLUG_WAIT_TENTHS})"))));
    }

    /// Each hot-plug report passes only the listing and the playing it
    /// names: a hot-added output that takes over, a fallback that leaves
    /// the USB output listed or plays short, and a return under a used
    /// index, not active or at another level all fail.
    #[test]
    fn the_hotplug_reports_hold_each_move_exact() {
        let steps = audio_hotplug_steps();
        let accepts = |at: usize, payload: &str| (steps[at].accepts)(payload);
        let hda = "output 0 soundcard-0 active Generic Analog;";
        assert!(accepts(0, hda));
        assert!(!accepts(
            0,
            "output 0 soundcard-0 active Generic Analog;output 1 soundcard-1-0 - USB;"
        ));
        assert!(!accepts(
            0,
            "td-audio: connect: No such file or directory (os error 2);"
        ));
        let added =
            "output 0 soundcard-0 active Generic Analog;output 1 soundcard-1-0 - USB Audio;";
        assert!(accepts(1, added));
        for refused in [
            hda,
            "output 0 soundcard-0 - Generic Analog;output 1 soundcard-1-0 active USB Audio;",
            "output 0 soundcard-0 active Generic Analog;output 1 soundcard-1-0 -;",
        ] {
            assert!(!accepts(1, refused), "{refused:?}");
        }
        assert!(accepts(2, "output soundcard-1-0 exit 0 volume 80% exit 0 "));
        for refused in [
            "output soundcard-1-0 exit 0 volume 81% exit 0",
            "output soundcard-0 exit 0 volume 80% exit 0",
            "output soundcard-1-0 exit 1 volume 80% exit 0",
        ] {
            assert!(!accepts(2, refused), "{refused:?}");
        }
        let fallback = "stream 2 frames 72000 started 1 underflows 0 overflows 0 exit 0 ";
        assert!(accepts(3, &format!("{hda}| {fallback}")));
        for refused in [
            format!("{added}| {fallback}"),
            format!("output 0 soundcard-0 - Generic Analog;| {fallback}"),
            format!("{hda}| stream 2 frames 96000 started 1 underflows 0 overflows 0 exit 0"),
            format!("{hda}| stream 2 frames 72000 started 2 underflows 0 overflows 0 exit 0"),
            format!("{hda} {fallback}"),
        ] {
            assert!(!accepts(3, &refused), "{refused:?}");
        }
        let back = "output 0 soundcard-0 - Generic Analog;output 2 soundcard-1-0 active USB Audio;";
        assert!(accepts(4, &format!("{back}| volume 80% exit 0 ")));
        for refused in [
            "output 0 soundcard-0 - Generic Analog;output 1 soundcard-1-0 active USB Audio;| volume 80% exit 0",
            "output 0 soundcard-0 active Generic Analog;output 2 soundcard-1-0 - USB Audio;| volume 80% exit 0",
            "output 0 soundcard-0 - Generic Analog;output 2 soundcard-1-0 active USB Audio;| volume 100% exit 0",
            "output 0 soundcard-0 - Generic Analog;output 2 soundcard-1-0 active USB Audio; volume 80% exit 0",
        ] {
            assert!(!accepts(4, refused), "{refused:?}");
        }
        assert!(accepts(
            5,
            "stream 2 frames 96000 started 1 underflows 0 overflows 0 exit 0"
        ));
        assert!(!accepts(5, fallback));
    }

    /// The level is the cube of its fraction, and the returning tone must carry
    /// it: full level, or the 40% that first failed the peak floor, fails.
    #[test]
    fn the_returned_level_is_heard_not_only_reported() {
        let percent: f64 = HOTPLUG_LEVEL.trim_end_matches('%').parse().unwrap();
        assert!((f64::powi(percent / 100.0, 3) - HOTPLUG_GAIN).abs() < 1e-9);
        assert!(hotplug_level_applied(10_000, 5_120).is_ok());
        for (hda, usb) in [
            (10_000, 10_000),
            (10_000, 9_412),
            (10_000, 4_819),
            (10_000, 602),
            (10_000, 4_500),
            (0, 0),
        ] {
            assert!(hotplug_level_applied(hda, usb).is_err(), "{hda} {usb}");
        }
    }

    /// Every step is one line, so nothing the console echoes of it can begin
    /// a report line; only printf's own `\n` can.
    #[test]
    fn each_switch_step_is_one_line_no_echo_can_report() {
        for step in audio_switch_steps() {
            assert!(!step.command.contains('\n'), "{:?}", step.command);
            assert!(
                !step.command.starts_with(&step.report),
                "{:?}",
                step.command
            );
            assert!(step.command.contains(&format!("\\n{} ", step.report)));
        }
    }

    /// One tone verifier, two sets of bounds: a second of tone is the HDA
    /// side of a switch and not the USB side, and neither is Firefox's.
    #[test]
    fn a_captured_tone_is_held_to_the_callers_bounds() {
        let dir = crate::test_temp::TempDir::new("td-audio-switch").unwrap();
        let path = dir.path().join("hda.wav");
        fs::write(&path, synthetic_firefox_wave(440.0, 1_000)).unwrap();
        let hda =
            verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_HDA_MS, false).unwrap();
        assert!((990..=1_000).contains(&hda.evidence.active_ms));
        assert_eq!(
            hda.first, 4_800,
            "the synthetic tone starts after 100 ms of silence"
        );
        let usb =
            verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, false).unwrap_err();
        assert!(usb.contains("outside 2300..=3800 ms"), "{usb}");
        assert!(verify_firefox_audio(&path, MAX_AUDIO_CAPTURE_BYTES).is_ok());
        fs::write(&path, synthetic_firefox_wave(440.0, 3_000)).unwrap();
        assert!(verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, false).is_ok());
        assert!(verify_firefox_audio(&path, MAX_AUDIO_CAPTURE_BYTES).is_err());
    }

    /// QEMU killed at the marker never writes its WAV's sizes: the header
    /// keeps the zeros it opened with, and a write may stop mid-frame. That
    /// capture reads as the file's whole frames, but only for a run that
    /// killed QEMU, and only with QEMU's zeros; any other size, and every
    /// format field, is still held exact.
    #[test]
    fn a_capture_whose_qemu_was_killed_reads_as_written() {
        let dir = crate::test_temp::TempDir::new("td-audio-killed").unwrap();
        let path = dir.path().join("usb.wav");
        let mut wave = synthetic_firefox_wave(440.0, 3_000);
        let finished = verify_tone_capture_bytes(&wave, false);
        wave[4..8].fill(0);
        wave[40..44].fill(0);
        wave.extend_from_slice(&[1, 2]);
        fs::write(&path, &wave).unwrap();
        let killed =
            verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, true).unwrap();
        assert_eq!(killed.evidence.active_ms, finished);
        // A finished header is no killed QEMU's.
        let mut finished_wave = synthetic_firefox_wave(440.0, 3_000);
        fs::write(&path, &finished_wave).unwrap();
        let sized =
            verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, true).unwrap_err();
        assert!(sized.contains("zero sizes"), "{sized}");
        // A killed QEMU whose USB output never played left a header alone.
        finished_wave.truncate(44);
        finished_wave[4..8].fill(0);
        finished_wave[40..44].fill(0);
        fs::write(&path, &finished_wave).unwrap();
        assert!(verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, true).is_err());
        let strict =
            verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, false).unwrap_err();
        assert!(strict.contains("not exact 48 kHz"), "{strict}");
        // One size left as QEMU's zero and the other not is no killed
        // capture, and a killed one must still be 48 kHz.
        let mut half = wave.clone();
        half[40..44].copy_from_slice(&4_u32.to_le_bytes());
        fs::write(&path, &half).unwrap();
        assert!(verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, true).is_err());
        let mut slow = wave.clone();
        slow[24..28].copy_from_slice(&44_100_u32.to_le_bytes());
        fs::write(&path, &slow).unwrap();
        let rate =
            verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, true).unwrap_err();
        assert!(rate.contains("not exact 48 kHz"), "{rate}");
    }

    fn verify_tone_capture_bytes(wave: &[u8], killed: bool) -> u64 {
        let dir = crate::test_temp::TempDir::new("td-audio-finished").unwrap();
        let path = dir.path().join("hda.wav");
        fs::write(&path, wave).unwrap();
        verify_tone_capture(&path, MAX_AUDIO_CAPTURE_BYTES, SWITCH_USB_MS, killed)
            .unwrap()
            .evidence
            .active_ms
    }

    fn synthetic_firefox_wave_signal(
        hertz: f64,
        active_ms: u64,
        dc: f64,
        amplitude: f64,
    ) -> Vec<u8> {
        let leading = 4_800_usize;
        let active =
            usize::try_from(u64::from(FIREFOX_AUDIO_RATE).saturating_mul(active_ms) / 1_000)
                .unwrap();
        let trailing = 9_600_usize;
        let frames = leading + active + trailing;
        let data_len = u32::try_from(frames.saturating_mul(4)).unwrap();
        let mut wave = Vec::with_capacity(44 + data_len as usize);
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&data_len.saturating_add(36).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16_u32.to_le_bytes());
        wave.extend_from_slice(&1_u16.to_le_bytes());
        wave.extend_from_slice(&FIREFOX_AUDIO_CHANNELS.to_le_bytes());
        wave.extend_from_slice(&FIREFOX_AUDIO_RATE.to_le_bytes());
        wave.extend_from_slice(&FIREFOX_AUDIO_RATE.saturating_mul(4).to_le_bytes());
        wave.extend_from_slice(&4_u16.to_le_bytes());
        wave.extend_from_slice(&16_u16.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let sample = if frame < leading || frame >= leading + active {
                0_i16
            } else {
                let active_frame = frame - leading;
                let angle = std::f64::consts::TAU * hertz * active_frame as f64
                    / f64::from(FIREFOX_AUDIO_RATE)
                    + 0.73;
                (dc + angle.sin() * amplitude) as i16
            };
            wave.extend_from_slice(&sample.to_le_bytes());
            wave.extend_from_slice(&sample.to_le_bytes());
        }
        wave
    }

    fn synthetic_firefox_wave(hertz: f64, active_ms: u64) -> Vec<u8> {
        synthetic_firefox_wave_signal(hertz, active_ms, 0.0, 8_000.0)
    }

    fn synthetic_phase_reset_firefox_wave() -> Vec<u8> {
        let leading = 4_800_usize;
        let active = 57_600_usize;
        let mut wave = synthetic_firefox_wave(440.0, 1_200);
        for frame in 0..active {
            let phase = if frame < 1_920 {
                0.73
            } else if frame < 5_760 {
                2.91
            } else {
                -0.42
            };
            let angle = std::f64::consts::TAU * 440.0 * frame as f64
                / f64::from(FIREFOX_AUDIO_RATE)
                + phase;
            let sample = (angle.sin() * 8_000.0) as i16;
            let offset = 44_usize.saturating_add(leading.saturating_add(frame).saturating_mul(4));
            if let Some(stereo) = wave.get_mut(offset..offset.saturating_add(4)) {
                stereo
                    .get_mut(..2)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
                stereo
                    .get_mut(2..)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
            }
        }
        wave
    }

    fn synthetic_clustered_crossing_resets_firefox_wave() -> Vec<u8> {
        let leading = 4_800_usize;
        let active = 57_600_usize;
        let reset_frames = 2_400_usize;
        let mut wave = synthetic_firefox_wave(440.0, 1_200);
        for frame in 0..active {
            let phase_steps = frame.min(reset_frames) / 100;
            let phase = phase_steps as f64 * std::f64::consts::FRAC_PI_2;
            let angle = std::f64::consts::TAU * 440.0 * frame as f64
                / f64::from(FIREFOX_AUDIO_RATE)
                + phase;
            let sample = (angle.sin() * 8_000.0) as i16;
            let offset = 44_usize.saturating_add(leading.saturating_add(frame).saturating_mul(4));
            if let Some(stereo) = wave.get_mut(offset..offset.saturating_add(4)) {
                stereo
                    .get_mut(..2)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
                stereo
                    .get_mut(2..)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
            }
        }
        wave
    }

    fn synthetic_repeated_phase_reset_firefox_wave() -> Vec<u8> {
        let leading = 4_800_usize;
        let active = 57_600_usize;
        let mut wave = synthetic_firefox_wave(440.0, 1_200);
        for frame in 0..active {
            let segment = frame / FIREFOX_AUDIO_FIT_WINDOW_FRAMES;
            let phase = if segment.is_multiple_of(2) {
                0.0
            } else {
                std::f64::consts::PI
            };
            let angle = std::f64::consts::TAU * 440.0 * frame as f64
                / f64::from(FIREFOX_AUDIO_RATE)
                + phase;
            let sample = (angle.sin() * 8_000.0) as i16;
            let offset = 44_usize.saturating_add(leading.saturating_add(frame).saturating_mul(4));
            if let Some(stereo) = wave.get_mut(offset..offset.saturating_add(4)) {
                stereo
                    .get_mut(..2)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
                stereo
                    .get_mut(2..)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
            }
        }
        wave
    }

    fn synthetic_seven_transient_runs_firefox_wave() -> Vec<u8> {
        let leading = 4_800_usize;
        let active = 57_600_usize;
        let mut wave = synthetic_firefox_wave(440.0, 1_200);
        for frame in 0..active {
            let phase = if (frame / 7_200).is_multiple_of(2) {
                0.0
            } else {
                std::f64::consts::FRAC_PI_2
            };
            let angle = std::f64::consts::TAU * 440.0 * frame as f64
                / f64::from(FIREFOX_AUDIO_RATE)
                + phase;
            let sample = (angle.sin() * 8_000.0) as i16;
            let offset = 44_usize.saturating_add(leading.saturating_add(frame).saturating_mul(4));
            if let Some(stereo) = wave.get_mut(offset..offset.saturating_add(4)) {
                stereo
                    .get_mut(..2)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
                stereo
                    .get_mut(2..)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
            }
        }
        wave
    }

    fn synthetic_transient_prefix_firefox_wave(prefix_frames: usize) -> Vec<u8> {
        let leading = 4_800_usize;
        let active = 57_600_usize;
        let mut wave = synthetic_firefox_wave(440.0, 1_200);
        for frame in 0..prefix_frames.min(active) {
            let phase = if (frame / 2_400).is_multiple_of(2) {
                0.73
            } else {
                2.20
            };
            let angle = std::f64::consts::TAU * 440.0 * frame as f64
                / f64::from(FIREFOX_AUDIO_RATE)
                + phase;
            let sample = (angle.sin() * 8_000.0) as i16;
            let offset = 44_usize.saturating_add(leading.saturating_add(frame).saturating_mul(4));
            if let Some(stereo) = wave.get_mut(offset..offset.saturating_add(4)) {
                stereo
                    .get_mut(..2)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
                stereo
                    .get_mut(2..)
                    .unwrap()
                    .copy_from_slice(&sample.to_le_bytes());
            }
        }
        wave
    }

    fn synthetic_clock_stretched_firefox_wave(output_frames: usize) -> Vec<u8> {
        let leading = 4_800_usize;
        let trailing = 9_600_usize;
        let frames = leading + output_frames + trailing;
        let data_len = u32::try_from(frames.saturating_mul(4)).unwrap();
        let mut wave = Vec::with_capacity(44 + data_len as usize);
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&data_len.saturating_add(36).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16_u32.to_le_bytes());
        wave.extend_from_slice(&1_u16.to_le_bytes());
        wave.extend_from_slice(&FIREFOX_AUDIO_CHANNELS.to_le_bytes());
        wave.extend_from_slice(&FIREFOX_AUDIO_RATE.to_le_bytes());
        wave.extend_from_slice(&FIREFOX_AUDIO_RATE.saturating_mul(4).to_le_bytes());
        wave.extend_from_slice(&4_u16.to_le_bytes());
        wave.extend_from_slice(&16_u16.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let sample = if frame < leading || frame >= leading + output_frames {
                0_i16
            } else {
                let output_frame = frame - leading;
                let source_frame =
                    output_frame as f64 * f64::from(FIREFOX_AUDIO_RATE) / output_frames as f64;
                let angle = std::f64::consts::TAU * FIREFOX_AUDIO_HZ * source_frame
                    / f64::from(FIREFOX_AUDIO_RATE)
                    + 0.73;
                (angle.sin() * 8_000.0) as i16
            };
            wave.extend_from_slice(&sample.to_le_bytes());
            wave.extend_from_slice(&sample.to_le_bytes());
        }
        wave
    }

    #[test]
    fn firefox_wave_oracle_accepts_only_the_expected_active_tone() {
        assert_eq!(FIREFOX_AUDIO_MAX_INTERNAL_QUIET_FRAMES, 64);
        assert_eq!(FIREFOX_AUDIO_MIN_HZ, 435.0);
        assert_eq!(FIREFOX_AUDIO_MAX_HZ, 445.0);
        assert_eq!(FIREFOX_AUDIO_FIT_WINDOW_FRAMES, 4_800);
        assert_eq!(FIREFOX_AUDIO_FIT_STRIDE_FRAMES, 2_400);
        assert_eq!(FIREFOX_AUDIO_MIN_MEAN_CORRELATION, 0.85);
        assert_eq!(FIREFOX_AUDIO_MIN_WINDOW_CORRELATION, 0.9);
        assert_eq!(FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS, 7);
        assert_eq!(FIREFOX_AUDIO_MAX_TRANSIENT_RUNS, 2);
        let wave = synthetic_firefox_wave(440.0, 1_000);
        let accepted = verify_firefox_audio_bytes(&wave).unwrap();
        assert!((990..=1_000).contains(&accepted.active_ms));
        assert!(accepted.peak > 7_900);
        assert!(accepted.left_ac_rms > 5_000.0);
        assert!(accepted.right_ac_rms > 5_000.0);
        assert_eq!(accepted.fitted_hz, 440.0);
        assert!(accepted.left_correlation > 0.999);
        assert!(accepted.right_correlation > 0.999);
        assert_eq!(accepted.left_transient_windows, 0);
        assert_eq!(accepted.right_transient_windows, 0);
        assert_eq!(accepted.left_transient_runs, 0);
        assert_eq!(accepted.right_transient_runs, 0);

        let boundary = FirefoxToneFit {
            hertz: 440.0,
            left_correlation: FIREFOX_AUDIO_MIN_MEAN_CORRELATION,
            right_correlation: FIREFOX_AUDIO_MIN_MEAN_CORRELATION,
            left_ac_rms: FIREFOX_AUDIO_MIN_AC_RMS,
            right_ac_rms: FIREFOX_AUDIO_MIN_AC_RMS,
            left_transient_windows: FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS,
            right_transient_windows: FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS,
            left_transient_runs: FIREFOX_AUDIO_MAX_TRANSIENT_RUNS,
            right_transient_runs: FIREFOX_AUDIO_MAX_TRANSIENT_RUNS,
        };
        assert!(validate_firefox_tone_correlation(boundary).is_ok());
        assert!(validate_firefox_tone_correlation(FirefoxToneFit {
            left_correlation: FIREFOX_AUDIO_MIN_MEAN_CORRELATION - 0.01,
            ..boundary
        })
        .unwrap_err()
        .contains("mean window correlations"));
        assert!(validate_firefox_tone_correlation(FirefoxToneFit {
            left_transient_windows: FIREFOX_AUDIO_MAX_TRANSIENT_WINDOWS + 1,
            ..boundary
        })
        .unwrap_err()
        .contains("windows below"));
        assert!(validate_firefox_tone_correlation(FirefoxToneFit {
            right_transient_runs: FIREFOX_AUDIO_MAX_TRANSIENT_RUNS + 1,
            ..boundary
        })
        .unwrap_err()
        .contains("windows below"));

        let scheduled = verify_firefox_audio_bytes(&synthetic_firefox_wave(440.0, 1_200)).unwrap();
        assert!((1_190..=1_200).contains(&scheduled.active_ms));

        let stretched =
            verify_firefox_audio_bytes(&synthetic_clock_stretched_firefox_wave(48_194)).unwrap();
        assert!((438.0..=438.5).contains(&stretched.fitted_hz));
        assert!(stretched.left_correlation > 0.99);
        assert!(stretched.right_correlation > 0.99);

        let seq = AtomicU64::new(2700);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("firefox.wav");
        fs::write(&path, &wave).unwrap();
        let streamed = verify_firefox_audio(&path, MAX_AUDIO_CAPTURE_BYTES).unwrap();
        assert_eq!(streamed.active_ms, accepted.active_ms);
        assert_eq!(streamed.peak, accepted.peak);
        assert_eq!(streamed.fitted_hz, accepted.fitted_hz);
        assert_eq!(streamed.left_crossing_hz, accepted.left_crossing_hz);
        assert_eq!(streamed.right_crossing_hz, accepted.right_crossing_hz);
        assert_eq!(streamed.left_correlation, accepted.left_correlation);
        assert_eq!(streamed.right_correlation, accepted.right_correlation);

        let reset = verify_firefox_audio_bytes(&synthetic_phase_reset_firefox_wave()).unwrap();
        assert!((435.0..=445.0).contains(&reset.left_crossing_hz));
        assert!((435.0..=445.0).contains(&reset.right_crossing_hz));
        assert!(reset.left_correlation > 0.9);
        assert!(reset.right_correlation > 0.9);
        assert_eq!(reset.left_transient_windows, 3);
        assert_eq!(reset.right_transient_windows, 3);
        assert_eq!(reset.left_transient_runs, 1);
        assert_eq!(reset.right_transient_runs, 1);

        let clustered = synthetic_clustered_crossing_resets_firefox_wave();
        let clustered_active = clustered
            .get(44 + 4_800 * 4..44 + (4_800 + 57_600) * 4)
            .unwrap();
        let whole_span_crossing = window_zero_crossing_hertz(clustered_active, 57_600, 0).unwrap();
        assert!(whole_span_crossing > FIREFOX_AUDIO_MAX_HZ);
        let clustered = verify_firefox_audio_bytes(&clustered).unwrap();
        assert!((439.0..=441.0).contains(&clustered.left_crossing_hz));
        assert!((439.0..=441.0).contains(&clustered.right_crossing_hz));
        assert_eq!(clustered.left_transient_windows, 1);
        assert_eq!(clustered.right_transient_windows, 1);
        assert_eq!(clustered.left_transient_runs, 1);
        assert_eq!(clustered.right_transient_runs, 1);

        let excessive_windows = synthetic_transient_prefix_firefox_wave(19_200);
        let active = excessive_windows
            .get(44 + 4_800 * 4..44 + (4_800 + 57_600) * 4)
            .unwrap();
        let excessive_window_fit = fit_firefox_tone(active, 57_600).unwrap();
        assert!(excessive_window_fit.left_correlation >= FIREFOX_AUDIO_MIN_MEAN_CORRELATION);
        assert!(excessive_window_fit.right_correlation >= FIREFOX_AUDIO_MIN_MEAN_CORRELATION);
        assert_eq!(excessive_window_fit.left_transient_windows, 8);
        assert_eq!(excessive_window_fit.right_transient_windows, 8);
        assert_eq!(excessive_window_fit.left_transient_runs, 1);
        assert_eq!(excessive_window_fit.right_transient_runs, 1);
        assert!(verify_firefox_audio_bytes(&excessive_windows)
            .unwrap_err()
            .contains("windows below"));

        let excessive_transients = synthetic_seven_transient_runs_firefox_wave();
        let active = excessive_transients
            .get(44 + 4_800 * 4..44 + (4_800 + 57_600) * 4)
            .unwrap();
        let excessive_fit = fit_firefox_tone(active, 57_600).unwrap();
        assert!(excessive_fit.left_correlation >= FIREFOX_AUDIO_MIN_MEAN_CORRELATION);
        assert!(excessive_fit.right_correlation >= FIREFOX_AUDIO_MIN_MEAN_CORRELATION);
        assert_eq!(excessive_fit.left_transient_windows, 7);
        assert_eq!(excessive_fit.right_transient_windows, 7);
        assert_eq!(excessive_fit.left_transient_runs, 7);
        assert_eq!(excessive_fit.right_transient_runs, 7);
        assert!(verify_firefox_audio_bytes(&excessive_transients)
            .unwrap_err()
            .contains("windows below"));

        let repeated_reset =
            verify_firefox_audio_bytes(&synthetic_repeated_phase_reset_firefox_wave());
        assert!(repeated_reset
            .unwrap_err()
            .contains("mean window correlations"));

        let oversized = dir.join("oversized.wav");
        File::create(&oversized)
            .unwrap()
            .set_len(MAX_AUDIO_CAPTURE_BYTES + 1)
            .unwrap();
        assert!(verify_firefox_audio(&oversized, MAX_AUDIO_CAPTURE_BYTES)
            .unwrap_err()
            .contains("over the"));

        assert!(
            verify_firefox_audio(&path, u64::try_from(wave.len() - 1).unwrap())
                .unwrap_err()
                .contains("over the")
        );

        let tiny_tone = synthetic_firefox_wave_signal(440.0, 1_000, 2_000.0, 1.0);
        fs::write(&path, tiny_tone).unwrap();
        let tiny_error = verify_firefox_audio(&path, MAX_AUDIO_CAPTURE_BYTES).unwrap_err();
        assert!(tiny_error.contains("AC RMS"));
        assert!(tiny_error.contains("active frames span 4800..=52799"));
        assert!(tiny_error.contains("frames reached the 256-sample floor"));
        assert!(tiny_error.contains("longest internal quiet run was"));

        assert!(verify_firefox_audio_bytes(&synthetic_firefox_wave(435.25, 1_000)).is_ok());
        assert!(verify_firefox_audio_bytes(&synthetic_firefox_wave(444.75, 1_000)).is_ok());
        let wrong_tone = verify_firefox_audio_bytes(&synthetic_firefox_wave(434.75, 1_000));
        assert!(wrong_tone.unwrap_err().contains("zero-crossing frequency"));
        let high_tone = verify_firefox_audio_bytes(&synthetic_firefox_wave(445.25, 1_000));
        assert!(high_tone.unwrap_err().contains("zero-crossing frequency"));
        let short = verify_firefox_audio_bytes(&synthetic_firefox_wave(440.0, 500));
        assert!(short.unwrap_err().contains("active span"));
        let long = verify_firefox_audio_bytes(&synthetic_firefox_wave(440.0, 1_400));
        assert!(long.unwrap_err().contains("active span"));
        let mut silence = synthetic_firefox_wave(440.0, 1_000);
        silence.get_mut(44..).unwrap().fill(0);
        assert!(verify_firefox_audio_bytes(&silence)
            .unwrap_err()
            .contains("silent"));

        let mut one_channel = synthetic_firefox_wave(440.0, 1_000);
        for frame in one_channel.get_mut(44..).unwrap().chunks_exact_mut(4) {
            frame.get_mut(2..4).unwrap().fill(0);
        }
        assert!(verify_firefox_audio_bytes(&one_channel)
            .unwrap_err()
            .contains("AC RMS"));

        let mut allowed_gap = synthetic_firefox_wave(440.0, 1_000);
        let gap_start = 44 + (4_800 + 24_000) * 4;
        allowed_gap
            .get_mut(gap_start..gap_start + FIREFOX_AUDIO_MAX_INTERNAL_QUIET_FRAMES * 4)
            .unwrap()
            .fill(0);
        assert!(verify_firefox_audio_bytes(&allowed_gap).is_ok());
        let mut refused_gap = synthetic_firefox_wave(440.0, 1_000);
        refused_gap
            .get_mut(gap_start..gap_start + (FIREFOX_AUDIO_MAX_INTERNAL_QUIET_FRAMES + 1) * 4)
            .unwrap()
            .fill(0);
        assert!(verify_firefox_audio_bytes(&refused_gap)
            .unwrap_err()
            .contains("internal quiet run"));

        let mut malformed = synthetic_firefox_wave(440.0, 1_000);
        malformed.get_mut(..4).unwrap().copy_from_slice(b"NOPE");
        assert!(verify_firefox_audio_bytes(&malformed)
            .unwrap_err()
            .contains("canonical RIFF/PCM"));
        fs::write(&path, malformed).unwrap();
        assert!(verify_firefox_audio(&path, MAX_AUDIO_CAPTURE_BYTES)
            .unwrap_err()
            .contains("canonical RIFF/PCM"));
    }

    #[test]
    fn firefox_wave_fit_includes_the_terminal_active_samples() {
        let active = usize::try_from(u64::from(FIREFOX_AUDIO_RATE) * 949 / 1_000).unwrap();
        let leading = 4_800_usize;
        let mut wave = synthetic_firefox_wave(440.0, 949);
        let active_start = 44 + leading * 4;
        let active_end = active_start + active * 4;
        let original =
            fit_firefox_tone(wave.get(active_start..active_end).unwrap(), active).unwrap();
        let changed = 2_352_usize;
        let changed_start = active_end - changed * 4;
        for (frame, stereo) in wave
            .get_mut(changed_start..active_end)
            .unwrap()
            .chunks_exact_mut(4)
            .enumerate()
        {
            let sample = if frame.is_multiple_of(2) {
                8_000_i16
            } else {
                -8_000_i16
            };
            stereo
                .get_mut(..2)
                .unwrap()
                .copy_from_slice(&sample.to_le_bytes());
            stereo
                .get_mut(2..)
                .unwrap()
                .copy_from_slice(&sample.to_le_bytes());
        }
        let corrupted =
            fit_firefox_tone(wave.get(active_start..active_end).unwrap(), active).unwrap();
        assert!(corrupted.left_correlation < original.left_correlation - 0.02);
        assert!(corrupted.right_correlation < original.right_correlation - 0.02);
    }

    fn portal_test_ppm() -> Vec<u8> {
        let width = QMP_OUTPUT_WIDTH as usize;
        let height = QMP_OUTPUT_HEIGHT as usize;
        let mut pixels = vec![0x11; width.saturating_mul(height).saturating_mul(3)];
        let mut fill =
            |left: usize, top: usize, fill_width: usize, fill_height: usize, color: [u8; 3]| {
                for y in top..top.saturating_add(fill_height) {
                    for x in left..left.saturating_add(fill_width) {
                        let Some(offset) = y
                            .checked_mul(width)
                            .and_then(|row| row.checked_add(x))
                            .and_then(|pixel| pixel.checked_mul(3))
                        else {
                            continue;
                        };
                        if let Some(pixel) = pixels.get_mut(offset..offset.saturating_add(3)) {
                            pixel.copy_from_slice(&color);
                        }
                    }
                }
            };
        // Ground fills the whole client; the filter field floats on paper over
        // the third row and the selected list row is highlighted a row below,
        // matching the client-local sample points the validator reads.
        fill(
            PORTAL_CLIENT_X,
            PORTAL_CLIENT_Y,
            PORTAL_CLIENT_WIDTH,
            PORTAL_CLIENT_HEIGHT,
            PORTAL_GROUND_RGB,
        );
        fill(
            PORTAL_CLIENT_X.saturating_add(8),
            PORTAL_CLIENT_Y.saturating_add(80),
            PORTAL_CLIENT_WIDTH.saturating_sub(32),
            24,
            PORTAL_FIELD_RGB,
        );
        fill(
            PORTAL_CLIENT_X.saturating_add(8),
            PORTAL_CLIENT_Y.saturating_add(108),
            PORTAL_CLIENT_WIDTH.saturating_sub(32),
            24,
            PORTAL_SELECTED_RGB,
        );
        let mut ppm = format!("P6\n# qmp fixture\n{width} {height}\n255\n").into_bytes();
        ppm.extend_from_slice(&pixels);
        ppm
    }

    #[test]
    fn contains_matches_substrings_and_boundaries() {
        assert!(contains(
            b"boot log: TD-USERLAND-OK done",
            MARKER.as_bytes()
        ));
        assert!(contains(b"abc", b"a")); // at the very start
        assert!(contains(b"abc", b"c")); // at the very end
        assert!(contains(b"abc", b"abc")); // full length
        assert!(!contains(b"abc", b"d")); // absent
        assert!(!contains(b"ab", b"abc")); // needle longer than haystack
        assert!(!contains(b"anything", b"")); // empty needle never matches
    }

    #[test]
    fn qmp_screenshot_requires_the_centred_modal_chooser_pixels() {
        let seq = AtomicU64::new(9_100);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let valid = dir.join("valid.ppm");
        let valid_bytes = portal_test_ppm();
        let (width, _, pixels) = parse_ppm(&valid_bytes).unwrap();
        let presentation = PortalPresentation {
            width: PORTAL_CLIENT_WIDTH,
            height: PORTAL_CLIENT_HEIGHT,
            checksum: portal_client_checksum(pixels, width).unwrap(),
        };
        fs::write(&valid, valid_bytes).unwrap();
        validate_portal_screenshot(&valid, presentation).unwrap();

        let wrong = dir.join("wrong.ppm");
        let mut bytes = portal_test_ppm();
        let (_, _, pixels) = parse_ppm(&bytes).unwrap();
        let pixel_offset = pixels.as_ptr() as usize - bytes.as_ptr() as usize;
        let sample = PORTAL_CLIENT_Y
            .checked_mul(QMP_OUTPUT_WIDTH as usize)
            .and_then(|row| row.checked_add(PORTAL_CLIENT_X))
            .and_then(|pixel| pixel.checked_mul(3))
            .and_then(|offset| pixel_offset.checked_add(offset))
            .unwrap();
        bytes
            .get_mut(sample..sample.saturating_add(3))
            .unwrap()
            .copy_from_slice(&[0, 0, 0]);
        fs::write(&wrong, bytes).unwrap();
        assert!(validate_portal_screenshot(&wrong, presentation)
            .unwrap_err()
            .contains("missed its centred palette"));

        assert!(parse_ppm(b"P6\n1280 800\n255\nshort")
            .unwrap_err()
            .contains("pixel bytes"));
    }

    #[test]
    fn contains_finds_marker_split_across_chunks() {
        // Mirrors drain_console appending in chunks: the marker only becomes
        // present once BOTH halves are in the rolling buffer.
        let mut buf = Vec::new();
        buf.extend_from_slice(b"...TD-USER");
        assert!(!contains(&buf, MARKER.as_bytes()));
        buf.extend_from_slice(b"LAND-OK...");
        assert!(contains(&buf, MARKER.as_bytes()));
    }

    #[test]
    fn drive_arg_is_readonly_raw_with_the_device_id() {
        let arg = drive_arg(Path::new("/scratch/erofs-probe.img"), true);
        let s = arg.to_string_lossy();
        assert!(s.contains("id=disk0"), "missing id: {s}");
        // Read-only + raw + the exact backing file, and if=none (no implicit controller).
        assert!(s.contains("readonly=on"), "not read-only: {s}");
        assert!(s.contains("format=raw"), "not raw: {s}");
        assert!(s.contains("if=none"), "not if=none: {s}");
        // A comma-free path is passed through verbatim after file=.
        assert!(
            s.ends_with("file=/scratch/erofs-probe.img"),
            "wrong file: {s}"
        );
    }

    /// Nothing is captured before the marker; a capture that cannot be
    /// taken is retried, and the deadline then fails naming it.
    #[test]
    fn a_screen_watch_retries_until_its_deadline() {
        let check = |_: &[u8]| -> Result<bool, String> { Ok(true) };
        let expect = ScreenExpect {
            what: "the bar",
            check: &check,
        };
        let socket = env::temp_dir()
            .join(format!("td-screen-watch-{}", std::process::id()))
            .join("qmp.sock");
        let mut watch = ScreenWatch::new(expect, socket);
        watch.poll(&TEST_ADMISSION, false).unwrap();
        assert!(watch.until.is_none() && watch.next.is_none());
        watch.poll(&TEST_ADMISSION, true).unwrap();
        assert!(!watch.seen && watch.until.is_some());
        assert!(watch
            .failed
            .as_deref()
            .unwrap()
            .starts_with("connect QMP socket"));
        watch.until = Some(Instant::now());
        let error = watch.poll(&TEST_ADMISSION, true).unwrap_err();
        assert!(
            error.starts_with(
                "the display did not show the bar within 120s of the marker; \
                 its last capture failed: connect QMP socket"
            ),
            "{error}"
        );
    }

    #[test]
    fn qmp_arg_doubles_path_commas_and_keeps_option_separators() {
        assert_eq!(
            qmp_arg(Path::new("/scratch/a,b.sock")).as_bytes(),
            b"unix:/scratch/a,,b.sock,server=on,wait=off"
        );
        let non_utf8 = PathBuf::from(OsString::from_vec(vec![b'/', 0xff, b',', b'x']));
        assert_eq!(
            qmp_arg(&non_utf8).as_bytes(),
            [
                b"unix:/".as_slice(),
                &[0xff],
                b",,x,server=on,wait=off".as_slice()
            ]
            .concat()
        );
    }

    #[test]
    fn qmp_socket_path_is_private_and_bounded_at_maximal_identifiers() {
        let base = env::temp_dir();
        let dir = qmp_scratch_path(&base, u32::MAX, u64::MAX);
        let path = dir.join("qmp.sock");
        assert_eq!(dir.parent(), Some(base.as_path()));
        assert!(path.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES);

        let seq = AtomicU64::new(9_000);
        let created = create_qmp_scratch_dir(&base, &seq).unwrap();
        let guard = Scratch {
            dir: created.clone(),
        };
        assert_eq!(
            fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(guard);
        assert!(!created.exists());

        let long_base = PathBuf::from(format!("/{}", "x".repeat(108)));
        let error = create_qmp_scratch_dir(&long_base, &AtomicU64::new(0)).unwrap_err();
        assert!(error.contains("set TMPDIR to a shorter"));
    }

    #[test]
    fn authority_qmp_input_waits_for_launch_and_teardown_acknowledgements() {
        let seq = AtomicU64::new(8_201);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("qmp.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"{\"QMP\":{\"version\":{}}}\r\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut commands = Vec::new();
            for _ in 0..3 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                commands.push(line);
                stream.write_all(b"{\"return\":{}}\r\n").unwrap();
            }
            commands
        });
        let mut controller = PhysicalInputController::new(&TEST_ADMISSION, path);
        let mut evidence = ConsoleEvidence::default();
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::AuthorityArm);
        assert!(controller.qmp.is_none());
        evidence.td_terminal_authority_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::AuthorityLaunch);
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::AuthorityLaunch);
        evidence.td_terminal_authority_ready = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::AuthorityClose);
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::AuthorityClose);
        evidence.td_terminal_authority = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Arm);
        let commands = server.join().unwrap();
        assert!(commands[0].contains("qmp_capabilities"));
        assert!(commands[1].contains("meta_l"));
        assert!(commands[1].contains("\"data\":\"t\""));
        assert!(commands[2].contains("ctrl"));
        assert!(commands[2].contains("\"data\":\"d\""));
    }

    #[test]
    fn physical_input_cannot_pass_without_terminal_authority_teardown() {
        let mut result = BootResult {
            evidence: ConsoleEvidence::default(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        for (field, marker) in [
            (0, TD_TERMINAL_AUTHORITY_ARMED_MARKER),
            (1, TD_TERMINAL_AUTHORITY_READY_MARKER),
        ] {
            assert!(validate_firefox_input(&TEST_ADMISSION, &result, false)
                .unwrap_err()
                .contains(marker));
            if field == 0 {
                result.evidence.td_terminal_authority_armed = true;
            } else {
                result.evidence.td_terminal_authority_ready = true;
            }
        }
        assert!(validate_firefox_input(&TEST_ADMISSION, &result, false)
            .unwrap_err()
            .contains(TD_TERMINAL_AUTHORITY_MARKER));
        result.evidence.td_terminal_authority = true;
        assert!(!validate_firefox_input(&TEST_ADMISSION, &result, false)
            .unwrap_err()
            .contains(TD_TERMINAL_AUTHORITY_MARKER));
    }

    #[test]
    fn device_denial_evidence_requires_its_own_complete_line() {
        for text in [
            "TD-COMPOSITOR-DEVICES-PRIVATE-extra\n",
            "xTD-COMPOSITOR-DEVICES-PRIVATE\n",
        ] {
            let mut evidence = ConsoleEvidence::default();
            latch_console_evidence(&mut evidence, text.as_bytes(), b"unrelated");
            assert!(!evidence.compositor_devices_private);
        }
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            b"\nTD-COMPOSITOR-DEVICES-PRIVATE\r\n",
            b"unrelated",
        );
        assert!(evidence.compositor_devices_private);
    }

    #[test]
    fn authority_markers_are_exact_lines_from_the_guest_probe() {
        let source = include_str!("../../../../../td-compositor/src/session.rs");
        for marker in [
            TD_TERMINAL_AUTHORITY_ARMED_MARKER,
            TD_TERMINAL_AUTHORITY_READY_MARKER,
            TD_TERMINAL_AUTHORITY_MARKER,
        ] {
            assert!(source.contains(&format!("\"{marker}\"")));
        }
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            b"\nTD-TERMINAL-AUTHORITY-OK-extra\n",
            b"unrelated",
        );
        assert!(!evidence.td_terminal_authority);
        latch_console_evidence(
            &mut evidence,
            b"\nTD-TERMINAL-AUTHORITY-OK\r\n",
            b"unrelated",
        );
        assert!(evidence.td_terminal_authority);
    }

    /// A volume key the compositor answered with no audio ends the boot at
    /// once rather than playing the tone at unity, and the step markers
    /// latch only as whole wayland lines.
    #[test]
    fn a_volume_key_with_no_audio_ends_the_input_boot() {
        let mut controller =
            PhysicalInputController::new(&TEST_ADMISSION, PathBuf::from("/nonexistent"));
        controller.phase = PhysicalInputPhase::Volume;
        controller.volume_pressed = 1;
        let mut evidence = ConsoleEvidence {
            td_volume_unavailable: true,
            ..ConsoleEvidence::default()
        };
        let error = controller.progress(&mut evidence).unwrap_err();
        assert!(error.contains(TD_VOLUME_UNAVAILABLE_MARKER), "{error}");

        let mut found = false;
        let marker = TD_VOLUME_STEPS_FROM_UNITY[0].as_bytes();
        let prefix = WAYLAND_CONSOLE_PREFIX.as_bytes();
        latch_prefixed_line_marker(
            &mut found,
            b"\nwayland: TD-VOLUME level=95 muted=nope\n",
            prefix,
            marker,
            true,
        );
        assert!(!found);
        latch_prefixed_line_marker(
            &mut found,
            b"\nwayland: TD-VOLUME level=95 muted=no\n",
            prefix,
            marker,
            true,
        );
        assert!(found);
    }

    /// The console wiring: a real wayland step line latches its own step and
    /// no other, an unprefixed one nothing, the unavailable line its flag, and
    /// a whole line off the grid the unexpected flag, which a torn or
    /// unended one does not set.
    #[test]
    fn the_console_latches_the_compositors_volume_lines() {
        let latch = |console: &[u8]| {
            let mut evidence = ConsoleEvidence::default();
            latch_console_evidence_from(&mut evidence, console, b"", true);
            evidence
        };
        let evidence = latch(b"boot\nwayland: TD-VOLUME level=90 muted=no\r\n");
        assert_eq!(evidence.td_volume_steps, [false, true, false, false]);
        assert!(!evidence.td_volume_unexpected && !evidence.td_volume_unavailable);
        let evidence = latch(b"boot\nTD-VOLUME level=90 muted=no\n");
        assert_eq!(
            evidence.td_volume_steps,
            [false; FIREFOX_AUDIO_VOLUME_STEPS]
        );
        let evidence = latch(b"boot\nwayland: TD-VOLUME unavailable\n");
        assert!(evidence.td_volume_unavailable);
        for wrong in [
            &b"boot\nwayland: TD-VOLUME level=97 muted=no\n"[..],
            b"boot\nwayland: TD-VOLUME level=80 muted=yes\n",
        ] {
            let evidence = latch(wrong);
            assert!(evidence.td_volume_unexpected, "{wrong:?}");
            assert_eq!(
                evidence.td_volume_steps,
                [false; FIREFOX_AUDIO_VOLUME_STEPS]
            );
        }
        for partial in [
            &b"boot\nwayland: TD-VOLUME level=9"[..],
            b"boot\nwayland: TD-VOLUME level=9[    1.0] usb 1-1\n",
            b"boot\nwayland: TD-VOLUME level=95 muted=no\n",
        ] {
            assert!(!latch(partial).td_volume_unexpected, "{partial:?}");
        }
    }

    /// A press the compositor never applies, or one that lands off the grid,
    /// ends the boot naming the volume step, not Firefox's input.
    #[test]
    fn a_volume_press_never_applied_is_named() {
        let mut controller =
            PhysicalInputController::new(&TEST_ADMISSION, PathBuf::from("/nonexistent"));
        controller.phase = PhysicalInputPhase::Volume;
        controller.volume_pressed = 2;
        controller.volume_until = Instant::now().checked_add(Duration::from_secs(60));
        let mut evidence = ConsoleEvidence::default();
        evidence.td_volume_steps[0] = true;
        assert!(controller.progress(&mut evidence).is_ok());
        controller.volume_until = Some(Instant::now());
        let error = controller.progress(&mut evidence).unwrap_err();
        assert!(error.contains("press 2 of 4"), "{error}");
        assert!(error.contains(TD_VOLUME_STEPS_FROM_UNITY[1]), "{error}");

        controller.volume_until = Instant::now().checked_add(Duration::from_secs(60));
        evidence.td_volume_unexpected = true;
        let error = controller.progress(&mut evidence).unwrap_err();
        assert!(error.contains("other than the steps from Unity"), "{error}");

        // A boot whose keys start at the kept level names its own steps.
        let mut controller =
            PhysicalInputController::new(&TEST_ADMISSION, PathBuf::from("/nonexistent"));
        controller.phase = PhysicalInputPhase::Volume;
        controller.volume_pressed = 2;
        controller.volume_until = Some(Instant::now());
        let mut evidence = ConsoleEvidence {
            volume_from: VolumeFrom::Kept,
            ..ConsoleEvidence::default()
        };
        evidence.td_volume_steps[0] = true;
        let error = controller.progress(&mut evidence).unwrap_err();
        assert!(error.contains(TD_VOLUME_STEPS_FROM_KEPT[1]), "{error}");

        // An off-grid line there says what td-audio was to keep.
        controller.volume_until = Instant::now().checked_add(Duration::from_secs(60));
        evidence.td_volume_unexpected = true;
        let error = controller.progress(&mut evidence).unwrap_err();
        assert!(error.contains("other than the steps from Kept"), "{error}");
        assert!(error.contains("/var/lib/td-audio/state"), "{error}");
    }

    /// A boot's evidence counts its volume steps from where its plan's
    /// physical input starts them, and from unity with no input at all.
    #[test]
    fn a_boot_plans_volume_start_reaches_its_evidence() {
        for (input, from) in [
            (None, VolumeFrom::Unity),
            (Some(VolumeFrom::Unity), VolumeFrom::Unity),
            (Some(VolumeFrom::Kept), VolumeFrom::Kept),
        ] {
            assert_eq!(ConsoleEvidence::for_input(input).volume_from, from);
        }
    }

    /// The audit boot follows the install boot's four presses on the same
    /// volume, and td-audio keeps the level they left: its keys step down
    /// from 80%, so its first line is 75%, which the unity steps call off
    /// the grid, and a step from unity is off its grid.
    #[test]
    fn a_boot_on_a_kept_level_latches_the_steps_below_it() {
        let latch = |from: VolumeFrom, console: &[u8]| {
            let mut evidence = ConsoleEvidence {
                volume_from: from,
                ..ConsoleEvidence::default()
            };
            latch_console_evidence_from(&mut evidence, console, b"", true);
            evidence
        };
        let line = b"boot\nwayland: TD-VOLUME level=75 muted=no\n";
        let kept = latch(VolumeFrom::Kept, line);
        assert_eq!(kept.td_volume_steps, [true, false, false, false]);
        assert!(!kept.td_volume_unexpected);
        let unity = latch(VolumeFrom::Unity, line);
        assert_eq!(unity.td_volume_steps, [false; FIREFOX_AUDIO_VOLUME_STEPS]);
        assert!(unity.td_volume_unexpected);
        let kept = latch(
            VolumeFrom::Kept,
            b"boot\nwayland: TD-VOLUME level=95 muted=no\n",
        );
        assert_eq!(kept.td_volume_steps, [false; FIREFOX_AUDIO_VOLUME_STEPS]);
        assert!(kept.td_volume_unexpected);
    }

    /// The steps, the keyed level and the press count are one grid: five
    /// points each, from unity, ending at the level the tone is judged at,
    /// and from there, the level td-audio keeps, for the boot that follows.
    #[test]
    fn the_volume_steps_end_at_the_keyed_level() {
        assert_eq!(VolumeFrom::default(), VolumeFrom::Unity);
        let keyed = 100 - 5 * FIREFOX_AUDIO_VOLUME_STEPS;
        for (from, start) in [(VolumeFrom::Unity, 100), (VolumeFrom::Kept, keyed)] {
            for (step, marker) in from.steps().iter().enumerate() {
                let level = start - 5 * (step + 1);
                assert_eq!(*marker, format!("{TD_VOLUME_LEVEL_PREFIX}{level} muted=no"));
            }
        }
        assert_eq!((FIREFOX_AUDIO_KEYED_LEVEL * 100.0).round(), keyed as f64);
    }

    /// A verified tone at unity fails the input boot: the volume keys did
    /// not reach the output. At the keyed level it passes.
    #[test]
    fn an_unkeyed_tone_fails_the_input_boot() {
        let at = |rms: f64| {
            FirefoxAudioCapture::Verified(FirefoxAudioEvidence {
                active_ms: 1_174,
                peak: 4_200,
                fitted_hz: 440.0,
                left_crossing_hz: 440.0,
                right_crossing_hz: 440.0,
                left_ac_rms: rms,
                right_ac_rms: rms,
                left_correlation: 0.999,
                right_correlation: 0.999,
                left_transient_windows: 0,
                right_transient_windows: 0,
                left_transient_runs: 0,
                right_transient_runs: 0,
            })
        };
        let keyed = FIREFOX_AUDIO_UNITY_AC_RMS * FIREFOX_AUDIO_KEYED_LEVEL.powi(3);
        assert!(firefox_audio_outcome(&TEST_ADMISSION, &at(keyed), true, "").is_ok());
        let error =
            firefox_audio_outcome(&TEST_ADMISSION, &at(FIREFOX_AUDIO_UNITY_AC_RMS), true, "")
                .unwrap_err();
        assert!(error.contains("80%"), "{error}");
        assert!(firefox_audio_outcome(&TEST_ADMISSION, &at(keyed), false, "").is_err());
    }

    /// The tone's level says which output level played: the keyed level's
    /// RMS passes, unity and a step either side do not.
    #[test]
    fn the_tone_plays_at_the_level_the_volume_keys_left() {
        let at = |level: f64| FIREFOX_AUDIO_UNITY_AC_RMS * level * level * level;
        assert!(firefox_audio_keyed_level(&TEST_ADMISSION, at(0.80), at(0.80)).is_ok());
        assert!(
            firefox_audio_keyed_level(&TEST_ADMISSION, at(0.80) * 1.05, at(0.80) * 0.95).is_ok()
        );
        for wrong in [1.0, 0.85, 0.75] {
            let error =
                firefox_audio_keyed_level(&TEST_ADMISSION, at(wrong), at(wrong)).unwrap_err();
            assert!(error.contains("80%"), "{error}");
        }
        assert!(
            firefox_audio_keyed_level(&TEST_ADMISSION, at(0.80), at(1.0)).is_err(),
            "each channel"
        );
        // The landing run's measured unity tone is the constant's.
        assert!((FIREFOX_AUDIO_UNITY_AC_RMS - 0.25 * 32_767.0 / 2_f64.sqrt()).abs() < 0.1);
    }

    #[test]
    fn staged_qmp_input_waits_for_each_guest_acknowledgement() {
        assert_eq!(qmp_absolute_pixel(960, QMP_OUTPUT_WIDTH).unwrap(), 24_576);
        assert_eq!(qmp_absolute_pixel(1_020, QMP_OUTPUT_WIDTH).unwrap(), 26_112);
        assert_eq!(qmp_absolute_pixel(400, QMP_OUTPUT_HEIGHT).unwrap(), 16_384);
        let firefox_tile_x = 652;
        let first_client_x = 960 - firefox_tile_x;
        let second_client_x = 1_020 - firefox_tile_x;
        assert_eq!(first_client_x, 308);
        assert_eq!(second_client_x, 368);
        assert!(!(360..=380).contains(&first_client_x));
        assert!((360..=380).contains(&second_client_x));
        let seq = AtomicU64::new(8_200);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("qmp.sock");
        let screenshot = dir.join("portal-file-chooser.ppm");
        let listener = UnixListener::bind(&path).unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let server_seen = Arc::clone(&seen);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"{\"QMP\":{\"version\":{}}}\r\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut commands = Vec::new();
            for _ in 0..43 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                commands.push(line.trim_end().to_string());
                server_seen.fetch_add(1, Ordering::SeqCst);
                if line.contains("\"execute\":\"screendump\"") {
                    fs::write(&screenshot, portal_test_ppm()).unwrap();
                }
                stream.write_all(b"{\"event\":\"IGNORED\"}\r\n").unwrap();
                stream.write_all(b"{\"return\": {}}\r\n").unwrap();
            }
            commands
        });

        // A guest input unit that gave up ends the boot at once, in any
        // phase, before any key is sent.
        let mut gave_up = PhysicalInputController::new(&TEST_ADMISSION, path.clone());
        gave_up.phase = PhysicalInputPhase::FirefoxPasteArm;
        // A retry this phase would key on is pending too: a check placed
        // after the keying would reach for the absent QMP socket instead.
        let mut failed = ConsoleEvidence {
            td_firefox_input_failed: true,
            td_firefox_clipboard_focus_retry_one: true,
            ..ConsoleEvidence::default()
        };
        let error = gave_up.progress(&mut failed).unwrap_err();
        assert!(error.contains(TD_FIREFOX_INPUT_FAILED_MARKER), "{error}");
        assert!(gave_up.qmp.is_none());

        let mut controller = PhysicalInputController::new(&TEST_ADMISSION, path);
        controller.phase = PhysicalInputPhase::Arm;
        let mut evidence = ConsoleEvidence::default();
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Arm);
        evidence.td_firefox_input_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Cursor);
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        evidence.td_application_cursor = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Focus);
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        evidence.td_firefox_input_focused = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Volume);
        assert_eq!(seen.load(Ordering::SeqCst), 5);
        // One volume-down press per applied step, nothing before it is.
        controller.progress(&mut evidence).unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 5);
        for step in 0..FIREFOX_AUDIO_VOLUME_STEPS {
            evidence.td_volume_steps[step] = true;
            controller.progress(&mut evidence).unwrap();
            controller.progress(&mut evidence).unwrap();
            let last = step + 1 == FIREFOX_AUDIO_VOLUME_STEPS;
            if last {
                assert_eq!(controller.phase, PhysicalInputPhase::Menu);
                assert_eq!(seen.load(Ordering::SeqCst), 11);
            } else {
                assert_eq!(controller.phase, PhysicalInputPhase::Volume);
                assert_eq!(seen.load(Ordering::SeqCst), 6 + step);
            }
        }
        evidence.td_firefox_input_menu = true;
        evidence.td_term_clipboard_focus = Some(7);
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Final);
        evidence.td_firefox_input = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::Final);
        evidence.td_term_clipboard_focus = Some(8);
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::TerminalPrepare);
        evidence.td_term_clipboard_target = Some(TerminalClipboardTarget { row: 0, column: 4 });
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::TerminalSelection);
        evidence.td_term_clipboard_selection = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::TerminalCopy);
        evidence.td_term_clipboard = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::TerminalCopy);
        evidence.td_firefox_clipboard_refocus_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxFocus);
        evidence.td_firefox_clipboard_window_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxFocus);
        evidence.td_firefox_clipboard_session_ready = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxPasteArm);
        evidence.td_firefox_clipboard_focus_retry_one = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxPasteArm);
        assert_eq!(controller.clipboard_focus_retries, 1);
        evidence.td_firefox_clipboard_focus_retry_two = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxPasteArm);
        assert_eq!(controller.clipboard_focus_retries, 2);
        evidence.td_firefox_clipboard_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxPaste);
        evidence.td_firefox_clipboard_retry = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxPaste);
        evidence.td_term_clipboard_sent = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxPasteRetried);
        evidence.td_firefox_clipboard = true;
        evidence.td_firefox_download_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxDownload);
        evidence.td_firefox_download = true;
        evidence.td_firefox_file_chooser_refocus_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(
            controller.phase,
            PhysicalInputPhase::FirefoxFileChooserFocus
        );
        evidence.td_firefox_file_chooser_armed = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(
            controller.phase,
            PhysicalInputPhase::FirefoxFileChooserInputFocus
        );
        evidence.td_firefox_file_chooser_focused = true;
        controller.progress(&mut evidence).unwrap();
        assert_eq!(controller.phase, PhysicalInputPhase::FirefoxFileChooserOpen);
        evidence.td_firefox_file_chooser_presented = Some(PortalPresentation {
            width: PORTAL_CLIENT_WIDTH,
            height: PORTAL_CLIENT_HEIGHT,
            checksum: {
                let ppm = portal_test_ppm();
                let (width, _, pixels) = parse_ppm(&ppm).unwrap();
                portal_client_checksum(pixels, width).unwrap()
            },
        });
        controller.progress(&mut evidence).unwrap();
        assert_eq!(
            controller.phase,
            PhysicalInputPhase::FirefoxFileChooserSelect
        );
        assert!(evidence.td_firefox_file_chooser_pixels);

        let commands = server.join().unwrap();
        assert_eq!(
            commands.first().unwrap(),
            r#"{"execute":"qmp_capabilities"}"#
        );
        assert!(commands
            .get(1)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":24576"));
        assert!(commands
            .get(2)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":26112"));
        assert!(commands
            .get(2)
            .unwrap()
            .contains("\"axis\":\"y\",\"value\":16384"));
        assert!(commands.get(3).unwrap().contains("\"button\":\"left\""));
        for index in 4..=7 {
            assert_eq!(
                commands.get(index).map(String::as_str),
                Some(concat!(
                    r#"{"execute":"input-send-event","arguments":{"events":["#,
                    r#"{"type":"key","data":{"down":true,"key":{"type":"qcode","data":"volumedown"}}},"#,
                    r#"{"type":"key","data":{"down":false,"key":{"type":"qcode","data":"volumedown"}}}"#,
                    "]}}"
                ))
            );
        }
        assert!(commands.get(8).unwrap().contains("\"data\":\"x\""));
        assert!(commands
            .get(9)
            .unwrap()
            .contains("\"button\":\"wheel-down\""));
        assert!(commands.get(10).unwrap().contains("\"button\":\"right\""));
        assert!(commands
            .get(11)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":8192"));
        assert!(commands.get(12).unwrap().contains("\"button\":\"left\""));
        assert!(commands.get(13).unwrap().contains("\"data\":\"l\""));
        assert!(commands.get(14).unwrap().contains("\"data\":\"shift\""));
        assert!(commands.get(14).unwrap().contains("\"data\":\"w\""));
        for (index, key) in [
            (15, "e"),
            (16, "l"),
            (17, "c"),
            (18, "o"),
            (19, "m"),
            (20, "e"),
        ] {
            assert!(commands
                .get(index)
                .unwrap()
                .contains(&format!("\"data\":\"{key}\"")));
        }
        assert!(commands
            .get(21)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":973"));
        assert!(commands
            .get(22)
            .unwrap()
            .contains("\"down\":true,\"button\":\"left\""));
        assert!(commands
            .get(23)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":2202"));
        assert!(commands
            .get(24)
            .unwrap()
            .contains("\"down\":false,\"button\":\"left\""));
        assert!(commands.get(25).unwrap().contains("\"data\":\"shift\""));
        assert!(commands.get(25).unwrap().contains("\"data\":\"c\""));
        assert!(commands
            .get(26)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":24576"));
        assert!(commands.get(27).unwrap().contains("\"button\":\"left\""));
        for index in 28..=30 {
            assert_eq!(
                commands.get(index).map(String::as_str),
                Some(concat!(
                    r#"{"execute":"input-send-event","arguments":{"events":["#,
                    r#"{"type":"key","data":{"down":true,"key":{"type":"qcode","data":"ctrl"}}},"#,
                    r#"{"type":"key","data":{"down":true,"key":{"type":"qcode","data":"l"}}},"#,
                    r#"{"type":"key","data":{"down":false,"key":{"type":"qcode","data":"l"}}},"#,
                    r#"{"type":"key","data":{"down":false,"key":{"type":"qcode","data":"ctrl"}}}"#,
                    "]}}"
                ))
            );
        }
        assert!(commands.get(31).unwrap().contains("\"data\":\"v\""));
        assert!(commands.get(32).unwrap().contains("\"data\":\"shift\""));
        assert!(commands.get(33).unwrap().contains("\"data\":\"v\""));
        assert!(commands.get(34).unwrap().contains("\"data\":\"shift\""));
        assert!(commands.get(35).unwrap().contains("\"data\":\"ret\""));
        assert!(commands.get(36).unwrap().contains("\"data\":\"shift\""));
        assert!(commands
            .get(37)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":24576"));
        assert!(commands
            .get(37)
            .unwrap()
            .contains("\"axis\":\"y\",\"value\":16384"));
        assert!(commands.get(38).unwrap().contains("\"button\":\"left\""));
        // The pointer leaves the chooser's rectangle before the command.
        assert!(commands
            .get(39)
            .unwrap()
            .contains("\"axis\":\"x\",\"value\":16359"));
        assert!(commands
            .get(39)
            .unwrap()
            .contains("\"axis\":\"y\",\"value\":32728"));
        assert_eq!(
            commands.get(40).map(String::as_str),
            Some(concat!(
                r#"{"execute":"input-send-event","arguments":{"events":["#,
                r#"{"type":"key","data":{"down":true,"key":{"type":"qcode","data":"ctrl"}}},"#,
                r#"{"type":"key","data":{"down":true,"key":{"type":"qcode","data":"o"}}},"#,
                r#"{"type":"key","data":{"down":false,"key":{"type":"qcode","data":"o"}}},"#,
                r#"{"type":"key","data":{"down":false,"key":{"type":"qcode","data":"ctrl"}}}"#,
                "]}}"
            ))
        );
        assert!(commands
            .get(41)
            .unwrap()
            .contains("\"execute\":\"screendump\""));
        assert!(commands
            .get(41)
            .unwrap()
            .contains("portal-file-chooser.ppm"));
        assert!(commands.get(42).unwrap().contains("\"data\":\"ret\""));
        let source = include_str!("qemu_boot.rs");
        assert!(
            source.contains("qmp.capture_portal_frame_until(&self.path, presentation, deadline)?;")
        );
        assert!(source.contains(concat!(
            "let selection_deadline = exchange_deadline()?;\n",
            "            qmp.file_chooser_select_until(selection_deadline)?;"
        )));
    }

    #[test]
    fn firefox_download_accepts_either_bounded_paste_path() {
        let mut evidence = ConsoleEvidence::default();
        evidence.td_firefox_clipboard = true;
        evidence.td_firefox_download_armed = true;
        assert!(download_is_armed(
            PhysicalInputPhase::FirefoxPaste,
            &evidence
        ));
        assert!(download_is_armed(
            PhysicalInputPhase::FirefoxPasteRetried,
            &evidence
        ));
        assert!(!download_is_armed(
            PhysicalInputPhase::FirefoxPasteArm,
            &evidence
        ));
    }

    #[test]
    fn clipboard_coordinates_bind_the_fixed_first_workspace() {
        assert_eq!(
            terminal_clipboard_coordinates(TerminalClipboardTarget { row: 0, column: 4 }).unwrap(),
            (973, 2_202, 2_212)
        );
        // 1280x800 less the 24-row bar: two 637-pixel tiles whose clients
        // start at (2, 46) and are 752 rows tall, which td-term's grid
        // divides into 47 rows of 79 columns.
        assert_eq!((TERMINAL_CONTENT_X, TERMINAL_CONTENT_Y), (2, 46));
        assert_eq!((TERMINAL_ROWS, TERMINAL_COLUMNS), (47, 79));
        assert_eq!(PORTAL_POINTER_PARK, (639, 799));
        let scene = include_str!("../../../../../td-compositor/src/scene.rs");
        assert!(scene.contains(&format!("const BORDER: usize = {TILE_GAP};")));
        assert!(scene.contains("pub(crate) const GAP: usize = BORDER;"));
        assert!(scene.contains(&format!(
            "pub(crate) const TITLE_HEIGHT: usize = {PORTAL_TITLE_HEIGHT};"
        )));
        assert!(scene.contains("let frame_width = width.saturating_mul(3) / 4;"));
        assert!(scene.contains("let frame_height = usable_height.saturating_mul(3) / 4;"));
        assert!(scene.contains("let frame_x = width.saturating_sub(frame_width) / 2;"));
        assert!(scene.contains(
            "let frame_y = BAR_HEIGHT.saturating_add(usable_height.saturating_sub(frame_height) / 2);"
        ));
        assert!(scene.contains(
            "y: frame_y.saturating_add(band_height),\n                width: frame_width,\n                height: frame_height.saturating_sub(band_height),"
        ));
        let bar = include_str!("../../../../../td-compositor/src/bar.rs");
        assert!(bar.contains(&format!(
            "pub const BAR_HEIGHT: usize = {PORTAL_BAR_HEIGHT};"
        )));
        assert_eq!(
            (PORTAL_CLIENT_X, PORTAL_CLIENT_Y),
            (160, 141),
            "the chooser's origin at 1280x800"
        );
        assert_eq!((PORTAL_CLIENT_WIDTH, PORTAL_CLIENT_HEIGHT), (960, 562));
        // The chooser's own default size is not this rectangle: the
        // compositor configures it after the first frame maps, and the portal
        // reports only a frame drawn at the size it last acknowledged.
        let dialog = include_str!("../../../../../td-portal/src/dialog.rs");
        assert!(dialog.contains(
            "if self.presented_once\n            || !self.placed\n            || self.dirty\n"
        ));
        // Pin the chooser samples to the role colors used by the toolkit.
        const CHROME_ARGB: u32 = 0xe1_dbcf;
        const PAPER_ARGB: u32 = 0xee_e8dc;
        const SELECTED_ARGB: u32 = 0xffc9_c1b2;
        let palette = include_str!("../../../../../td-draw/src/palette.rs");
        assert!(palette.contains(&format!("pub const CHROME: u32 = {CHROME_ARGB:#08x};")));
        assert!(palette.contains(&format!("pub const PAPER: u32 = {PAPER_ARGB:#08x};")));
        assert!(palette.contains(&format!(
            "pub const SELECTED_ROW: u32 = {SELECTED_ARGB:#010x};"
        )));
        let [_, gr, gg, gb] = CHROME_ARGB.to_be_bytes();
        assert_eq!(PORTAL_GROUND_RGB, [gr, gg, gb]);
        let [_, fr, fg, fb] = PAPER_ARGB.to_be_bytes();
        assert_eq!(PORTAL_FIELD_RGB, [fr, fg, fb]);
        let [_, sr, sg, sb] = SELECTED_ARGB.to_be_bytes();
        assert_eq!(PORTAL_SELECTED_RGB, [sr, sg, sb]);
        let firefox = include_str!("../../../../../td-jail/src/firefox.rs");
        assert!(firefox.contains("Focus Firefox for its native Open File command"));
        assert!(firefox.contains("focus.style.width = \"100%\";"));
        assert!(firefox.contains("focus.style.height = \"100%\";"));
        assert!(!firefox.contains("input.showPicker()"));
        assert!(!firefox.contains("input.style.width = \"200px\";"));
        let font = include_str!("../../../../../td-compositor/src/font_data.rs");
        assert!(font.contains(
            "UNIFONT_HEX: &str = \"72b54a86000000002000000001000000c1500000100000001000000008000000"
        ));
        let editor = include_str!("../../../../../td-sh/src/line.rs");
        assert!(editor.contains("// Ctrl-L: clear the screen and redraw on the top line."));
        assert!(editor.contains("let _ = write!(out, \"\\x1b[H\\x1b[2J\");"));
    }

    #[test]
    fn qmp_greeting_has_one_total_deadline_not_one_timeout_per_byte() {
        let seq = AtomicU64::new(8_250);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("qmp-drip.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for byte in b"{\"QMP\":{\"version\":{}}}\r\n" {
                if stream.write_all(&[*byte]).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let mut command = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if reader.read_line(&mut command).is_ok() {
                let _ = stream.write_all(b"{\"return\": {}}\r\n");
            }
        });

        let start = Instant::now();
        let deadline = qmp_deadline(Duration::from_millis(80)).unwrap();
        let error = match Qmp::connect_until(&path, deadline) {
            Ok(_) => panic!("a drip-fed greeting escaped the total deadline"),
            Err(error) => error,
        };
        assert!(error.contains("deadline expired"), "{error}");
        assert!(start.elapsed() < Duration::from_millis(400));
        server.join().unwrap();
    }

    #[test]
    fn application_cursor_evidence_requires_one_bounded_exact_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            b"\nwayland: TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=24 \
              height=32\r\n",
            b"unrelated",
        );
        assert!(evidence.td_application_cursor);
        for invalid in [
            "\nwayland: TD-APPLICATION-CURSOR-READY app-id=other width=24 height=32\n",
            "\nwayland: TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=0 height=32\n",
            "\nwayland: TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=257 height=32\n",
            "\nwayland: TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=24 height=32 \
             trailing\n",
            // Not the compositor's unit: td-svc copies only its lines behind its name.
            "\nTD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=24 height=32\n",
            "\nportal: TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=24 height=32\n",
        ] {
            let mut rejected = ConsoleEvidence::default();
            latch_console_evidence(&mut rejected, invalid.as_bytes(), b"unrelated");
            assert!(!rejected.td_application_cursor, "accepted {invalid:?}");
        }
    }

    #[test]
    fn firefox_input_wire_constants_match_the_standalone_producers() {
        const DOWNLOAD: &[u8] = b"TD-FIREFOX-DOWNLOAD-V1\n";
        let firefox = include_str!("../../../../../td-jail/src/firefox.rs");
        for marker in [
            TD_FIREFOX_INPUT_ARMED_MARKER,
            TD_FIREFOX_INPUT_FOCUSED_MARKER,
            TD_FIREFOX_INPUT_MENU_MARKER,
            TD_FIREFOX_INPUT_MARKER,
            TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER,
            TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER,
            TD_FIREFOX_CLIPBOARD_MARKER,
        ] {
            assert!(
                firefox.contains(&format!("=> \"{marker}\"")),
                "td-jail omitted {marker}"
            );
        }
        for marker in [
            TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER,
            TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER,
            TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER,
            TD_FIREFOX_FILE_CHOOSER_MARKER,
        ] {
            assert!(
                firefox.contains(&format!("\"{marker}\"")),
                "td-jail omitted {marker}"
            );
        }
        assert!(firefox.contains(&format!(
            "const INPUT_CLIPBOARD_PUBLIC_ARMED: &str = \"{TD_FIREFOX_CLIPBOARD_ARMED_MARKER}\";"
        )));
        assert!(firefox.contains(&format!(
            "const INPUT_CLIPBOARD_SESSION_READY: &str = \"{TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER}\";"
        )));
        for retry in [
            TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER,
            TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER,
        ] {
            assert!(
                firefox.contains(&format!("(\"{retry}\", ")),
                "td-jail omitted {retry}"
            );
        }
        assert!(firefox.contains(&format!(
            "const INPUT_CLIPBOARD_PUBLIC_RETRY: &str = \"{TD_FIREFOX_CLIPBOARD_RETRY_MARKER}\";"
        )));
        assert!(firefox.contains(&format!(
            "const INPUT_DOWNLOAD_PUBLIC_ARMED: &str = \"{TD_FIREFOX_DOWNLOAD_ARMED_MARKER}\";"
        )));
        assert!(firefox.contains("let account = crate::primary_account::load()?;"));
        assert!(firefox.contains("&account.persistent_home().join(\"Downloads\")"));
        assert!(firefox.contains("DOWNLOAD_NAME: &str = \"td-firefox-download.txt\""));
        assert!(firefox.contains("const expected = \"https://localhost:8443/download.txt\";"));
        assert!(firefox.contains("DOWNLOAD_BYTES: &[u8] = b\"TD-FIREFOX-DOWNLOAD-V1\\n\""));
        assert!(firefox.contains("\"TD-FIREFOX-DOWNLOAD-OK bytes={}\""));
        assert_eq!(
            TD_FIREFOX_DOWNLOAD_MARKER,
            format!("TD-FIREFOX-DOWNLOAD-OK bytes={}", DOWNLOAD.len())
        );
        assert_eq!(
            TD_FIREFOX_FILE_CHOOSER_MARKER,
            format!("TD-FIREFOX-FILE-CHOOSER-OK bytes={}", DOWNLOAD.len())
        );
        assert!(firefox.contains("file:///home/td/Downloads/td-firefox-download.txt"));
        assert!(firefox.contains("document.contentType === \"text/plain\""));
        assert!(firefox.contains("document.body.textContent"));
        assert!(firefox.contains(&format!("    \"{TD_FIREFOX_SOAK_MARKER}\";")));
        assert!(firefox.contains("\"https://localhost:8443/content-alt.html\""));
        assert!(firefox.contains("const SOAK_DURATION: Duration = Duration::from_secs(300);"));
        assert!(firefox.contains("const SOAK_INTERVAL: Duration = Duration::from_secs(10);"));
        assert!(firefox.contains("const SOAK_NAVIGATIONS: u8 = 31;"));
        let portal = include_str!("../../../../../td-portal/src/main.rs");
        let presented = TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX
            .strip_prefix("portal: ")
            .unwrap();
        assert!(portal.contains(presented));
        assert!(portal.contains(TD_PORTAL_FILE_CHOOSER_COMPLETED_MARKER));
        let system = include_str!("../../../recipes/system-x86-64.rs");
        assert!(system.contains(TD_PORTAL_FILE_CHOOSER_COMPLETED_MARKER));
        assert!(
            system.contains("const FIREFOX_DOWNLOAD_FIXTURE: &str = \"TD-FIREFOX-DOWNLOAD-V1\";")
        );
        assert!(system.contains("https://localhost:8443/content.html"));
        assert!(system.contains("$origin/content-alt.html"));
        assert!(system.contains("<a id=td-download href=download.txt "));
        assert!(system.contains("download=td-firefox-download.txt>Download</a>"));
        let terminal = include_str!("../../../../../td-term/src/app.rs");
        assert!(terminal.contains("TD-TERM-CLIPBOARD-TARGET-READY"));
        assert!(terminal.contains("TD-TERM-CLIPBOARD-FOCUS-READY"));
        assert!(terminal.contains("\"TD-TERM-CLIPBOARD-SELECTION-READY bytes={}\\n\""));
        assert!(terminal.contains("\"TD-TERM-CLIPBOARD-READY bytes={length}\\n\""));
        assert!(terminal.contains("const CLIPBOARD_PROOF_BYTES: &[u8; 7] = b\"Welcome\";"));
        assert!(terminal.contains("clipboard_sent_marker(self.proof.enabled, &text)"));
        assert!(terminal.contains("clipboard_proof_enabled(Path::new(PROC_CMDLINE))"));
        let scene = include_str!("../../../../../td-compositor/src/scene.rs");
        assert!(scene.contains(&format!(
            "const MAX_CURSOR_DIMENSION: usize = {};",
            td_recipe::shared::FIREFOX_CURSOR_MAX_DIMENSION
        )));
    }

    #[test]
    fn drive_arg_doubles_only_the_image_path_commas() {
        // A repo/scratch path containing a literal comma must not break -drive's
        // key=value parse: qemu wants such commas doubled. Only the PATH's commas are
        // doubled; the fixed option-separator commas in the prefix stay single.
        let arg = drive_arg(Path::new("/sc,ratch/erofs,probe.img"), true);
        let s = arg.to_string_lossy();
        assert_eq!(
            s, "if=none,format=raw,id=disk0,readonly=on,file=/sc,,ratch/erofs,,probe.img",
            "path commas not doubled (or prefix separators mangled): {s}"
        );
    }

    #[test]
    fn persistent_drive_arg_allows_guest_writes() {
        let arg = drive_arg(Path::new("/scratch/system.btrfs"), false);
        let s = arg.to_string_lossy();
        assert_eq!(s, "if=none,format=raw,id=disk0,file=/scratch/system.btrfs");
        assert!(!s.contains("readonly"));
    }

    #[test]
    fn deployment_manifest_verifies_payloads_and_rejects_tampering() {
        let seq = AtomicU64::new(2000);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        for (name, bytes) in [
            ("bzImage", b"kernel".as_slice()),
            ("initramfs.cpio", b"initramfs".as_slice()),
            ("root.erofs", b"root".as_slice()),
        ] {
            fs::write(dir.join(name), bytes).unwrap();
        }
        let mut manifest = String::from("td-deployment-v1\n");
        for name in ["bzImage", "initramfs.cpio", "root.erofs"] {
            let digest = crate::sha256::sha256_file(&dir.join(name)).unwrap();
            manifest.push_str(&format!("{digest}  {name}\n"));
        }
        fs::write(dir.join("manifest"), manifest).unwrap();

        let (kernel, initramfs, root) = verify_deployment(&dir).unwrap();
        assert_eq!(kernel, dir.join("bzImage"));
        assert_eq!(initramfs, dir.join("initramfs.cpio"));
        assert_eq!(root, dir.join("root.erofs"));

        fs::write(dir.join("root.erofs"), b"tampered").unwrap();
        let error = verify_deployment(&dir).unwrap_err();
        assert!(error.contains("hash mismatch for root.erofs"), "{error}");
    }

    #[test]
    fn candidate_changes_identity_and_remains_manifest_valid() {
        let seq = AtomicU64::new(2050);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let deployment = dir.join("deployment");
        fs::create_dir(&deployment).unwrap();
        for (name, bytes) in [
            ("bzImage", b"kernel".as_slice()),
            ("initramfs.cpio", b"070701initramfs".as_slice()),
            ("root.erofs", b"root".as_slice()),
        ] {
            fs::write(deployment.join(name), bytes).unwrap();
        }
        let mut manifest = String::from("td-deployment-v1\n");
        for name in ["bzImage", "initramfs.cpio", "root.erofs"] {
            let digest = crate::sha256::sha256_file(&deployment.join(name)).unwrap();
            manifest.push_str(&format!("{digest}  {name}\n"));
        }
        fs::write(deployment.join("manifest"), &manifest).unwrap();
        let initial_id = crate::sha256::sha256_file(&deployment.join("manifest")).unwrap();

        let candidate = dir.join("incoming/candidate");
        let candidate_id = create_bootable_candidate(&deployment, &candidate).unwrap();
        assert_ne!(candidate_id, initial_id);
        assert_eq!(
            crate::sha256::sha256_file(&candidate.join("manifest")).unwrap(),
            candidate_id
        );
        verify_deployment(&candidate).unwrap();
        assert!(fs::read(candidate.join("initramfs.cpio"))
            .unwrap()
            .ends_with(&[0u8; 4]));

        // Recreating the fixture names the same deployment: `run_system`
        // requires the id unchanged across its volumes.
        let again = dir.join("incoming/again");
        assert_eq!(
            create_bootable_candidate(&deployment, &again).unwrap(),
            candidate_id
        );
        assert!(!candidate.join("manifest.sig").exists());
    }

    /// The idle channel is oracle scaffolding and must never reach an artifact
    /// handed to strangers.
    #[test]
    fn only_a_fixture_volume_carries_the_idle_channel() {
        let seq = AtomicU64::new(9310);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let deployment = dir.join("deployment");
        fs::create_dir(&deployment).unwrap();
        for name in ["bzImage", "initramfs.cpio", "root.erofs", "manifest"] {
            fs::write(deployment.join(name), name.as_bytes()).unwrap();
        }
        let id = "b".repeat(64);
        let published = dir.join("published");
        populate_persistent_seed(&deployment, &published, &id, VolumePurpose::Published).unwrap();
        assert!(
            !published
                .join(td_recipe::shared::DEPLOY_IDLE_CHANNEL)
                .exists(),
            "a published volume shipped the oracle's idle channel"
        );
    }

    #[test]
    fn the_staged_deployment_is_the_source_and_carries_no_key() {
        let seq = AtomicU64::new(2060);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let deployment = dir.join("deployment");
        fs::create_dir(&deployment).unwrap();
        for (name, bytes) in [
            ("bzImage", b"kernel".as_slice()),
            ("initramfs.cpio", b"initramfs".as_slice()),
            ("root.erofs", b"root".as_slice()),
        ] {
            fs::write(deployment.join(name), bytes).unwrap();
        }
        let mut manifest = String::from("td-deployment-v1\n");
        for name in ["bzImage", "initramfs.cpio", "root.erofs"] {
            let digest = crate::sha256::sha256_file(&deployment.join(name)).unwrap();
            manifest.push_str(&format!("{digest}  {name}\n"));
        }
        fs::write(deployment.join("manifest"), &manifest).unwrap();
        let id = crate::sha256::sha256_file(&deployment.join("manifest")).unwrap();

        let seed = dir.join("seed");
        populate_persistent_seed(&deployment, &seed, &id, VolumePurpose::Fixture).unwrap();

        // The SEED deployment is the source's bytes, and nothing beside them:
        // no signature in the deployment and no key on the volume.
        let installed = seed.join(td_boot_protocol::DEPLOYMENTS_DIR).join(&id);
        assert_eq!(
            fs::read(installed.join("manifest")).unwrap(),
            fs::read(deployment.join("manifest")).unwrap()
        );
        assert!(!installed.join("manifest.sig").exists());
        assert!(!seed.join("td/trusted.pub").exists());

        // The IDLE channel, checked HERE because the only thing that reads it
        // boots a VM, and no gate does. Removing
        // the two lines that stage it left every check green while the oracle's
        // idle pass got a MISSING channel — which `update` calls a fault, so the
        // pass that proves an up-to-date machine is quiet would have failed as
        // loudly as a broken one. All three properties are the fixture: a
        // directory (a file gives ENOTDIR), empty (a candidate makes the pass
        // install something and print an id), and 0755 as `td-install` leaves
        // the real one.
        let idle = seed.join(td_recipe::shared::DEPLOY_IDLE_CHANNEL);
        let staged =
            fs::metadata(&idle).unwrap_or_else(|e| panic!("the idle channel must be staged: {e}"));
        assert!(staged.is_dir(), "the idle channel must be a directory");
        assert_eq!(
            fs::read_dir(&idle).unwrap().count(),
            0,
            "an idle channel with anything in it is not idle"
        );
        assert_eq!(
            staged.permissions().mode() & 0o777,
            0o755,
            "the idle channel must be staged 0755, as td-install leaves the real one"
        );
    }

    /// The appendix's members, and that its parents are DIRECTORIES.
    ///
    /// The marker path is spelled as a LITERAL here rather than as the
    /// constant. Comparing the constant to itself passes however wrong the
    /// constant is, and a wrong path at boot is `filp_open` failing and
    /// returning 0 with no diagnostic. The type bits are asserted for the same
    /// class of reason: parents emitted as empty FILES give ENOTDIR and the
    /// same silent absence.
    #[test]
    fn the_appendix_places_its_member_under_real_parent_directories() {
        let seq = AtomicU64::new(2070);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        const BASE: &[u8] = b"070701selector";
        const BASE_LEN: usize = BASE.len();
        let initramfs = dir.join("selector-initramfs.cpio");
        fs::write(&initramfs, BASE).unwrap();
        // 0444, as `fs::copy` from a store output leaves it: `copy_canonical`
        // fixes a non-executable store file at that mode, so an append onto the
        // copy is EACCES. A writable 0644 fixture — which `fs::write` gives —
        // passes whatever the code does about permissions, and did.
        fs::set_permissions(&initramfs, fs::Permissions::from_mode(0o444)).unwrap();

        let archive = selector_identity_archive(&TEST_ADMISSION, SelectorRole::Live).unwrap();
        append_selector_archive(&TEST_ADMISSION, &initramfs, &archive).unwrap();
        let bytes = fs::read(&initramfs).unwrap();

        let members = appendix_members(&bytes, BASE_LEN);
        let names: Vec<&str> = members.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec!["etc", "etc/td", "etc/td/live-media"],
            "the literal path td-boot will open, and every parent of it"
        );

        const S_IFMT: u32 = 0o170000;
        const S_IFDIR: u32 = 0o040000;
        const S_IFREG: u32 = 0o100000;
        for (name, mode, _) in &members {
            let expected = if name.starts_with("etc/td/") {
                S_IFREG
            } else {
                S_IFDIR
            };
            assert_eq!(
                mode & S_IFMT,
                expected,
                "{name} has the wrong type bits — a parent that is not a directory \
                 gives ENOTDIR and the kernel skips the file in silence"
            );
        }
    }

    /// A live selector carries the exact marker td-boot requires and no volume
    /// identity, which td-boot refuses in one (td-install/MEDIA.md "Live
    /// boot"); an installed one carries the identity and no marker.
    #[test]
    fn only_a_live_selector_carries_the_live_marker() {
        let seq = AtomicU64::new(2071);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        const BASE: &[u8] = b"070701selector";
        let identity = RunVolume::generate().unwrap();
        for (role, wanted) in [
            (
                SelectorRole::Live,
                vec!["etc", "etc/td", "etc/td/live-media"],
            ),
            (
                SelectorRole::Installed(identity.uuid()),
                vec!["etc", "etc/td", "etc/td/volume-uuid"],
            ),
        ] {
            let initramfs = dir.join("selector.cpio");
            fs::write(&initramfs, BASE).unwrap();
            let archive = selector_identity_archive(&TEST_ADMISSION, role).unwrap();
            append_selector_archive(&TEST_ADMISSION, &initramfs, &archive).unwrap();
            let members = appendix_members(&fs::read(&initramfs).unwrap(), BASE.len());
            let names: Vec<&str> = members.iter().map(|(n, _, _)| n.as_str()).collect();
            assert_eq!(names, wanted);
            if let Some((_, _, marker)) = members.iter().find(|(n, _, _)| n == "etc/td/live-media")
            {
                assert_eq!(marker.as_slice(), td_boot_protocol::LIVE_MEDIA_MARKER);
            }
            fs::remove_file(&initramfs).unwrap();
        }
        assert_eq!(
            td_boot_protocol::LIVE_MEDIA_MARKER_PATH,
            "etc/td/live-media"
        );
    }

    /// The WIRING, which none of the other tests reach: that what
    /// `provision_selector` hands back is a different file from the store
    /// output, carries the run's volume identity, and leaves the original
    /// alone.
    ///
    /// A review mutated four ways of losing this — returning the source instead
    /// of the copy, dropping the append in either caller, and booting the
    /// unprovisioned selector — and all four survived the whole suite. Three
    /// are now type errors (`VerifiedSelector`'s path is private, and both
    /// exits use the appending helper); this covers the fourth, which is a
    /// body a compiler cannot object to.
    #[test]
    fn provisioning_returns_a_bound_copy_and_leaves_the_store_output_alone() {
        let seq = AtomicU64::new(2080);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        const BASE: &[u8] = b"070701selector";
        const BASE_LEN: usize = BASE.len();

        // A stand-in store output: 0444, as `copy_canonical` leaves a
        // non-executable file.
        let store = dir.join("store-selector-initramfs.cpio");
        fs::write(&store, BASE).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o444)).unwrap();

        let out = dir.join("images");
        fs::create_dir(&out).unwrap();
        let identity = RunVolume::generate().unwrap();
        let booted = provision_selector(
            &TEST_ADMISSION,
            &VerifiedSelector(store.clone()),
            &out,
            &identity,
        )
        .unwrap();

        assert_ne!(
            booted, store,
            "the bootable path must not be the store output"
        );
        assert!(
            booted.starts_with(&out),
            "the copy belongs in the destination dir"
        );

        // The store output is untouched, bytes and mode: the append widens the
        // COPY, and a chmod of the original would break the store's invariant.
        assert_eq!(fs::read(&store).unwrap(), BASE);
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o444,
            "the store output's mode must survive provisioning"
        );

        // The copy is widened by exactly the owner-write bit, not flattened to
        // a literal: 0444 becomes 0644, and nothing gains group or world write.
        // Pinned because a mode wide enough to append is also a mode wide
        // enough to be rewritten by anything sharing the directory.
        assert_eq!(
            fs::metadata(&booted).unwrap().permissions().mode() & 0o777,
            0o644,
            "the provisioned copy takes owner-write and nothing else"
        );

        // And what boots really does carry this run's volume identity.
        let bytes = fs::read(&booted).unwrap();
        assert!(
            bytes.starts_with(BASE),
            "the base archive must still be first"
        );
        let members = appendix_members(&bytes, BASE_LEN);
        let names: Vec<&str> = members.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["etc", "etc/td", "etc/td/volume-uuid"]);
        let (_, _, uuid) = members
            .iter()
            .find(|(n, _, _)| n == "etc/td/volume-uuid")
            .unwrap();
        assert_eq!(uuid, format!("{}\n", identity.uuid()).as_bytes());

        let bound_bytes = bytes;
        let template = out.join("selector.cpio");
        stage_stock_selector_template(&VerifiedSelector(store.clone()), &template).unwrap();
        assert_eq!(fs::read(&booted).unwrap(), bound_bytes);
        // The template is the stock bytes, with nothing appended: the live
        // installer appends the volume identity.
        assert_eq!(fs::read(&template).unwrap(), BASE);
        assert_eq!(fs::read(&store).unwrap(), BASE);
    }

    #[test]
    fn refusing_selector_storage_preserves_the_existing_boot_image() {
        let root = release_delivery::fixture_temp::TempDir::new("selector-storage").unwrap();
        let source = root.path().join("original.cpio");
        let boot = root.path().join("selector-initramfs-live.cpio");
        fs::write(&source, b"base").unwrap();
        fs::write(&boot, b"previous boot image").unwrap();
        let selector = VerifiedSelector(source);
        for attempts in 0..2 {
            assert_eq!(
                provision_live_selector(&Alloc::new(attempts), &selector, root.path()),
                Err(String::new())
            );
            assert_eq!(fs::read(&boot).unwrap(), b"previous boot image");
        }
        assert_eq!(
            provision_live_selector(&Alloc::new(2), &selector, root.path()).unwrap(),
            boot
        );
        assert!(fs::read(boot).unwrap().starts_with(b"base070701"));
    }

    #[test]
    fn path_parents_are_every_proper_prefix_shallowest_first() {
        assert!(path_parents("etc/td/volume-uuid").eq(["etc", "etc/td"]));
        assert!(path_parents("top").next().is_none());
    }

    /// `(name, mode, data)` for each member of the appendix, walked from the
    /// offset alignment REQUIRES it to start at — computed, never searched
    /// for, since a search finds the appendix wherever it landed and so cannot
    /// fail on a misalignment. The fixture base opens with `070701` to make
    /// that concrete.
    fn appendix_members(bytes: &[u8], base_len: usize) -> Vec<(String, u32, Vec<u8>)> {
        let mut at = base_len.next_multiple_of(4);
        assert_eq!(
            &bytes[at..at + 6],
            b"070701",
            "the appendix must start at {at}, the first 4-aligned offset past the \
             {base_len}-byte base — the kernel reports nothing if it does not"
        );
        for (offset, byte) in bytes.iter().enumerate().take(at).skip(base_len) {
            assert_eq!(*byte, 0, "padding at {offset} must be NUL");
        }

        let mut members = Vec::new();
        loop {
            assert_eq!(at % 4, 0, "header at {at} is not 4-aligned");
            assert_eq!(&bytes[at..at + 6], b"070701", "magic at {at}");
            let field = |i: usize| {
                let s = at + 6 + i * 8;
                u32::from_str_radix(std::str::from_utf8(&bytes[s..s + 8]).unwrap(), 16).unwrap()
            };
            let (mode, filesize, namesize) = (field(1), field(6) as usize, field(11) as usize);
            let name =
                String::from_utf8(bytes[at + 110..at + 110 + namesize - 1].to_vec()).unwrap();
            let data = (at + 110 + namesize).next_multiple_of(4);
            at = (data + filesize).next_multiple_of(4);
            if name == "TRAILER!!!" {
                assert_eq!(at, bytes.len(), "the walk must consume the archive exactly");
                return members;
            }
            members.push((name, mode, bytes[data..data + filesize].to_vec()));
            assert!(members.len() < 16, "walked off the end without a trailer");
        }
    }

    #[test]
    fn selector_manifest_verifies_payload_and_rejects_tampering() {
        let seq = AtomicU64::new(2100);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let name = "selector-initramfs.cpio";
        fs::write(dir.join(name), b"selector").unwrap();
        let digest = crate::sha256::sha256_file(&dir.join(name)).unwrap();
        fs::write(
            dir.join("manifest"),
            format!("td-deployment-v1\n{digest}  {name}\n"),
        )
        .unwrap();
        assert_eq!(verify_selector(&dir).unwrap().0, dir.join(name));

        fs::write(dir.join(name), b"tampered").unwrap();
        let error = verify_selector(&dir).unwrap_err();
        assert!(error.contains("selector hash mismatch"), "{error}");
    }

    #[test]
    fn persistent_seed_uses_the_td_boot_layout_contract() {
        let seq = AtomicU64::new(2200);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let deployment = dir.join("deployment");
        fs::create_dir(&deployment).unwrap();
        for name in ["bzImage", "initramfs.cpio", "root.erofs", "manifest"] {
            fs::write(deployment.join(name), name.as_bytes()).unwrap();
        }
        let id = "a".repeat(64);
        let seed = dir.join("seed");
        populate_persistent_seed(&deployment, &seed, &id, VolumePurpose::Fixture).unwrap();

        let installed = seed.join(td_boot_protocol::DEPLOYMENTS_DIR).join(&id);
        assert_eq!(fs::read(installed.join("manifest")).unwrap(), b"manifest");
        for slot in ["current", "previous"] {
            assert_eq!(
                fs::read_link(seed.join(td_boot_protocol::BOOT_DIR).join(slot)).unwrap(),
                PathBuf::from(format!("{}{id}", td_boot_protocol::SELECTOR_PREFIX))
            );
        }
        assert!(seed.join("@var").is_dir());
    }

    #[test]
    fn root_refusal_key_is_a_root_only_disposable_volume_fixture() {
        let seq = AtomicU64::new(2250);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let seed = dir.join("seed");
        fs::create_dir(&seed).unwrap();

        stage_root_ssh_refusal_fixture(&seed).unwrap();

        let private = seed.join(ROOT_SSH_REFUSAL_PRIVATE_KEY_PATH);
        let authorized = seed.join(ROOT_SSH_REFUSAL_AUTHORIZED_KEYS_PATH);
        assert_eq!(
            fs::read_to_string(&private).unwrap(),
            ROOT_SSH_REFUSAL_PRIVATE_KEY
        );
        assert_eq!(
            fs::read_to_string(&authorized).unwrap(),
            ROOT_SSH_REFUSAL_AUTHORIZATION
        );
        assert!(ROOT_SSH_REFUSAL_AUTHORIZATION.starts_with("restrict,from=\"127.0.0.1\" "));
        for path in [&private, &authorized] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            fs::metadata(authorized.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    fn b64_decode(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0u32);
        for c in text
            .bytes()
            .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        {
            let v = B64.iter().position(|b| *b == c).unwrap() as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }

    fn b64_encode_unpadded(bytes: &[u8]) -> String {
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out
    }

    /// One SSH wire `string`, advancing `at` past it.
    fn wire_string<'a>(bytes: &'a [u8], at: &mut usize) -> &'a [u8] {
        let len = u32::from_be_bytes(bytes[*at..*at + 4].try_into().unwrap()) as usize;
        let value = &bytes[*at + 4..*at + 4 + len];
        *at += 4 + len;
        value
    }

    /// The refusal fixture's halves are one key, and the fingerprint boot health
    /// requires the client to offer is that key's: without this, a private key
    /// that no longer matched the seeded authorization would still be offered
    /// and refused, and `TD-ROOT-SSH-REFUSED` would prove nothing about root.
    #[test]
    fn the_root_refusal_fixture_halves_pair_and_carry_the_pinned_fingerprint() {
        let mut words = ROOT_SSH_REFUSAL_AUTHORIZATION.split_whitespace();
        assert_eq!(words.next(), Some("restrict,from=\"127.0.0.1\""));
        assert_eq!(words.next(), Some("ssh-ed25519"));
        let authorized_blob = b64_decode(words.next().unwrap());
        let comment = words.next().unwrap();
        assert_eq!(words.next(), None);

        let body: String = ROOT_SSH_REFUSAL_PRIVATE_KEY
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let key = b64_decode(&body);
        let magic = b"openssh-key-v1\0";
        assert_eq!(&key[..magic.len()], magic);
        let mut at = magic.len();
        assert_eq!(wire_string(&key, &mut at), b"none", "cipher");
        assert_eq!(wire_string(&key, &mut at), b"none", "kdf");
        assert_eq!(wire_string(&key, &mut at), b"", "kdf options");
        assert_eq!(&key[at..at + 4], &1u32.to_be_bytes(), "one key");
        at += 4;
        assert_eq!(wire_string(&key, &mut at), &authorized_blob[..]);
        let private = wire_string(&key, &mut at);
        let mut p = 8; // the two check words
        assert_eq!(&private[..4], &private[4..8], "check words");
        assert_eq!(wire_string(private, &mut p), b"ssh-ed25519");
        let public = wire_string(private, &mut p).to_vec();
        let secret = wire_string(private, &mut p);
        assert_eq!(wire_string(private, &mut p), comment.as_bytes());
        // OpenSSH stores the 32-byte seed followed by the public half; the
        // seed-to-public derivation is OpenSSH's own, checked when the key
        // was made.
        assert_eq!(secret.len(), 64);
        assert_eq!(&secret[32..], &public[..]);
        let mut at = 0;
        assert_eq!(wire_string(&authorized_blob, &mut at), b"ssh-ed25519");
        assert_eq!(wire_string(&authorized_blob, &mut at), &public[..]);

        let mut digest = td_engine::sha256::Sha256::new();
        digest.update(&authorized_blob);
        assert_eq!(
            format!("SHA256:{}", b64_encode_unpadded(&digest.finalize())),
            td_recipe::shared::ROOT_SSH_REFUSAL_KEY_FINGERPRINT
        );
    }

    #[test]
    fn seccomp_probe_is_injected_only_into_the_disposable_var_fixture() {
        let seq = AtomicU64::new(2300);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let source = dir.join("probe");
        fs::write(&source, b"target-probe").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        let seed = dir.join("seed");
        fs::create_dir(&seed).unwrap();
        let td_test = seed.join("@var/lib/td-test");
        fs::create_dir_all(&td_test).unwrap();
        fs::set_permissions(&seed.join("@var/lib"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&td_test, fs::Permissions::from_mode(0o700)).unwrap();

        stage_td_jail_seccomp_probe(&seed, &source).unwrap();
        let target = seed.join(TD_JAIL_SECCOMP_PROBE_PATH);
        assert_eq!(fs::read(&target).unwrap(), b"target-probe");
        assert_eq!(
            fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        for directory in [seed.join("@var/lib"), td_test] {
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
    }

    #[test]
    fn persistent_fixture_capacity_accounts_for_the_injected_probe() {
        assert!(
            PERSISTENT_VOLUME_BYTES >= td_boot_protocol::MIN_VOLUME_BYTES,
            "the QEMU volume must still satisfy target-side admission"
        );
        assert_eq!(
            PERSISTENT_VOLUME_BYTES,
            td_engine::target_profile::DEPLOYMENT_DEBUG_CEILING_BYTES
                * PERSISTENT_DEPLOYMENT_COPIES
                + PERSISTENT_NON_DEBUG_BYTES
                + PERSISTENT_VOLUME_HEADROOM
                + APPLICATION_CACHE_BYTES,
            "transactional fixtures must fit three ceiling-sized debug trees plus non-debug \
             payloads and the applications' caches"
        );
        let seq = AtomicU64::new(2400);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let deployment = dir.join("deployment");
        fs::create_dir(&deployment).unwrap();
        for (name, bytes) in [
            ("manifest", 1usize),
            ("bzImage", 2),
            ("initramfs.cpio", 3),
            ("root.erofs", 4),
        ] {
            fs::write(deployment.join(name), vec![0; bytes]).unwrap();
        }
        let probe = dir.join("probe");
        fs::write(&probe, vec![0; 7]).unwrap();

        assert_eq!(
            persistent_fixture_payload_bytes(&deployment, 3, Some(&probe)).unwrap(),
            37
        );
        assert_eq!(
            persistent_fixture_payload_bytes(&deployment, 3, None).unwrap(),
            30
        );
    }

    #[test]
    fn erofs_marker_is_distinct_from_the_userland_marker() {
        // Both boot modes must key on different lines: the plain check kills qemu on
        // MARKER (printed first), the erofs check waits for EROFS_MARKER (printed only
        // after a successful read-only mount). Identical strings would let a diskless
        // boot satisfy the erofs check.
        assert!(!MARKER.is_empty() && !EROFS_MARKER.is_empty());
        assert_ne!(MARKER, EROFS_MARKER);
        // drain_console keys on the passed marker, so EROFS_MARKER must be matchable
        // the same substring way the userland marker is.
        assert!(contains(
            b"...booted... TD-EROFS-RO-OK ...done",
            EROFS_MARKER.as_bytes()
        ));
        assert!(!contains(
            b"only TD-USERLAND-OK here",
            EROFS_MARKER.as_bytes()
        ));
    }

    /// Every marker the console scanner latches, enumerated once so a new one is added in a
    /// single place. `evidence_marker_max_len` deliberately does NOT check itself against
    /// this: its result is dominated by the record allowance in each line marker's
    /// window, so a "no marker exceeds the max" assertion cannot fail and would only look like
    /// a guard. The rescan window is covered behaviourally instead, by the split tests below.
    /// The terminal remains the first-client marker; the jailed demo's stdout
    /// is `/dev/null`. Rebinding this alias makes a boot run to its timeout
    /// with no cause on the console.
    #[test]
    fn the_first_client_evidence_is_the_terminals_marker() {
        assert_eq!(
            TD_TERM_RUNTIME_MARKER,
            td_recipe::shared::TD_TERM_RUNTIME_MARKER
        );
        assert_ne!(
            TD_TERM_RUNTIME_MARKER,
            td_recipe::shared::TD_UI_CLIENT_RUNTIME_MARKER
        );
        assert!(all_console_markers().contains(&TD_TERM_RUNTIME_MARKER));
    }

    fn all_console_markers() -> &'static [&'static str] {
        &[
            TD_COMPOSITOR_DEVICES_PRIVATE_MARKER,
            MARKER,
            EROFS_MARKER,
            td_boot_protocol::CURRENT_REJECTED_MARKER,
            td_boot_protocol::ATTEMPT_CONSUMED_MARKER,
            td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER,
            BOOKKEEPING_UNAVAILABLE_MARKER,
            td_boot_protocol::SELECTED_CURRENT_MARKER,
            td_boot_protocol::SELECTED_PREVIOUS_MARKER,
            KEXEC_STAGE1_MARKER,
            KEXEC_STAGE2_MARKER,
            "Kernel panic",
            GREETER_MARKER,
            SYSTEM_ROOT_RO_MARKER,
            SYSTEM_ETC_RO_MARKER,
            SYSTEM_STATE_WRITABLE_MARKER,
            SYSTEM_STATE_OWNER_MARKER,
            SYSTEM_PERSIST_WRITE_MARKER,
            SYSTEM_PERSIST_READ_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SYSTEM_DEPLOY_INSTALL_MARKER,
            SYSTEM_DEPLOY_ROLLBACK_MARKER,
            SYSTEM_SHUTDOWN_MARKER,
            UUTILS_RUNTIME_MARKER,
            RIPGREP_FD_RUNTIME_MARKER,
            GIT_RUNTIME_MARKER,
            SYSTEM_NET_UP_MARKER,
            SYSTEM_NET_RESOLVE_MARKER,
            SYSTEM_NET_REACH_MARKER,
            GIT_HTTPS_RUNTIME_MARKER,
            FIREFOX_NETWORK_RUNTIME_MARKER,
            SSHD_MARKER,
            ROOT_SSH_REFUSED_MARKER,
            SSHD_JAIL_MARKER,
            SU_ABSENT_MARKER,
            TD_UTIL_RUNTIME_MARKER,
            TD_TXT_RUNTIME_MARKER,
            TD_INIT_RUNTIME_MARKER,
            TD_LOGIN_RUNTIME_MARKER,
            TD_BUSD_RUNTIME_MARKER,
            TD_SECRET_CONSOLE_MARKER,
            TD_PORTAL_CONSOLE_MARKER,
            TD_PORTAL_REQUEST_CONSOLE_MARKER,
            TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER,
            TD_SANDBOX_KERNEL_MARKER,
            TD_JAIL_TRANSITION_MARKER,
            TD_JAIL_SECCOMP_PROBE_MARKER,
            TD_JAIL_KILL_REAPS_MARKER,
            TD_FIREFOX_BOOT_MARKER,
            TD_FIREFOX_CONTENT_MARKER,
            TD_FIREFOX_SUPPORT_MARKER,
            TD_TERMINAL_AUTHORITY_ARMED_MARKER,
            TD_TERMINAL_AUTHORITY_READY_MARKER,
            TD_TERMINAL_AUTHORITY_MARKER,
            TD_FIREFOX_INPUT_ARMED_MARKER,
            TD_FIREFOX_INPUT_FOCUSED_MARKER,
            TD_FIREFOX_INPUT_MENU_MARKER,
            TD_FIREFOX_INPUT_MARKER,
            TD_TERM_CLIPBOARD_FOCUS_PREFIX,
            TD_TERM_CLIPBOARD_TARGET_PREFIX,
            TD_TERM_CLIPBOARD_SELECTION_MARKER,
            TD_TERM_CLIPBOARD_MARKER,
            TD_TERM_CLIPBOARD_SENT_MARKER,
            TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER,
            TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER,
            TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER,
            TD_FIREFOX_INPUT_FAILED_MARKER,
            TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER,
            TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER,
            TD_FIREFOX_CLIPBOARD_ARMED_MARKER,
            TD_FIREFOX_CLIPBOARD_RETRY_MARKER,
            TD_FIREFOX_CLIPBOARD_MARKER,
            TD_FIREFOX_DOWNLOAD_ARMED_MARKER,
            TD_FIREFOX_DOWNLOAD_MARKER,
            TD_FIREFOX_FILE_CHOOSER_REFOCUS_ARMED_MARKER,
            TD_FIREFOX_FILE_CHOOSER_ARMED_MARKER,
            TD_FIREFOX_FILE_CHOOSER_FOCUSED_MARKER,
            TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX,
            TD_FIREFOX_FILE_CHOOSER_MARKER,
            TD_FIREFOX_SOAK_MARKER,
            TD_FIREFOX_SECCOMP_AUDIT_MARKER,
            TD_PROFILER_ATTRIBUTION_MARKER,
            INITRAMFS_FREED_MARKER,
            TD_WAYLAND_RUNTIME_MARKER,
            TD_POINTER_ABSOLUTE_MARKER,
            TD_TERM_RUNTIME_MARKER,
            TD_FETCH_BOOT_MARKER,
            TD_MAIL_BOOT_MARKER,
            TD_NEWS_BOOT_MARKER,
            TD_WEB_BOOT_MARKER,
            TD_WEB_LINK_MARKER,
            TD_PDF_BOOT_MARKER,
            TD_PDF_CARD_READY_MARKER,
            TD_PDF_OPENED_MARKER,
            TD_APPLICATIONS_PLACED_MARKER,
        ]
    }

    #[test]
    fn file_chooser_presentation_requires_one_exact_bounded_record() {
        let valid = format!(
            "\n{TD_PORTAL_FILE_CHOOSER_PRESENTED_PREFIX}path=/org/freedesktop/portal/desktop/request/1_42/gtk_7 size={PORTAL_CLIENT_WIDTH}x{PORTAL_CLIENT_HEIGHT} checksum=0123456789abcdef\r\n"
        );
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(&mut evidence, valid.as_bytes(), b"target");
        assert_eq!(
            evidence.td_firefox_file_chooser_presented,
            Some(PortalPresentation {
                width: PORTAL_CLIENT_WIDTH,
                height: PORTAL_CLIENT_HEIGHT,
                checksum: 0x0123_4567_89ab_cdef,
            })
        );

        for invalid in [
            format!("noise{}", valid.trim_start_matches('\n')),
            valid.replace("1_42", "1_x"),
            valid.replace("1_42", "1_042"),
            valid.replace("1_42", "1_0"),
            valid.replace("gtk_7", "gtk-7"),
            valid.replace(
                &format!("{PORTAL_CLIENT_WIDTH}x{PORTAL_CLIENT_HEIGHT}"),
                &format!("{}x{PORTAL_CLIENT_HEIGHT}", PORTAL_CLIENT_WIDTH + 1),
            ),
            // The chooser's default size, reported before the compositor's
            // configure was drawn.
            valid.replace(
                &format!("{PORTAL_CLIENT_WIDTH}x{PORTAL_CLIENT_HEIGHT}"),
                "640x432",
            ),
            valid.replace("0123456789abcdef", "0123456789abcdeF"),
            valid.replace("0123456789abcdef", "0000000000000000"),
            valid.trim_end().to_string(),
        ] {
            let mut rejected = ConsoleEvidence::default();
            latch_console_evidence(&mut rejected, invalid.as_bytes(), b"target");
            assert_eq!(rejected.td_firefox_file_chooser_presented, None);
        }
    }

    #[test]
    fn firefox_network_evidence_requires_one_exact_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {FIREFOX_NETWORK_RUNTIME_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.firefox_network);
        latch_console_evidence(
            &mut evidence,
            format!("\n{FIREFOX_NETWORK_RUNTIME_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.firefox_network);
    }

    #[test]
    fn firefox_soak_evidence_requires_one_exact_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_SOAK_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_soak);
        for invalid in [
            format!("noise {TD_FIREFOX_SOAK_MARKER}\n"),
            format!("\n{TD_FIREFOX_SOAK_MARKER} trailing\n"),
            "\nTD-FIREFOX-SOAK-OK minimum-seconds=299 navigations=31\n".to_string(),
            "\nTD-FIREFOX-SOAK-OK minimum-seconds=300 navigations=30\n".to_string(),
        ] {
            let mut rejected = ConsoleEvidence::default();
            latch_console_evidence(&mut rejected, invalid.as_bytes(), b"target");
            assert!(!rejected.td_firefox_soak, "accepted {invalid:?}");
        }
    }

    #[test]
    fn firefox_seccomp_audit_evidence_requires_one_exact_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_SECCOMP_AUDIT_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_seccomp_audit);
        for invalid in [
            format!("noise {TD_FIREFOX_SECCOMP_AUDIT_MARKER}\n"),
            format!("\n{TD_FIREFOX_SECCOMP_AUDIT_MARKER} trailing\n"),
            "\nTD-FIREFOX-SECCOMP-OK probes=18\n".to_string(),
        ] {
            let mut rejected = ConsoleEvidence::default();
            latch_console_evidence(&mut rejected, invalid.as_bytes(), b"target");
            assert!(!rejected.td_firefox_seccomp_audit, "accepted {invalid:?}");
        }
    }

    #[test]
    fn system_boot_markers_are_distinct() {
        let markers = all_console_markers();
        let unique: std::collections::BTreeSet<&str> = markers.iter().copied().collect();
        assert_eq!(
            unique.len(),
            markers.len(),
            "each boot assertion needs its own marker"
        );
        for (index, marker) in markers.iter().enumerate() {
            for (other_index, other) in markers.iter().enumerate() {
                if index != other_index {
                    assert!(
                        !marker.contains(other),
                        "marker {marker:?} must not contain {other:?}"
                    );
                }
            }
        }
    }

    /// `drain_console` reads in fixed-size chunks and rescans the last
    /// `evidence_marker_max_len() - 1` bytes, so a marker straddling a read boundary is
    /// still latched. Drop the overlap and a marker that lands across the seam is lost —
    /// silently, and only on consoles long enough to need a second read, which is every
    /// real boot. Split the td-util marker across the seam and require it anyway.
    #[test]
    fn drain_console_latches_a_marker_split_across_a_read_boundary() {
        const CHUNK: usize = 8192;
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        // Straddle the seam: all but the last byte of the marker lands in read 1.
        let head = CHUNK - (TD_UTIL_RUNTIME_MARKER.len() - 1);
        let mut bytes = vec![b'x'; head];
        bytes.extend_from_slice(TD_UTIL_RUNTIME_MARKER.as_bytes());
        bytes.extend_from_slice(&[b'y'; 128]);
        fs::write(&path, &bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            &mut evidence,
        )
        .unwrap();
        assert!(
            evidence.td_util_runtime,
            "a marker split across a read boundary must still latch - the rescan overlap \
             regressed"
        );
    }

    /// A failing `--command` child's screen reaches the console as
    /// `td-term: last screen (<program>):` records, and a screen is a jailed
    /// application's text: a marker on one is not evidence, and a program
    /// that printed `Kernel panic` before dying did not panic the kernel. The
    /// lines around a record keep their framing, and a record after another
    /// writer's unfinished line is a record still.
    #[test]
    fn a_screen_record_is_not_evidence() {
        let record = |row: &str| format!("{TD_TERM_LAST_SCREEN_PREFIX} (mail): {row}");
        let mut evidence = ConsoleEvidence::default();
        let console = format!(
            "\n{}\n{}\n{}\n",
            record(TD_UTIL_RUNTIME_MARKER),
            record("Kernel panic - not syncing"),
            record(TD_JAIL_KILL_REAPS_MARKER)
        );
        latch_console_evidence(&mut evidence, console.as_bytes(), b"target");
        assert!(
            !evidence.td_util_runtime && !evidence.kernel_panic && !evidence.td_jail_kill_reaps,
            "a screen record latched a marker"
        );
        let console = format!(
            "\n{}\n{TD_JAIL_KILL_REAPS_MARKER}\n...{}\n",
            record("x"),
            record(TD_UTIL_RUNTIME_MARKER)
        );
        latch_console_evidence(&mut evidence, console.as_bytes(), b"target");
        assert!(
            evidence.td_jail_kill_reaps,
            "the line after a record is a line of its own"
        );
        assert!(
            !evidence.td_util_runtime,
            "a record after an unfinished line latched its marker"
        );
        assert!(!evidence.kernel_panic);
        latch_console_evidence(
            &mut evidence,
            format!("...\n{TD_UTIL_RUNTIME_MARKER}\n").as_bytes(),
            b"target",
        );
        assert!(
            evidence.td_util_runtime,
            "the marker on a line of its own is evidence"
        );

        // Blanking keeps every offset and terminator; the record's prefix is
        // td-term's own spelling.
        let line = format!("{}\r", record("b c"));
        let window = format!("a\n{line}\nd");
        let blanked = without_screen_records(window.as_bytes());
        assert_eq!(blanked.len(), window.len());
        assert_eq!(
            &*blanked,
            format!("a\n{}\nd", " ".repeat(line.len())).as_bytes()
        );
        let after_dots = format!("..{line}\nd");
        let blanked = without_screen_records(after_dots.as_bytes());
        assert_eq!(
            &*blanked,
            format!("..{}\nd", " ".repeat(line.len())).as_bytes()
        );
        assert!(matches!(
            without_screen_records(b"a\nb\n"),
            std::borrow::Cow::Borrowed(_)
        ));
        let term_client = include_str!("../../../../../td-term/src/app.rs");
        assert!(term_client.contains(&format!(
            "const LAST_SCREEN_PREFIX: &str = {TD_TERM_LAST_SCREEN_PREFIX:?};"
        )));
        // The lookback's two widths are the compositor's.
        assert!(term_client.contains("const MAX_REPORTED_PROGRAM_CHARS: usize = 32;"));
        let compositor = include_str!("../../../../../td-compositor/src/main.rs");
        assert!(compositor.contains("const MAX_UI_DIMENSION: usize = 16_384;"));
        assert!(SCREEN_RECORD_LOOKBACK >= 4 * 16_384 + 4 * 32 + "td-term: last screen (): ".len());
    }

    /// A record the read seam splits is blanked all the same: the scan window
    /// is widened back to the start of its first line, so the prefix is seen
    /// even when it lies farther back than the marker overlap reaches. The
    /// same bytes under another prefix latch, which is what says the
    /// blanking and not the seam kept the marker out.
    #[test]
    fn drain_console_blanks_a_screen_record_split_across_a_read_boundary() {
        const CHUNK: usize = 8192;
        let overlap = evidence_marker_max_len(b"target-never-appears");
        let pad = "p".repeat(overlap + 64);
        let head = format!("{TD_TERM_LAST_SCREEN_PREFIX} (mail): ");
        let marker_at = CHUNK + 1;
        let start = marker_at - head.len() - pad.len();
        assert!(start + head.len() < CHUNK - overlap - 1);
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        for (prefix, expected) in [(head.clone(), false), ("x".repeat(head.len()), true)] {
            let path = dir.join(if expected {
                "control.log"
            } else {
                "console.log"
            });
            let mut bytes = vec![b'x'; start - 1];
            bytes.push(b'\n');
            bytes.extend_from_slice(prefix.as_bytes());
            bytes.extend_from_slice(pad.as_bytes());
            assert_eq!(
                bytes.len(),
                marker_at,
                "the marker must begin past the seam"
            );
            bytes.extend_from_slice(TD_UTIL_RUNTIME_MARKER.as_bytes());
            bytes.push(b'\n');
            bytes.extend_from_slice(&[b'y'; 128]);
            fs::write(&path, &bytes).unwrap();
            let mut file = None;
            let mut buffer = Vec::new();
            let mut evidence = ConsoleEvidence::default();
            drain_console_to_eof(
                &path,
                &mut file,
                &mut buffer,
                b"target-never-appears",
                &mut evidence,
            )
            .unwrap();
            assert_eq!(evidence.td_util_runtime, expected, "prefix {prefix:?}");
        }
    }

    #[test]
    fn seccomp_evidence_requires_an_exact_console_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: probe printed {TD_JAIL_SECCOMP_PROBE_MARKER} before failing\n")
                .as_bytes(),
            b"target",
        );
        assert!(!evidence.td_jail_seccomp);

        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_JAIL_SECCOMP_PROBE_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_jail_seccomp);
    }

    /// A boot whose every latched marker is present.
    ///
    /// Shared by the rows that assert WHICH marker a complaint names. Each
    /// such test clears exactly one field, so the fixture has to set every
    /// other one -- a row added without a line here makes its own test pass
    /// (the field is absent, so the walk complains) while silently breaking
    /// every row after it, whose complaint becomes the new row's instead.
    ///
    /// Not latched from the marker roster: that sets fields to a combination
    /// no real boot produces -- every selection outcome at once -- which the
    /// selection check rightly refuses.
    fn healthy_evidence() -> ConsoleEvidence {
        let mut evidence = ConsoleEvidence::default();
        evidence.boot_success = true;
        evidence.etc_mutable = true;
        evidence.login_directory = true;
        evidence.etc_read_only = true;
        evidence.firstboot_new = true;
        evidence.principals_enrolled = true;
        evidence.compositor_devices_private = true;
        evidence.git_runtime = true;
        evidence.host_key = Some("ssh-ed25519 AAAA".to_string());
        evidence.persist_read = true;
        evidence.persist_write = true;
        evidence.ripgrep_fd_runtime = true;
        evidence.root_read_only = true;
        evidence.selected_current = true;
        evidence.sshd = true;
        evidence.root_ssh_refused = true;
        evidence.sshd_jail = true;
        evidence.su_absent = true;
        evidence.state_owner = true;
        evidence.state_writable = true;
        evidence.target = true;
        evidence.td_busd_runtime = true;
        evidence.td_firefox = true;
        evidence.td_firefox_content = true;
        evidence.td_firefox_support = true;
        evidence.td_init_runtime = true;
        evidence.td_compositor_kms = Some(HEALTHY_KMS_REPORT.to_string());
        evidence.td_compositor_flip = Some("cookie=0x2 flip=ok".to_string());
        evidence.td_jail_kill_reaps = true;
        evidence.td_jail_seccomp = true;
        evidence.td_jail_transition = true;
        evidence.td_login_runtime = true;
        evidence.td_pointer_absolute = true;
        evidence.td_secret_runtime = true;
        evidence.td_portal_request_runtime = true;
        evidence.td_portal_runtime = true;
        evidence.td_portal_unavailable_runtime = true;
        evidence.td_profiler_attribution = true;
        evidence.td_sandbox_kernel = true;
        evidence.td_term_runtime = true;
        evidence.td_fetch_ok = true;
        evidence.td_software_install = true;
        evidence.td_grant_request = true;
        evidence.td_sandbox_account = true;
        evidence.td_agent_workspace = true;
        evidence.td_mail_running = true;
        evidence.td_news_running = true;
        evidence.td_web_running = true;
        evidence.td_web_link_opened = true;
        evidence.td_pdf_running = true;
        evidence.td_applications_placed = true;
        evidence.td_txt_runtime = true;
        evidence.td_util_runtime = true;
        evidence.initramfs_freed = true;
        evidence.td_wayland_runtime = true;
        evidence.uutils_runtime = true;
        evidence
    }

    /// The boot-validation row itself, not merely the latch that feeds it.
    ///
    /// The first version of this commit argued that no `validate_system_boot`
    /// row has unit coverage and the real boot is their oracle. That is true
    /// as precedent and false as a reason: the function is pure host logic
    /// over a struct this test can build, so a row CAN be pinned here, and a
    /// row that silently stopped rejecting would otherwise only be noticed
    /// by a boot that started passing when it should not.
    ///
    /// It asserts the difference the row makes rather than a whole valid
    /// boot: with the flag set the complaint is about something else, with
    /// it cleared the complaint names this marker. Anything that stops the
    /// row being reached shows up as the second half failing, which is the
    /// safe direction.
    #[test]
    fn the_kill_reaps_row_is_what_rejects_a_boot_missing_its_marker() {
        // Set field by field rather than latched from the marker roster.
        // The roster does not cover every field this walk reads, and the
        // ones it does cover it sets to a combination no real boot
        // produces -- every selection outcome at once, which the selection
        // check rightly refuses. What this needs is a boot whose only
        // difference between the two calls below is ONE field. It is not a
        // wholly valid boot: with the marker set the walk runs on to the
        // persistent-shutdown row and complains about that instead, which
        // is why the assertions below are about WHICH marker the complaint
        // names rather than about there being no complaint.
        let evidence = healthy_evidence();

        // The console is left EMPTY even though the markers were latched
        // from it. Every complaint echoes a serial tail, and a tail holding
        // every marker would make `contains` below true whatever the row
        // said -- the first version of this test asserted exactly that and
        // passed itself.
        let result = BootResult {
            evidence,
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        let complaint = validate_system_boot(
            &TEST_ADMISSION,
            "virtio_gpu",
            &result,
            PersistencePhase::None,
            IdentityPhase::Fresh,
            "first",
            SelectionExpectation::Current,
        );
        let with_marker = complaint.err().unwrap_or_default();
        assert!(
            !with_marker.contains(TD_JAIL_KILL_REAPS_MARKER),
            "with the marker latched this row must not be the complaint: {with_marker}"
        );

        let mut without = result;
        without.evidence.td_jail_kill_reaps = false;
        let complaint = validate_system_boot(
            &TEST_ADMISSION,
            "virtio_gpu",
            &without,
            PersistencePhase::None,
            IdentityPhase::Fresh,
            "first",
            SelectionExpectation::Current,
        )
        .expect_err("a boot missing the kill-reaps marker must be rejected");
        assert!(
            complaint.contains(TD_JAIL_KILL_REAPS_MARKER),
            "the rejection must name the marker that was absent: {complaint}"
        );
    }

    fn validate_fresh_boot(result: &BootResult) -> Result<(), String> {
        validate_system_boot(
            &TEST_ADMISSION,
            "virtio_gpu",
            result,
            PersistencePhase::None,
            IdentityPhase::Fresh,
            "first",
            SelectionExpectation::Current,
        )
    }

    #[test]
    fn a_fresh_boot_requires_exactly_the_expected_primary_account() {
        let mut result = BootResult {
            evidence: healthy_evidence(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        result.evidence.shutdown = true;
        result.console = "TD-PRIMARY-PROFILE-READY tester\n".into();
        assert_eq!(validate_fresh_boot(&result), Ok(()));
        for console in [
            "",
            "TD-PRIMARY-PROFILE-READY alice\n",
            "TD-PRIMARY-PROFILE-READY tester\nTD-PRIMARY-PROFILE-READY tester\n",
        ] {
            let original = std::mem::replace(&mut result.console, console.into());
            assert!(validate_fresh_boot(&result)
                .unwrap_err()
                .contains("expected primary account"));
            result.console = original;
        }
    }

    /// Each root-refusal marker has its own row.
    #[test]
    fn a_boot_that_kept_its_initramfs_is_refused() {
        let mut result = BootResult {
            evidence: healthy_evidence(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: "TD-PRIMARY-PROFILE-READY tester\n".into(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        result.evidence.shutdown = true;
        assert_eq!(validate_fresh_boot(&result), Ok(()));
        result.evidence.initramfs_freed = false;
        let refused = validate_fresh_boot(&result).unwrap_err();
        assert!(refused.contains(INITRAMFS_FREED_MARKER), "{refused}");
    }

    #[test]
    fn root_refusal_markers_are_required_for_every_healthy_boot() {
        let healthy = BootResult {
            evidence: healthy_evidence(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: "TD-PRIMARY-PROFILE-READY tester\n".into(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        let validate = |result: &BootResult| {
            validate_system_boot(
                &TEST_ADMISSION,
                "virtio_gpu",
                result,
                PersistencePhase::None,
                IdentityPhase::Fresh,
                "first",
                SelectionExpectation::Current,
            )
        };
        let mut result = healthy;
        result.evidence.shutdown = true;
        assert_eq!(validate(&result), Ok(()));
        let rows: [(fn(&mut ConsoleEvidence), &str); 3] = [
            (
                |evidence| evidence.root_ssh_refused = false,
                ROOT_SSH_REFUSED_MARKER,
            ),
            (|evidence| evidence.sshd_jail = false, SSHD_JAIL_MARKER),
            (|evidence| evidence.su_absent = false, SU_ABSENT_MARKER),
        ];
        for (clear, marker) in rows {
            let mut missing = BootResult {
                evidence: healthy_evidence(),
                exited_clean: true,
                marker_killed: false,
                reason: String::new(),
                console: result.console.clone(),
                elapsed: Duration::from_secs(1),
                firefox_audio: FirefoxAudioCapture::NotRequested,
            };
            missing.evidence.shutdown = true;
            clear(&mut missing.evidence);
            let complaint = validate(&missing).unwrap_err();
            assert!(complaint.contains(marker), "{complaint}");
            assert!(require_root_refusal(&missing, "first").is_err());
        }
        assert_eq!(require_root_refusal(&result, "first"), Ok(()));
    }

    #[test]
    fn principal_reservations_are_required_for_every_healthy_boot() {
        let mut result = BootResult {
            evidence: healthy_evidence(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: "TD-PRIMARY-PROFILE-READY tester\n".into(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        result.evidence.shutdown = true;
        let validate = |result: &BootResult| {
            validate_system_boot(
                &TEST_ADMISSION,
                "virtio_gpu",
                result,
                PersistencePhase::None,
                IdentityPhase::Fresh,
                "first",
                SelectionExpectation::Current,
            )
        };
        assert_eq!(validate(&result), Ok(()));
        result.evidence.compositor_devices_private = false;
        assert!(validate(&result)
            .unwrap_err()
            .contains(TD_COMPOSITOR_DEVICES_PRIVATE_MARKER));
        result.evidence.compositor_devices_private = true;
        result.evidence.principals_enrolled = false;
        assert!(validate(&result)
            .unwrap_err()
            .contains(TD_PRINCIPALS_MARKER));
    }

    /// Every healthy stock boot shows the login directory rootcheck reports
    /// on its own marker; its absence names that marker.
    #[test]
    fn the_login_directory_is_required_for_every_healthy_boot() {
        let mut result = BootResult {
            evidence: healthy_evidence(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: "TD-PRIMARY-PROFILE-READY tester\n".into(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        result.evidence.shutdown = true;
        let validate = |result: &BootResult| {
            validate_system_boot(
                &TEST_ADMISSION,
                "virtio_gpu",
                result,
                PersistencePhase::None,
                IdentityPhase::Fresh,
                "first",
                SelectionExpectation::Current,
            )
        };
        assert_eq!(validate(&result), Ok(()));
        result.evidence.login_directory = false;
        assert!(validate(&result)
            .unwrap_err()
            .contains(SYSTEM_LOGIN_DIRECTORY_MARKER));
    }

    /// What the compositor prints after `TD-COMPOSITOR-KMS-READY` on a healthy
    /// virtio-gpu boot: discovery, the swap chain's two framebuffers, the
    /// read-back modeset, and the size and stride frames are rendered at.
    const HEALTHY_KMS_REPORT: &str = "driver=virtio_gpu connector=Virtual-1#31 \
        status=connected crtc=29 encoder=30 mode=1280x800@60 name=1280x800 preferred=true \
        mm=0x0 planes=32/primary/f6/p-/z-,34/cursor/f1/p-/z- fb=7,8 modeset=ok atomic=1 primary=32 \
        cursor=64x64 cursor-plane=34 \
        output=1280x800 stride=5120";

    /// The whole report is read back off its own line.
    #[test]
    fn a_kms_report_is_read_off_its_own_line() {
        let mut found = None;
        let line = format!("{TD_COMPOSITOR_KMS_MARKER} driver=virtio_gpu output=1280x800\n");
        latch_reported_line(
            &mut found,
            format!("boot noise\n{line}").as_bytes(),
            b"",
            TD_COMPOSITOR_KMS_MARKER.as_bytes(),
            true,
        );
        assert_eq!(found.as_deref(), Some("driver=virtio_gpu output=1280x800"));
    }

    /// A process that merely prints the marker mid-line supplies no evidence.
    ///
    /// This is the same rule the boolean markers get, and it matters more here:
    /// the fields after the marker are read and believed, so a line a jailed
    /// application could compose would be a line it could put a driver name in.
    #[test]
    fn a_marker_that_does_not_begin_a_line_is_not_a_kms_report() {
        let mut found = None;
        latch_reported_line(
            &mut found,
            format!("look: {TD_COMPOSITOR_KMS_MARKER} driver=evil output=1x1\n").as_bytes(),
            b"",
            TD_COMPOSITOR_KMS_MARKER.as_bytes(),
            true,
        );
        assert_eq!(found, None);
    }

    /// The console reads the compositor's report behind the `[wayland]`
    /// unit's name, and no other: a bare line or another unit's is no
    /// report, though the server's refusal still sees it.
    #[test]
    fn a_kms_report_is_read_behind_the_wayland_unit_s_name_only() {
        let report = format!("{TD_COMPOSITOR_KMS_MARKER} driver=virtio_gpu output=1280x800");
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\n{WAYLAND_CONSOLE_PREFIX}{report}\n").as_bytes(),
            b"unrelated",
        );
        assert_eq!(
            evidence.td_compositor_kms.as_deref(),
            Some("driver=virtio_gpu output=1280x800")
        );
        for other in [format!("\n{report}\n"), format!("\nportal: {report}\n")] {
            let mut evidence = ConsoleEvidence::default();
            latch_console_evidence(&mut evidence, other.as_bytes(), b"unrelated");
            assert_eq!(evidence.td_compositor_kms, None, "{other:?}");
            assert!(evidence.td_compositor_kms_anywhere, "{other:?}");
        }
    }

    /// A line still arriving is not a malformed one: it waits for the rescan.
    #[test]
    fn a_kms_report_split_across_two_reads_arrives_on_the_rescan() {
        let whole = format!("{TD_COMPOSITOR_KMS_MARKER} driver=virtio_gpu output=1280x800\n");
        let cut = whole.len() - 8;
        let mut found = None;
        latch_reported_line(
            &mut found,
            whole.get(..cut).unwrap_or_default().as_bytes(),
            b"",
            TD_COMPOSITOR_KMS_MARKER.as_bytes(),
            true,
        );
        assert_eq!(found, None, "half a line is not a report");
        latch_reported_line(
            &mut found,
            whole.as_bytes(),
            b"",
            TD_COMPOSITOR_KMS_MARKER.as_bytes(),
            true,
        );
        assert!(found.is_some(), "the rescan presents the whole line");
    }

    /// Writes `line` so that all of it but its newline lands in the first
    /// 8 KiB read, the worst case for the rescan overlap: the retained tail
    /// has to carry the leading newline, the marker and a full
    /// `DRM_REPORT_MAX` of body. Returns what the drain latched.
    fn drain_across_a_read_boundary(line: &str) -> ConsoleEvidence {
        const CHUNK: usize = 8192;
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let pad = CHUNK.saturating_sub(line.len() + 1);
        let mut bytes = vec![b'x'; pad];
        bytes.push(b'\n');
        bytes.extend_from_slice(line.as_bytes());
        assert_eq!(bytes.len(), CHUNK, "the newline must land on the seam");
        bytes.push(b'\n');
        bytes.extend_from_slice(&[b'z'; 128]);
        fs::write(&path, &bytes).unwrap();
        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            &mut evidence,
        )
        .unwrap();
        evidence
    }

    /// The rescan overlap carries a maximum-length KMS report across a read
    /// boundary. Driven through `drain_console_to_eof` on a real file, since
    /// comparing `evidence_marker_max_len` with the expression it is built
    /// from could not fail. This pins the requirement, not the entry that
    /// meets it: another marker's entry may be the one providing the window
    /// today, and this is what fails if the overlap ever drops below what a
    /// full report needs, whoever was providing it.
    #[test]
    fn drain_console_carries_a_longest_kms_report_across_a_read_boundary() {
        let prefix = " driver=virtio_gpu crtc=29 fb=7,8 modeset=ok pad=";
        let field = format!(
            "{prefix}{}",
            "y".repeat(DRM_REPORT_MAX.saturating_sub(prefix.len()))
        );
        assert_eq!(
            field.len(),
            DRM_REPORT_MAX,
            "the widest report the latch takes"
        );
        let evidence = drain_across_a_read_boundary(&format!(
            "{WAYLAND_CONSOLE_PREFIX}{TD_COMPOSITOR_KMS_MARKER}{field}"
        ));
        assert_eq!(
            evidence.td_compositor_kms.as_deref(),
            Some(field.trim()),
            "the retained tail did not carry a maximum-length KMS report - the rescan overlap \
             regressed"
        );
    }

    /// The same for the flip report, which the same latch carries.
    #[test]
    fn drain_console_carries_a_longest_flip_report_across_a_read_boundary() {
        let prefix = " cookie=0x2 flip=ok pad=";
        let field = format!(
            "{prefix}{}",
            "y".repeat(DRM_REPORT_MAX.saturating_sub(prefix.len()))
        );
        assert_eq!(
            field.len(),
            DRM_REPORT_MAX,
            "the widest report the latch takes"
        );
        let evidence = drain_across_a_read_boundary(&format!(
            "{WAYLAND_CONSOLE_PREFIX}{TD_COMPOSITOR_FLIP_MARKER}{field}"
        ));
        assert_eq!(
            evidence.td_compositor_flip.as_deref(),
            Some(field.trim()),
            "the retained tail did not carry a maximum-length flip report"
        );
    }

    /// Past the bound the line is skipped, not truncated: a truncated report
    /// reads as a shorter well-formed one, and its fields are then asserted.
    #[test]
    fn a_kms_report_past_the_bound_is_skipped_rather_than_truncated() {
        let mut found = None;
        let padding = "x".repeat(DRM_REPORT_MAX + 1);
        latch_reported_line(
            &mut found,
            format!("{TD_COMPOSITOR_KMS_MARKER} {padding}\n").as_bytes(),
            b"",
            TD_COMPOSITOR_KMS_MARKER.as_bytes(),
            true,
        );
        assert_eq!(found, None);
    }

    /// The compositor rows' own complaint, or empty when they pass.
    fn compositor_complaint(kms: Option<&str>, flip: Option<&str>) -> String {
        compositor_complaint_for(kms, flip, "virtio_gpu")
    }
    fn compositor_complaint_for(kms: Option<&str>, flip: Option<&str>, driver: &str) -> String {
        let mut evidence = healthy_evidence();
        evidence.td_compositor_kms = kms.map(str::to_string);
        evidence.td_compositor_flip = flip.map(str::to_string);
        let result = BootResult {
            evidence,
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        validate_compositor_boot(&result, driver)
            .err()
            .unwrap_or_default()
    }

    const HEALTHY_FLIP_REPORT: &str = "cookie=0x2 flip=ok";

    #[test]
    fn firmware_and_qemu_boots_must_bind_their_own_display_driver() {
        let native = HEALTHY_KMS_REPORT.replace("virtio_gpu", "simpledrm");
        for (report, driver, ok) in [
            (native.as_str(), "simpledrm", true),
            (native.as_str(), "virtio_gpu", false),
            (HEALTHY_KMS_REPORT, "simpledrm", false),
        ] {
            assert_eq!(
                compositor_complaint_for(Some(report), Some(HEALTHY_FLIP_REPORT), driver)
                    .is_empty(),
                ok
            );
        }
    }

    /// The healthy reports pass, and the boot's own walk reaches the rows.
    #[test]
    fn the_compositor_rows_pass_a_healthy_boot_and_are_walked() {
        assert_eq!(
            compositor_complaint(Some(HEALTHY_KMS_REPORT), Some(HEALTHY_FLIP_REPORT)),
            ""
        );
        let mut evidence = healthy_evidence();
        evidence.td_compositor_kms = None;
        let complaint = boot_complaint(evidence);
        assert!(complaint.contains(TD_COMPOSITOR_KMS_MARKER), "{complaint}");
    }

    /// Each row rejects a boot missing its marker and names it.
    #[test]
    fn a_boot_missing_either_marker_is_rejected_by_name() {
        let complaint = compositor_complaint(None, Some(HEALTHY_FLIP_REPORT));
        assert!(complaint.contains(TD_COMPOSITOR_KMS_MARKER), "{complaint}");
        let complaint = compositor_complaint(Some(HEALTHY_KMS_REPORT), None);
        assert!(complaint.contains(TD_COMPOSITOR_FLIP_MARKER), "{complaint}");
    }

    /// Every field the KMS row reads, broken one at a time, is rejected; an
    /// over-aligned stride, the kernel's own choice, is not.
    #[test]
    fn a_kms_report_that_does_not_describe_a_swap_chain_is_rejected() {
        for (from, to) in [
            ("driver=virtio_gpu", "driver=bochs-drm"),
            ("modeset=ok", "modeset=okay"),
            ("modeset=ok", ""),
            ("atomic=1", "atomic=0"),
            ("atomic=1", ""),
            ("primary=32", "primary=34"),
            ("primary=32", "primary=99"),
            ("primary=32", "primary="),
            ("primary=32", ""),
            ("cursor-plane=34", "cursor-plane=32"),
            ("cursor-plane=34", "cursor-plane=none"),
            ("cursor-plane=34", ""),
            ("output=1280x800", "output=0x800"),
            ("output=1280x800", "output=1280x"),
            ("output=1280x800", ""),
            ("stride=5120", "stride=5119"),
            ("stride=5120", "stride=4294967296"),
            ("stride=5120", ""),
            ("crtc=29", "crtc=0"),
            ("fb=7,8", "fb=7"),
            ("fb=7,8", "fb=7,7"),
            ("fb=7,8", "fb=0,8"),
            ("fb=7,8", "fb=7,0"),
            ("32/primary/", "32/overlay/"),
            (
                "planes=32/primary/f6/p-/z-,34/cursor/f1/p-/z-",
                "planes=none",
            ),
            (
                "planes=32/primary/f6/p-/z-,34/cursor/f1/p-/z-",
                "planes=unavailable/GETPLANE/errno22",
            ),
            ("planes=32/primary/f6/p-/z-,34/cursor/f1/p-/z- ", ""),
        ] {
            let report = HEALTHY_KMS_REPORT.replacen(from, to, 1);
            assert_ne!(report, HEALTHY_KMS_REPORT, "{from} is not in the fixture");
            let complaint = compositor_complaint(Some(&report), Some(HEALTHY_FLIP_REPORT));
            assert!(!complaint.is_empty(), "{from} -> {to:?} was accepted");
        }
        let padded = HEALTHY_KMS_REPORT.replacen("stride=5120", "stride=8192", 1);
        assert_eq!(
            compositor_complaint(Some(&padded), Some(HEALTHY_FLIP_REPORT)),
            ""
        );
        // A pointer drawn into the frame names a cursor plane or none.
        for drawn in [
            "cursor=none cursor-plane=none",
            "cursor=unavailable/ATOMIC/errno22 cursor-plane=34",
        ] {
            let report = HEALTHY_KMS_REPORT.replacen("cursor=64x64 cursor-plane=34", drawn, 1);
            assert_eq!(
                compositor_complaint(Some(&report), Some(HEALTHY_FLIP_REPORT)),
                "",
                "{drawn}"
            );
        }
    }

    /// The flip row wants a real frame identity and `flip=ok`.
    #[test]
    fn a_flip_report_without_a_frame_identity_is_rejected() {
        for report in [
            "cookie=0x0 flip=ok",
            "cookie=0x1 flip=ok",
            "cookie=0xzz flip=ok",
            "cookie=1 flip=ok",
            "flip=ok",
            "cookie=0x2 flip=okay",
            "cookie=0x2",
        ] {
            let complaint = compositor_complaint(Some(HEALTHY_KMS_REPORT), Some(report));
            assert!(!complaint.is_empty(), "{report:?} was accepted");
        }
    }

    fn boot_complaint(evidence: ConsoleEvidence) -> String {
        let result = BootResult {
            evidence,
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        validate_system_boot(
            &TEST_ADMISSION,
            "virtio_gpu",
            &result,
            PersistencePhase::None,
            IdentityPhase::Fresh,
            "first",
            SelectionExpectation::Current,
        )
        .err()
        .unwrap_or_default()
    }

    /// The three terminal-application rows reject a boot missing any marker
    /// and name the one that was absent; with all three latched, a complaint,
    /// if any, is a later row's.
    #[test]
    fn the_terminal_application_rows_are_what_reject_a_boot_missing_a_marker() {
        let boot = |evidence: ConsoleEvidence| BootResult {
            evidence,
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        let validate = |result: &BootResult| {
            validate_system_boot(
                &TEST_ADMISSION,
                "virtio_gpu",
                result,
                PersistencePhase::None,
                IdentityPhase::Fresh,
                "first",
                SelectionExpectation::Current,
            )
        };
        let with_markers = validate(&boot(healthy_evidence()))
            .err()
            .unwrap_or_default();
        assert!(
            !with_markers.contains("running marker was absent")
                && !with_markers.contains("placement marker was absent"),
            "with all three markers latched these rows must not be the complaint: \
             {with_markers}"
        );

        let mut without_fetch = healthy_evidence();
        without_fetch.td_fetch_ok = false;
        let complaint = validate(&boot(without_fetch))
            .expect_err("a boot missing the fetch marker must be rejected");
        assert!(
            complaint.contains(&format!("({TD_FETCH_BOOT_MARKER:?})")),
            "the rejection must name the fetch marker: {complaint}"
        );

        let mut without_software = healthy_evidence();
        without_software.td_software_install = false;
        let complaint = validate(&boot(without_software))
            .expect_err("a boot missing td-software's install marker must be rejected");
        assert!(
            complaint.contains(&format!("({TD_SOFTWARE_INSTALL_MARKER:?})")),
            "the rejection must name the install marker: {complaint}"
        );

        let mut without_grant = healthy_evidence();
        without_grant.td_grant_request = false;
        let complaint = validate(&boot(without_grant))
            .expect_err("a boot missing the grant request marker must be rejected");
        assert!(
            complaint.contains(&format!("({TD_GRANT_REQUEST_MARKER:?})")),
            "the rejection must name the grant marker: {complaint}"
        );

        let mut without_workspace = healthy_evidence();
        without_workspace.td_agent_workspace = false;
        let complaint =
            validate(&boot(without_workspace)).expect_err("missing workspace oracle must fail");
        assert!(complaint.contains(TD_AGENT_WORKSPACE_MARKER));
        assert!(complaint.contains("/var/log/svc/workspace-intake.log"));

        let mut without_sandbox = healthy_evidence();
        without_sandbox.td_sandbox_account = false;
        let complaint = validate(&boot(without_sandbox))
            .expect_err("a boot missing the sandbox account marker must be rejected");
        assert!(
            complaint.contains(&format!("({TD_SANDBOX_ACCOUNT_MARKER:?})"))
                && complaint.contains("/var/log/svc/workspace-intake.log"),
            "the rejection must name the sandbox marker and the intake's log: {complaint}"
        );

        let mut without_mail = healthy_evidence();
        without_mail.td_mail_running = false;
        let complaint = validate(&boot(without_mail))
            .expect_err("a boot missing the mail marker must be rejected");
        assert!(
            complaint.contains(&format!("{TD_MAIL_BOOT_MARKER:?} absent"))
                && complaint.contains(&format!("{TD_NEWS_BOOT_MARKER:?} seen")),
            "the rejection must name the marker that was absent: {complaint}"
        );

        let mut without_news = healthy_evidence();
        without_news.td_news_running = false;
        let complaint = validate(&boot(without_news))
            .expect_err("a boot missing the news marker must be rejected");
        assert!(
            complaint.contains(&format!("{TD_NEWS_BOOT_MARKER:?} absent"))
                && complaint.contains(&format!("{TD_MAIL_BOOT_MARKER:?} seen")),
            "the rejection must name the marker that was absent: {complaint}"
        );

        let mut without_web = healthy_evidence();
        without_web.td_web_running = false;
        let complaint = validate(&boot(without_web))
            .expect_err("a boot missing td-web's marker must be rejected");
        assert!(
            complaint.contains(&format!("{TD_WEB_BOOT_MARKER:?} absent"))
                && complaint.contains(&format!("{TD_WEB_LINK_MARKER:?} seen")),
            "the rejection must name td-web's marker: {complaint}"
        );

        let mut without_link = healthy_evidence();
        without_link.td_web_link_opened = false;
        let complaint = validate(&boot(without_link))
            .expect_err("a boot missing td-web's link marker must be rejected");
        assert!(
            complaint.contains(&format!("{TD_WEB_LINK_MARKER:?} absent"))
                && complaint.contains(&format!("{TD_WEB_BOOT_MARKER:?} seen")),
            "the rejection must name td-web's link marker: {complaint}"
        );

        let mut without_placement = healthy_evidence();
        without_placement.td_applications_placed = false;
        let complaint = validate(&boot(without_placement))
            .expect_err("a boot missing the placement marker must be rejected");
        assert!(
            complaint.contains("placement marker was absent")
                && complaint.contains(&format!("({TD_APPLICATIONS_PLACED_MARKER:?})")),
            "the rejection must name the placement marker: {complaint}"
        );
    }

    #[test]
    fn session_and_application_evidence_requires_one_exact_line() {
        let latched = |evidence: &ConsoleEvidence| {
            [
                evidence.td_fetch_ok,
                evidence.td_mail_running,
                evidence.td_news_running,
                evidence.td_web_running,
                evidence.td_web_link_opened,
                evidence.td_applications_placed,
                evidence.td_software_install,
                evidence.td_grant_request,
                evidence.td_sandbox_account,
                evidence.td_agent_workspace,
            ]
        };
        for (index, marker) in [
            TD_FETCH_BOOT_MARKER,
            TD_MAIL_BOOT_MARKER,
            TD_NEWS_BOOT_MARKER,
            TD_WEB_BOOT_MARKER,
            TD_WEB_LINK_MARKER,
            TD_APPLICATIONS_PLACED_MARKER,
            TD_SOFTWARE_INSTALL_MARKER,
            TD_GRANT_REQUEST_MARKER,
            TD_SANDBOX_ACCOUNT_MARKER,
            TD_AGENT_WORKSPACE_MARKER,
        ]
        .into_iter()
        .enumerate()
        {
            let mut evidence = ConsoleEvidence::default();
            for noise in [
                format!("\ntd-svc: {marker} trailing\n"),
                format!("\nnoise {marker}\n"),
                format!("\n{marker}-not\n"),
                format!("\n..{marker}\n"),
            ] {
                latch_console_evidence(&mut evidence, noise.as_bytes(), b"target");
                assert_eq!(latched(&evidence), [false; 10], "accepted {noise:?}");
            }
            // Both line endings the console can carry.
            let terminator = if index == 1 { "\n" } else { "\r\n" };
            latch_console_evidence(
                &mut evidence,
                format!("\n{marker}{terminator}").as_bytes(),
                b"target",
            );
            let mut expected = [false; 10];
            if let Some(slot) = expected.get_mut(index) {
                *slot = true;
            }
            assert_eq!(latched(&evidence), expected, "one marker is not another's");
        }
    }

    #[test]
    fn kill_reaps_evidence_requires_an_exact_console_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!(
                "\ntd-jail: kill-reaps returned unexpected output: {TD_JAIL_KILL_REAPS_MARKER} x\n"
            )
            .as_bytes(),
            b"target",
        );
        assert!(
            !evidence.td_jail_kill_reaps,
            "the marker quoted inside the leg's own failure diagnostic must not latch"
        );

        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_JAIL_KILL_REAPS_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_jail_kill_reaps);
    }

    #[test]
    fn portal_evidence_requires_the_exact_supervisor_console_line() {
        assert_eq!(
            TD_PORTAL_CONSOLE_MARKER.strip_prefix("portal-evidence: "),
            Some(TD_PORTAL_RUNTIME_MARKER)
        );
        assert_eq!(
            TD_PORTAL_REQUEST_CONSOLE_MARKER.strip_prefix("portal-evidence: "),
            Some(TD_PORTAL_REQUEST_RUNTIME_MARKER)
        );
        assert_eq!(
            TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER.strip_prefix("portal-evidence: "),
            Some(TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER)
        );
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PORTAL_RUNTIME_MARKER}\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_portal_runtime);
        latch_console_evidence(
            &mut evidence,
            format!("\nportal: {TD_PORTAL_RUNTIME_MARKER}\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_portal_runtime);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PORTAL_CONSOLE_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_portal_runtime);
        assert!(!evidence.td_portal_request_runtime);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PORTAL_REQUEST_CONSOLE_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_portal_request_runtime);
        assert!(!evidence.td_portal_unavailable_runtime);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER}\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_portal_unavailable_runtime);
        latch_console_evidence(
            &mut evidence,
            format!("\nportal: {TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER}\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_portal_unavailable_runtime);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_portal_unavailable_runtime);
    }

    #[test]
    fn firefox_evidence_requires_an_exact_console_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\ntd-ui: {TD_FIREFOX_BOOT_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_BOOT_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-ui: {TD_FIREFOX_CONTENT_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_content);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CONTENT_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_content);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_SUPPORT_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_support);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_SUPPORT_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_support);

        for invalid in [
            format!("noise{TD_TERM_CLIPBOARD_FOCUS_PREFIX}17\n"),
            format!("\n{TD_TERM_CLIPBOARD_FOCUS_PREFIX}017\n"),
            format!("\n{TD_TERM_CLIPBOARD_FOCUS_PREFIX}0\n"),
        ] {
            latch_console_evidence(&mut evidence, invalid.as_bytes(), b"target");
            assert_eq!(evidence.td_term_clipboard_focus, None);
        }
        latch_console_evidence(
            &mut evidence,
            format!("{TD_TERM_CLIPBOARD_FOCUS_PREFIX}17\r\n").as_bytes(),
            b"target",
        );
        assert_eq!(evidence.td_term_clipboard_focus, Some(17));
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_TERM_CLIPBOARD_FOCUS_PREFIX}18\n").as_bytes(),
            b"target",
        );
        assert_eq!(evidence.td_term_clipboard_focus, Some(18));

        latch_console_evidence(
            &mut evidence,
            b"\nTD-TERM-CLIPBOARD-TARGET-READY rows=47 columns=79 row=0 column=4 bytes=8\n",
            b"target",
        );
        assert_eq!(evidence.td_term_clipboard_target, None);
        latch_console_evidence(
            &mut evidence,
            b"noiseTD-TERM-CLIPBOARD-TARGET-READY rows=47 columns=79 row=0 column=4 bytes=7\n",
            b"target",
        );
        assert_eq!(evidence.td_term_clipboard_target, None);
        let mut overlap = ConsoleEvidence::default();
        latch_console_evidence_from(
            &mut overlap,
            b"TD-TERM-CLIPBOARD-TARGET-READY rows=47 columns=79 row=0 column=4 bytes=7\n",
            b"target",
            false,
        );
        assert_eq!(overlap.td_term_clipboard_target, None);
        latch_console_evidence_from(
            &mut overlap,
            b"\nTD-TERM-CLIPBOARD-TARGET-READY rows=47 columns=79 row=0 column=4 bytes=7\n",
            b"target",
            false,
        );
        assert_eq!(
            overlap.td_term_clipboard_target,
            Some(TerminalClipboardTarget { row: 0, column: 4 })
        );
        latch_console_evidence(
            &mut evidence,
            b"TD-TERM-CLIPBOARD-TARGET-READY rows=47 columns=79 row=0 column=4 bytes=7\r\n",
            b"target",
        );
        assert_eq!(
            evidence.td_term_clipboard_target,
            Some(TerminalClipboardTarget { row: 0, column: 4 })
        );

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-term: {TD_TERM_CLIPBOARD_SELECTION_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_term_clipboard_selection);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_TERM_CLIPBOARD_SELECTION_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_term_clipboard_selection);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-term: {TD_TERM_CLIPBOARD_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_term_clipboard);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_TERM_CLIPBOARD_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_term_clipboard);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-term: {TD_TERM_CLIPBOARD_SENT_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_term_clipboard_sent);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_TERM_CLIPBOARD_SENT_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_term_clipboard_sent);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard_refocus_armed);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_REFOCUS_ARMED_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard_refocus_armed);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard_window_armed);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_WINDOW_ARMED_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard_window_armed);

        for (marker, seen) in [
            (
                TD_FIREFOX_CLIPBOARD_SESSION_READY_MARKER,
                (|e: &ConsoleEvidence| e.td_firefox_clipboard_session_ready)
                    as fn(&ConsoleEvidence) -> bool,
            ),
            (TD_FIREFOX_INPUT_FAILED_MARKER, |e: &ConsoleEvidence| {
                e.td_firefox_input_failed
            }),
        ] {
            latch_console_evidence(
                &mut evidence,
                format!("\ntd-jail: {marker} failed\n").as_bytes(),
                b"target",
            );
            assert!(!seen(&evidence), "{marker}");
            latch_console_evidence(
                &mut evidence,
                format!("\n{marker}\r\n").as_bytes(),
                b"target",
            );
            assert!(seen(&evidence), "{marker}");
        }

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard_focus_retry_one);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_ONE_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard_focus_retry_one);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard_focus_retry_two);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_FOCUS_RETRY_TWO_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard_focus_retry_two);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_ARMED_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard_armed);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_ARMED_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard_armed);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_RETRY_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard_retry);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_RETRY_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard_retry);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_CLIPBOARD_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_clipboard);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_CLIPBOARD_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_clipboard);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_DOWNLOAD_ARMED_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_download_armed);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_DOWNLOAD_ARMED_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_download_armed);

        latch_console_evidence(
            &mut evidence,
            format!("\ntd-jail: {TD_FIREFOX_DOWNLOAD_MARKER} failed\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_firefox_download);
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_FIREFOX_DOWNLOAD_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_firefox_download);
    }

    #[test]
    fn shared_user_network_has_no_inbound_forward() {
        assert_eq!(QEMU_USER_NETDEV, "user,id=net0");
        assert_eq!(QEMU_USER_NET_DEVICE, "virtio-net-pci,netdev=net0");
        assert!(!QEMU_USER_NETDEV.contains("hostfwd"));
        let enabled = ["user_net:", " true"].concat();
        assert_eq!(include_str!("qemu_boot.rs").matches(&enabled).count(), 1);
    }

    /// The PDF open evidence needs the autotest token and never shares a
    /// boot with Firefox's keyboard input, since the open-with card takes
    /// every key while it is up; the boot that asks for it must carry both
    /// of its markers.
    #[test]
    fn the_pdf_open_plan_is_closed_and_its_evidence_required() {
        let open = format!("{AUTOTEST_CMDLINE_TOKEN} {PDF_OPEN_CMDLINE_TOKEN}");
        assert!(validate_boot_plan_tokens(&open).is_ok());
        assert!(validate_boot_plan_tokens(PDF_OPEN_CMDLINE_TOKEN).is_err());
        let with_input = firefox_input_boot_tokens(&open);
        assert!(validate_boot_plan_tokens(&with_input).is_err());
        let mut result = BootResult {
            evidence: ConsoleEvidence::default(),
            exited_clean: true,
            marker_killed: false,
            reason: String::new(),
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        assert!(require_pdf_opened(&TEST_ADMISSION, &result).is_err());
        result.evidence.td_pdf_card_ready = true;
        assert!(require_pdf_opened(&TEST_ADMISSION, &result).is_err());
        result.evidence.td_pdf_opened = true;
        assert!(require_pdf_opened(&TEST_ADMISSION, &result).is_ok());
        result.evidence.td_pdf_card_ready = false;
        assert!(require_pdf_opened(&TEST_ADMISSION, &result).is_err());
    }

    #[test]
    fn public_navigation_input_and_audit_plans_are_closed() {
        assert!(validate_boot_plan_tokens(NETTEST_CMDLINE_TOKEN).is_ok());
        let input = FIREFOX_INPUT_CMDLINE_TOKEN.to_string();
        assert!(validate_boot_plan_tokens(&input).is_ok());
        let audit = firefox_audit_boot_tokens(AUTOTEST_CMDLINE_TOKEN);
        assert!(validate_boot_plan_tokens(&audit).is_ok());
        let audit_without_autotest = firefox_audit_boot_tokens("");
        assert!(validate_boot_plan_tokens(&audit_without_autotest).is_err());
        for incomplete in [
            FIREFOX_AUDIT_CMDLINE_TOKEN,
            KERNEL_AUDIT_CMDLINE_TOKEN,
            FIREFOX_AUDIT_BACKLOG_CMDLINE_TOKEN,
            FIREFOX_AUDIT_LOG_BUFFER_CMDLINE_TOKEN,
        ] {
            assert!(validate_boot_plan_tokens(incomplete).is_err());
        }
        assert!(validate_boot_plan_tokens(&format!(
            "{AUTOTEST_CMDLINE_TOKEN} {NETTEST_CMDLINE_TOKEN} \
             {audit}"
        ))
        .is_err());
        assert!(
            validate_boot_plan_tokens(&format!("{audit} {KERNEL_AUDIT_OFF_CMDLINE_TOKEN}"))
                .is_err()
        );
    }

    #[test]
    fn physical_input_and_audit_boot_tokens_are_separate_and_exact() {
        assert_eq!(
            firefox_input_boot_tokens("td.autotest=1"),
            "td.autotest=1 td.firefox-input=1"
        );
        assert_eq!(
            firefox_audit_boot_tokens("td.autotest=1"),
            "td.autotest=1 td.firefox-input=1 td.firefox-seccomp-audit=1 \
             audit=1 \
             audit_backlog_limit=8192 log_buf_len=8M"
        );
        assert_eq!(firefox_boot_oracles("td.autotest=1"), (None, false));
        assert_eq!(
            firefox_boot_oracles(&firefox_input_boot_tokens("td.autotest=1")),
            (Some(VolumeFrom::Unity), true)
        );
        assert_eq!(
            firefox_boot_oracles(&firefox_audit_boot_tokens("td.autotest=1")),
            (Some(VolumeFrom::Kept), false)
        );
        assert_eq!(
            kernel_append("td.autotest=1"),
            "console=ttyS0 panic=-1 rdinit=/init audit=0 td.autotest=1"
        );
        assert_eq!(
            kernel_append(&firefox_audit_boot_tokens("td.autotest=1")),
            "console=ttyS0 panic=-1 rdinit=/init td.autotest=1 \
             td.firefox-input=1 td.firefox-seccomp-audit=1 audit=1 \
             audit_backlog_limit=8192 log_buf_len=8M"
        );
    }

    #[test]
    fn profiler_evidence_requires_the_exact_supervisor_console_line() {
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PROFILER_ATTRIBUTION_MARKER}\n").as_bytes(),
            b"target",
        );
        assert!(!evidence.td_profiler_attribution);

        latch_console_evidence(
            &mut evidence,
            format!(
                "\nprofiler: {TD_PROFILER_EVIDENCE_CONSOLE_PREFIX}{TD_PROFILER_ATTRIBUTION_MARKER}\n"
            )
            .as_bytes(),
            b"target",
        );
        assert!(!evidence.td_profiler_attribution);

        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_PROFILER_EVIDENCE_CONSOLE_PREFIX}{TD_PROFILER_ATTRIBUTION_MARKER}\r\n")
                .as_bytes(),
            b"target",
        );
        assert!(evidence.td_profiler_attribution);
    }

    #[test]
    fn prefixed_profiler_marker_line_survives_a_read_boundary() {
        const CHUNK: usize = 8192;
        let seq = AtomicU64::new(2450);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let line = format!("{TD_PROFILER_EVIDENCE_CONSOLE_PREFIX}{TD_PROFILER_ATTRIBUTION_MARKER}");
        let start = CHUNK - (line.len() - 1);
        let mut bytes = vec![b'x'; start];
        *bytes.last_mut().unwrap() = b'\n';
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            &mut evidence,
        )
        .unwrap();
        assert!(evidence.td_profiler_attribution);
    }

    #[test]
    fn exact_seccomp_marker_line_survives_a_read_boundary() {
        const CHUNK: usize = 8192;
        let seq = AtomicU64::new(2500);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let start = CHUNK - (TD_JAIL_SECCOMP_PROBE_MARKER.len() - 1);
        let mut bytes = vec![b'x'; start];
        *bytes.last_mut().unwrap() = b'\n';
        bytes.extend_from_slice(TD_JAIL_SECCOMP_PROBE_MARKER.as_bytes());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            &mut evidence,
        )
        .unwrap();
        assert!(evidence.td_jail_seccomp);
    }

    #[test]
    fn credential_evidence_requires_the_exact_supervised_locked_refusal() {
        for line in [
            "TD-NOTEBOOK-WITHHELD app=mail name=main",
            "mail: TD-NOTEBOOK-WITHHELD app=mail name=main",
            "portal: TD-NOTEBOOK-WITHHELD app=news name=main",
            "portal: TD-NOTEBOOK-WITHHELD app=mail name=other",
            "portal: TD-NOTEBOOK-WITHHELD app=mail name=main extra",
        ] {
            let mut evidence = ConsoleEvidence::default();
            latch_console_evidence(&mut evidence, format!("\n{line}\n").as_bytes(), b"target");
            assert!(!evidence.td_secret_runtime, "accepted {line}");
        }
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("\n{TD_SECRET_CONSOLE_MARKER}\r\n").as_bytes(),
            b"target",
        );
        assert!(evidence.td_secret_runtime);
    }

    #[test]
    fn exact_firefox_boot_marker_line_survives_a_read_boundary() {
        const CHUNK: usize = 8192;
        let seq = AtomicU64::new(2600);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _guard = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let start = CHUNK - (TD_FIREFOX_BOOT_MARKER.len() - 1);
        let mut bytes = vec![b'x'; start];
        *bytes.last_mut().unwrap() = b'\n';
        bytes.extend_from_slice(TD_FIREFOX_BOOT_MARKER.as_bytes());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            &mut evidence,
        )
        .unwrap();
        assert!(evidence.td_firefox);
    }

    #[test]
    fn exact_line_overlap_includes_prefix_and_crlf() {
        assert_eq!(
            exact_line_window("marker"),
            "\nmarker\r\n".len() + KERNEL_RECORD_MAX
        );
        assert_eq!(
            exact_line_window(TD_FIREFOX_BOOT_MARKER),
            TD_FIREFOX_BOOT_MARKER.len() + 3 + KERNEL_RECORD_MAX
        );
    }

    #[test]
    fn tail_keeps_last_n_lines() {
        assert_eq!(tail("a\r\nb\r\nc\r", 2), "b\nc\r");
        assert_eq!(tail("a\r\nb\r\n", 0), "");
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail("a\nb", 5), "a\nb"); // fewer lines than requested
        assert_eq!(tail("solo", 1), "solo");
        assert_eq!(tail("", 3), "");
    }

    #[test]
    fn a_native_watch_refuses_unavailable_frame_storage_without_retrying() {
        let expect = ScreenExpect {
            what: "test display",
            check: &|_| Ok(false),
        };
        let mut watch = ScreenWatch::native(expect, PathBuf::new());
        assert_eq!(watch.poll(&Alloc::new(0), false), Ok(()));
        assert_eq!(watch.poll(&Alloc::new(0), true), Err(String::new()));
        assert!(watch.frame.is_empty());
        let one = Alloc::new(1);
        assert_eq!(watch.poll(&one, true), Ok(()));
        let backing = watch.frame.as_ptr();
        assert!(!watch.frame.is_empty());
        assert!(watch.failed.is_none());
        watch.failed = Some("previous display failure".into());
        watch.next = None;
        assert_eq!(watch.poll(&one, true), Ok(()));
        assert_eq!(watch.frame.as_ptr(), backing);
        watch.until = Some(Instant::now());
        assert_eq!(
            watch.poll(&one, true),
            Err("previous display failure".into())
        );
    }

    #[test]
    fn parse_timeout_prefers_valid_positive_else_default() {
        let dflt = Duration::from_secs(DEFAULT_BOOT_TIMEOUT_SECS);
        assert_eq!(parse_timeout(Some(" 42 ".into())), Duration::from_secs(42));
        assert_eq!(parse_timeout(Some("0".into())), dflt); // zero → default
        assert_eq!(parse_timeout(Some("nope".into())), dflt); // unparsable → default
        assert_eq!(parse_timeout(Some("".into())), dflt); // empty → default
        assert_eq!(parse_timeout(None), dflt); // unset → default
    }

    #[test]
    fn audio_capture_ceiling_covers_the_default_host_timeout() {
        let bytes_per_second = u64::from(FIREFOX_AUDIO_RATE)
            * u64::from(FIREFOX_AUDIO_CHANNELS)
            * u64::try_from(size_of::<i16>()).unwrap();
        let maximum_capture =
            (DEFAULT_BOOT_TIMEOUT_SECS + FIREFOX_AUDIO_CAPTURE_MARGIN_SECS) * bytes_per_second + 44;
        assert_eq!(
            firefox_audio_capture_ceiling(Duration::from_secs(DEFAULT_BOOT_TIMEOUT_SECS)).unwrap(),
            maximum_capture
        );
        let first_unsupported = (MAX_AUDIO_CAPTURE_BYTES - 44) / bytes_per_second
            - FIREFOX_AUDIO_CAPTURE_MARGIN_SECS
            + 1;
        assert!(
            firefox_audio_capture_ceiling(Duration::from_secs(first_unsupported))
                .unwrap_err()
                .contains("absolute")
        );
    }

    #[test]
    fn guest_success_wait_stays_below_the_host_timeout() {
        assert_eq!(guest_success_wait_secs(Duration::from_secs(300)), 270);
        assert_eq!(guest_success_wait_secs(Duration::from_secs(1800)), 1770);
        assert_eq!(guest_success_wait_secs(Duration::from_secs(1)), 1);
        assert_eq!(
            autotest_wait_token(Duration::from_secs(300)),
            format!("{}270", td_recipe::shared::BOOT_SUCCESS_WAIT_CMDLINE_PREFIX)
        );
    }

    #[test]
    fn read_tail_bounds_to_last_cap_bytes() {
        // Isolate the test file in its own exclusively-created scratch dir.
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("diag.log");
        fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_tail(&path, 4).unwrap(), "6789"); // only the last cap bytes
        assert_eq!(read_tail(&path, 100).unwrap(), "0123456789"); // cap >= len → whole file
    }

    #[test]
    fn drain_console_latches_protocol_evidence_before_tail_trim() {
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let selected_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let selected_previous = format!(
            "{} {selected_id}",
            td_boot_protocol::SELECTED_PREVIOUS_MARKER
        );
        let host_key_line = format!("{TD_FIRSTBOOT_HOST_KEY_PREFIX}SHA256:aGVsbG8gd29ybGQ");
        let mut bytes = [
            td_boot_protocol::CURRENT_REJECTED_MARKER,
            td_boot_protocol::ATTEMPT_CONSUMED_MARKER,
            td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER,
            BOOKKEEPING_UNAVAILABLE_MARKER,
            selected_previous.as_str(),
            GREETER_MARKER,
            SYSTEM_ROOT_RO_MARKER,
            SYSTEM_ETC_RO_MARKER,
            SYSTEM_ETC_MUTABLE_MARKER,
            SYSTEM_LOGIN_DIRECTORY_MARKER,
            TD_FIRSTBOOT_NEW_MARKER,
            TD_FIRSTBOOT_STABLE_MARKER,
            TD_PRINCIPALS_MARKER,
            TD_COMPOSITOR_DEVICES_PRIVATE_MARKER,
            host_key_line.as_str(),
            SYSTEM_STATE_WRITABLE_MARKER,
            SYSTEM_STATE_OWNER_MARKER,
            UUTILS_RUNTIME_MARKER,
            RIPGREP_FD_RUNTIME_MARKER,
            GIT_RUNTIME_MARKER,
            SSHD_MARKER,
            ROOT_SSH_REFUSED_MARKER,
            SSHD_JAIL_MARKER,
            SU_ABSENT_MARKER,
            TD_UTIL_RUNTIME_MARKER,
            TD_TXT_RUNTIME_MARKER,
            TD_BUSD_RUNTIME_MARKER,
            TD_SECRET_CONSOLE_MARKER,
            TD_PORTAL_CONSOLE_MARKER,
            TD_PORTAL_REQUEST_CONSOLE_MARKER,
            TD_PORTAL_UNAVAILABLE_CONSOLE_MARKER,
            TD_JAIL_TRANSITION_MARKER,
            TD_JAIL_SECCOMP_PROBE_MARKER,
            TD_JAIL_KILL_REAPS_MARKER,
            TD_FIREFOX_BOOT_MARKER,
            TD_FIREFOX_CONTENT_MARKER,
            TD_FIREFOX_SUPPORT_MARKER,
            SYSTEM_PERSIST_WRITE_MARKER,
            SYSTEM_PERSIST_READ_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SYSTEM_DEPLOY_INSTALL_MARKER,
            SYSTEM_DEPLOY_ROLLBACK_MARKER,
            SYSTEM_SHUTDOWN_MARKER,
            SYSTEM_NET_UP_MARKER,
            SYSTEM_NET_RESOLVE_MARKER,
            SYSTEM_NET_REACH_MARKER,
            GIT_HTTPS_RUNTIME_MARKER,
            FIREFOX_NETWORK_RUNTIME_MARKER,
            KEXEC_STAGE1_MARKER,
            "Kernel panic",
        ]
        .join("\n")
        .into_bytes();
        bytes.resize(CAP + 8192, b'x');
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            false,
            &mut evidence,
        )
        .unwrap();
        assert!(!evidence.target);
        assert!(evidence.greeter);
        assert!(evidence.current_rejected);
        assert!(evidence.attempt_consumed);
        assert!(evidence.attempts_exhausted);
        assert!(evidence.bookkeeping_unavailable);
        assert!(evidence.selected_previous);
        assert!(!evidence.selected_current);
        assert_eq!(evidence.selected_previous_id.as_deref(), Some(selected_id));
        assert_eq!(evidence.selected_current_id, None);
        assert!(evidence.root_read_only);
        assert!(evidence.etc_read_only);
        assert!(evidence.etc_mutable);
        assert!(evidence.login_directory);
        assert!(evidence.firstboot_new);
        assert!(evidence.firstboot_stable);
        assert!(evidence.principals_enrolled);
        assert!(evidence.compositor_devices_private);
        assert_eq!(evidence.host_key.as_deref(), Some("SHA256:aGVsbG8gd29ybGQ"));
        assert!(evidence.state_writable);
        assert!(evidence.state_owner);
        assert!(evidence.uutils_runtime);
        assert!(evidence.ripgrep_fd_runtime);
        assert!(evidence.git_runtime);
        assert!(evidence.sshd);
        assert!(evidence.root_ssh_refused);
        assert!(evidence.sshd_jail);
        assert!(evidence.su_absent);
        assert!(evidence.td_util_runtime);
        assert!(evidence.td_txt_runtime);
        assert!(evidence.td_busd_runtime);
        assert!(evidence.td_portal_runtime);
        assert!(evidence.td_portal_request_runtime);
        assert!(evidence.td_portal_unavailable_runtime);
        assert!(evidence.td_jail_transition);
        assert!(evidence.td_jail_seccomp);
        assert!(evidence.td_jail_kill_reaps);
        assert!(evidence.td_firefox);
        assert!(evidence.td_firefox_content);
        assert!(evidence.td_firefox_support);
        assert!(evidence.persist_write);
        assert!(evidence.persist_read);
        assert!(evidence.boot_success);
        assert!(evidence.deploy_install);
        assert!(evidence.deploy_rollback);
        assert!(evidence.shutdown);
        assert!(evidence.net_up);
        assert!(evidence.net_resolve);
        assert!(evidence.net_reach);
        assert!(evidence.git_https);
        assert!(evidence.firefox_network);
        assert!(evidence.kexec_stage1);
        assert!(evidence.kernel_panic);
        assert!(!contains(
            &buffer,
            td_boot_protocol::CURRENT_REJECTED_MARKER.as_bytes()
        ));
        assert!(!contains(&buffer, SSHD_MARKER.as_bytes()));
    }

    #[test]
    fn drain_console_latches_a_target_split_across_read_chunks() {
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let target = b"target-split-across-chunks";
        let mut bytes = vec![b'x'; 8192 - 5];
        bytes.extend_from_slice(target);
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console(&path, &mut file, &mut buffer, target, true, &mut evidence).unwrap();
        assert!(evidence.target);
    }

    #[test]
    fn drain_console_latches_a_selection_id_split_across_read_chunks() {
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let selected_id = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let mut bytes = vec![b'x'; 8192 - 5];
        bytes.extend_from_slice(td_boot_protocol::SELECTED_CURRENT_MARKER.as_bytes());
        bytes.push(b' ');
        bytes.extend_from_slice(selected_id.as_bytes());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console(
            &path,
            &mut file,
            &mut buffer,
            b"target-never-appears",
            false,
            &mut evidence,
        )
        .unwrap();

        assert_eq!(evidence.selected_current_id.as_deref(), Some(selected_id));
        assert_eq!(evidence.selected_previous_id, None);
    }

    /// The fingerprint latch is what turns "a key existed" into "the SAME key", so
    /// a truncated latch would report a host-key rotation that never happened.
    #[test]
    fn host_key_latch_takes_whole_terminated_tokens_only() {
        let prefix = TD_FIRSTBOOT_HOST_KEY_PREFIX;
        let fingerprint = "SHA256:4lqaECIkRUNj0elPdI5ADeldChXHFOGuogerW1L1iAU";

        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(
            &mut evidence,
            format!("noise\n{prefix}{fingerprint}\nmore\n").as_bytes(),
            b"target",
        );
        assert_eq!(evidence.host_key.as_deref(), Some(fingerprint));

        // Still being written: no terminator yet, so nothing latches. The scan
        // window's overlap re-examines the line once the newline arrives.
        let mut partial = ConsoleEvidence::default();
        latch_console_evidence(
            &mut partial,
            format!("{prefix}{fingerprint}").as_bytes(),
            b"target",
        );
        assert_eq!(partial.host_key, None);
        latch_console_evidence(
            &mut partial,
            format!("{prefix}{fingerprint}\n").as_bytes(),
            b"target",
        );
        assert_eq!(partial.host_key.as_deref(), Some(fingerprint));

        // The real console ends its lines CRLF.
        let mut crlf = ConsoleEvidence::default();
        latch_console_evidence(
            &mut crlf,
            format!("{prefix}{fingerprint}\r\n").as_bytes(),
            b"target",
        );
        assert_eq!(crlf.host_key.as_deref(), Some(fingerprint));

        // A kernel record on the line: the fingerprint, without its first word.
        let mut spliced = ConsoleEvidence::default();
        latch_console_evidence(
            &mut spliced,
            format!("{prefix}{fingerprint}random: crng init done\n").as_bytes(),
            b"target",
        );
        assert_eq!(spliced.host_key.as_deref(), Some(fingerprint));
        // Not a value of that width, with something on its line: refused.
        let mut spliced = ConsoleEvidence::default();
        latch_console_evidence(
            &mut spliced,
            format!("{prefix}SHA256:shortrandom: crng init done\n").as_bytes(),
            b"target",
        );
        assert_eq!(spliced.host_key, None);

        // Longer than the ceiling: refused outright rather than latched truncated.
        let mut oversized = ConsoleEvidence::default();
        latch_console_evidence(
            &mut oversized,
            format!("{prefix}{}\n", "x".repeat(HOST_KEY_MAX + 1)).as_bytes(),
            b"target",
        );
        assert_eq!(oversized.host_key, None);

        // An empty token is not a fingerprint.
        let mut empty = ConsoleEvidence::default();
        latch_console_evidence(&mut empty, format!("{prefix}\n").as_bytes(), b"target");
        assert_eq!(empty.host_key, None);

        // The FIRST fingerprint wins, so a later boot's line cannot overwrite the
        // one this boot is being judged on.
        let mut first = ConsoleEvidence::default();
        latch_console_evidence(
            &mut first,
            format!("{prefix}{fingerprint}\n{prefix}SHA256:different\n").as_bytes(),
            b"target",
        );
        assert_eq!(first.host_key.as_deref(), Some(fingerprint));
    }

    /// A boot's serial console, verbatim but for the digest: the same key across a
    /// reboot was reported as a rotation, because the record ran on from the digest.
    #[test]
    fn a_kernel_record_on_the_fingerprint_line_is_no_part_of_the_fingerprint() {
        let prefix = TD_FIRSTBOOT_HOST_KEY_PREFIX;
        let fingerprint = "SHA256:1oG10sZJ5tIgnoWacdEt2k4eKqrcKAMvHh+4flXlML0";
        let latched = |console: String| {
            let mut evidence = ConsoleEvidence::default();
            latch_console_evidence(&mut evidence, console.as_bytes(), b"target");
            evidence.host_key
        };
        for line in [
            "input: ImExPS/2 Generic Explorer Mouse as /devices/platform/i8042/serio1/input/input4",
            "random: crng init done",
            // Past HOST_KEY_MAX on its own, which would have latched nothing at all.
            "a_kernel_subsystem_with_a_long_name: probe deferred",
            "",
        ] {
            assert_eq!(
                latched(format!("{prefix}{fingerprint}{line}\n")).as_deref(),
                Some(fingerprint),
                "{line}"
            );
        }
        // Still being written: nothing latches until a byte follows the digest.
        assert_eq!(latched(format!("{prefix}{fingerprint}")), None);
        // A digest cut short is no fingerprint of this width, and stays `terminated_token`'s.
        let short = "SHA256:aGVsbG8gd29ybGQ";
        assert_eq!(
            latched(format!("{prefix}{short}\n")).as_deref(),
            Some(short)
        );
        // Not base64 where the digest stands, so not read by the width.
        let spaced = "SHA256:1oG10sZJ5tIgnoWacdEt2k4eKqrcKAM vHh+4flXlML0";
        assert_eq!(latched(format!("{prefix}{spaced}\n")), None);
        // The first line either rule can read wins, whichever read holds the two.
        assert_eq!(
            latched(format!("{prefix}{short}\n{prefix}{fingerprint}\n")).as_deref(),
            Some(short)
        );
    }

    /// The overlap the incremental drain carries must admit the LONGEST thing
    /// latched, or a fingerprint line straddling two reads is never seen at all.
    /// The budget is `evidence_marker_max_len(marker) - 1` (see `drain_console`),
    /// and `terminated_token` needs the prefix, up to HOST_KEY_MAX token bytes, AND the
    /// terminator inside the window — hence the +2.
    #[test]
    fn the_scan_overlap_covers_a_full_fingerprint_line() {
        let overlap = evidence_marker_max_len(b"t").saturating_sub(1);
        assert!(
            overlap >= TD_FIRSTBOOT_HOST_KEY_PREFIX.len() + HOST_KEY_MAX + 1,
            "the drain overlap ({overlap}) cannot hold a whole host-key line, so one \
             split across two reads would never latch"
        );
    }

    #[test]
    fn os_release_build_latches_its_quoted_value_from_a_whole_line() {
        let commit = "0".repeat(40);
        let line = format!("{OS_RELEASE_BUILD_PREFIX}\"{commit}\"\n");
        let overlap = evidence_marker_max_len(b"t").saturating_sub(1);
        assert!(overlap >= OS_RELEASE_BUILD_PREFIX.len() + HOST_KEY_MAX + 1);

        let (start, end) = line.split_at(line.len() / 2);
        let mut evidence = ConsoleEvidence::default();
        latch_console_evidence(&mut evidence, start.as_bytes(), b"target");
        assert_eq!(evidence.os_release_build, None);
        latch_console_evidence(&mut evidence, format!("{start}{end}").as_bytes(), b"target");
        assert_eq!(
            evidence.os_release_build,
            Some(format!("\"{commit}\"")),
            "{line}"
        );
    }

    #[test]
    fn a_kernel_record_on_the_build_id_line_is_no_part_of_the_value() {
        let commit = "0".repeat(40);
        let quoted = format!("\"{commit}\"");
        let prefix = OS_RELEASE_BUILD_PREFIX;
        let latch = |text: &str| {
            let mut evidence = ConsoleEvidence::default();
            latch_console_evidence(&mut evidence, text.as_bytes(), b"target");
            evidence.os_release_build
        };

        for record in [
            "[   41.210000] input: ImExPS/2 Generic Explorer Mouse\r\n",
            "input: ImExPS/2 Generic Explorer Mouse\r\n",
        ] {
            assert_eq!(
                latch(&format!("{prefix}{quoted}{record}")).as_deref(),
                Some(quoted.as_str()),
                "{record}"
            );
        }
        assert_eq!(
            latch(&format!("{prefix}{quoted}\n")).as_deref(),
            Some(quoted.as_str())
        );
        // The value is not whole yet, or never was: a later line may still give it.
        assert_eq!(latch(&format!("{prefix}\"{commit}")), None);
        assert_eq!(latch(&format!("{prefix}\"{commit} tail\"\n")), None);
        assert_eq!(latch(&format!("{prefix}\"")), None);
        assert_eq!(latch(&format!("{prefix}\"\"\n")).as_deref(), Some("\"\""));
        // A shape no shipped os-release has keeps the whole-line rule.
        assert_eq!(latch(&format!("{prefix}{commit}\n")), Some(commit.clone()));
        assert_eq!(latch(&format!("{prefix}{commit}[ 1.0] x\n")), None);
        let later = format!("{prefix}\"{commit}\r\n{prefix}{quoted}\n");
        assert_eq!(latch(&later).as_deref(), Some(quoted.as_str()));
    }

    #[test]
    fn selection_id_latch_rejects_truncated_and_non_hex_ids() {
        let marker = td_boot_protocol::SELECTED_CURRENT_MARKER;
        let mut evidence = ConsoleEvidence::default();

        latch_console_evidence(
            &mut evidence,
            format!("{marker} {}", "a".repeat(63)).as_bytes(),
            b"target",
        );
        assert_eq!(evidence.selected_current_id, None);
        latch_console_evidence(
            &mut evidence,
            format!("{marker} {}", "g".repeat(64)).as_bytes(),
            b"target",
        );
        assert_eq!(evidence.selected_current_id, None);
    }

    #[test]
    fn full_drain_keeps_reading_protocol_evidence_after_the_target() {
        let seq = AtomicU64::new(0);
        let dir = create_scratch_dir(&env::temp_dir(), &seq).unwrap();
        let _g = Scratch { dir: dir.clone() };
        let path = dir.join("console.log");
        let target = b"early-target";
        let mut bytes = target.to_vec();
        bytes.resize(DRAIN_BUDGET + 100, b'x');
        bytes.extend_from_slice(b"Kernel panic");
        fs::write(&path, bytes).unwrap();

        let mut file = None;
        let mut buffer = Vec::new();
        let mut evidence = ConsoleEvidence::default();
        drain_console_to_eof(&path, &mut file, &mut buffer, target, &mut evidence).unwrap();
        assert!(evidence.target);
        assert!(evidence.kernel_panic);
    }

    #[test]
    fn end_reasons_distinguish_before_and_after_target() {
        let before = format_end_reason(EndReason::TimedOut(17), false);
        let after = format_end_reason(EndReason::TimedOut(17), true);
        assert!(before.contains("no marker"));
        assert!(after.contains("after the marker"));

        let before = format_end_reason(EndReason::Flooded(42), false);
        let after = format_end_reason(EndReason::Flooded(42), true);
        assert!(before.contains("without reaching the marker"));
        assert!(after.contains("after the marker"));

        let before = format_end_reason(
            EndReason::AudioFlooded {
                bytes: 43,
                ceiling: 42,
            },
            false,
        );
        let after = format_end_reason(
            EndReason::AudioFlooded {
                bytes: 43,
                ceiling: 42,
            },
            true,
        );
        assert!(before.contains("43 bytes"));
        assert!(before.contains("without reaching the marker"));
        assert!(after.contains("after the marker"));
    }

    #[test]
    fn create_scratch_dir_is_exclusive_and_fresh() {
        let seq = AtomicU64::new(0);
        let base = {
            let s = AtomicU64::new(1000);
            create_scratch_dir(&env::temp_dir(), &s).unwrap()
        };
        let _g = Scratch { dir: base.clone() };
        let a = create_scratch_dir(&base, &seq).unwrap();
        let b = create_scratch_dir(&base, &seq).unwrap();
        assert_ne!(a, b); // distinct dirs from the shared counter
        assert!(a.is_dir() && b.is_dir());
    }

    #[test]
    fn setup_evidence_is_kept_in_order_once_per_line() {
        let mut evidence = ConsoleEvidence::default();
        for invalid in [
            format!("noise{TD_SETUP_SHOWN_PREFIX}n=1 page=welcome\n"),
            format!("\n{TD_SETUP_SHOWN_PREFIX}n=0 page=welcome\n"),
            format!("\n{TD_SETUP_SHOWN_PREFIX}1 page=welcome\n"),
            format!("\n{TD_SETUP_SHOWN_PREFIX}n=1page=welcome\n"),
            format!("\n{TD_SETUP_SHOWN_PREFIX}n=1 page=welcome"),
        ] {
            latch_console_evidence(&mut evidence, invalid.as_bytes(), b"target");
            assert!(evidence.td_setup_shown.is_empty(), "{invalid:?}");
            assert_eq!(evidence.td_setup_lost, None, "{invalid:?}");
        }
        let first = format!("{TD_SETUP_SHOWN_PREFIX}n=1 page=welcome\r\n");
        latch_console_evidence(&mut evidence, first.as_bytes(), b"target");
        // A seam rescans the same line; it is kept once.
        latch_console_evidence(&mut evidence, first.as_bytes(), b"target");
        latch_console_evidence(
            &mut evidence,
            format!(
                "\n{TD_SETUP_SHOWN_PREFIX}n=2 page=destinations disks=1 selected=-\n\
                 {TD_SETUP_SHOWN_PREFIX}n=2 page=forged\n\
                 {TD_SETUP_SHOWN_PREFIX}n=3 page=waiting\n"
            )
            .as_bytes(),
            b"target",
        );
        assert_eq!(
            evidence.td_setup_shown,
            [
                (1, "page=welcome".to_string()),
                (2, "page=destinations disks=1 selected=-".to_string()),
                (3, "page=waiting".to_string()),
            ]
        );
        assert_eq!(evidence.td_setup_lost, None);
        // A line split by another console writer is lost, and says so.
        let mut skipped = evidence;
        latch_console_evidence(
            &mut skipped,
            format!("\n{TD_SETUP_SHOWN_PREFIX}n=5 page=welcome\n").as_bytes(),
            b"target",
        );
        assert_eq!(
            skipped.td_setup_lost.as_deref(),
            Some("td-setup's evidence line 4 was lost before 5")
        );
        assert_eq!(skipped.td_setup_shown.len(), 3);
        let mut garbled = ConsoleEvidence::default();
        latch_console_evidence(
            &mut garbled,
            format!("\n{TD_SETUP_SHOWN_PREFIX}n=1 page=w\u{e9}lcome\n").as_bytes(),
            b"target",
        );
        assert_eq!(
            garbled.td_setup_lost.as_deref(),
            Some("td-setup's evidence line 1 was garbled")
        );
    }

    #[test]
    fn drive_writes_count_only_the_named_drives_entry() {
        let reply = r#"{"return": [{"device": "disk0", "stats": {"wr_operations": 9}}, {"device": "install-target", "parent": {"stats": {"wr_operations": 0}}, "stats": {"wr_operations": 0, "rd_operations": 40}, "qdev": "/machine"}]}"#;
        assert_eq!(drive_writes(reply, "install-target"), Ok(0));
        assert_eq!(drive_writes(reply, "disk0"), Ok(9));
        let written = reply.replace(r#""wr_operations": 0, "rd"#, r#""wr_operations": 3, "rd"#);
        assert_eq!(drive_writes(&written, "install-target"), Ok(3));
        assert!(drive_writes(reply, "absent").is_err());
        assert!(drive_writes(r#"{"return": [{"device": "x", "stats": {}}]}"#, "x").is_err());
        // A discard or zone append changes the disk too.
        let discarded = reply.replace(r#""rd_operations": 40"#, r#""unmap_operations": 2"#);
        assert_eq!(drive_writes(&discarded, "install-target"), Ok(2));
        let appended = reply.replace(r#""rd_operations": 40"#, r#""zone_append_operations": 1"#);
        assert_eq!(drive_writes(&appended, "install-target"), Ok(1));
        // `failed_wr_operations` is not a write that changed the disk.
        let failed = reply.replace(r#""rd_operations": 40"#, r#""failed_wr_operations": 5"#);
        assert_eq!(drive_writes(&failed, "install-target"), Ok(0));
        let twice = format!("{reply}{reply}");
        assert!(drive_writes(&twice, "install-target").is_err());
    }

    #[test]
    fn setup_steps_match_only_states_said_after_the_last_acted_on() {
        let step = |shown: &str| setup_input::SetupStep {
            shown: shown.into(),
            act: setup_input::Act::Keys(Vec::new()),
            untouched: false,
            within: setup_input::STEP_TIMEOUT,
        };
        let script = [step("page=a"), step("page=b")];
        let controller = || {
            setup_input::SetupInputController::new(
                PathBuf::from("/nonexistent/qmp"),
                PathBuf::from("/nonexistent/attention.ppm"),
                &script,
            )
        };
        let mut first = controller();
        let mut evidence = ConsoleEvidence::default();
        evidence.td_setup_shown = vec![(1, "page=a".into())];
        // Nothing is driven before the live session says it is ready.
        assert_eq!(first.progress(&TEST_ADMISSION, &evidence), Ok(false));
        assert_eq!(first.awaiting(), Some("page=a"));
        evidence.target = true;
        evidence.td_setup_shown.clear();
        assert_eq!(first.progress(&TEST_ADMISSION, &evidence), Ok(false));
        // `b` said before `a` does not answer the step after `a`.
        evidence.td_setup_shown = vec![(1, "page=b".into()), (2, "page=a".into())];
        assert_eq!(first.progress(&TEST_ADMISSION, &evidence), Ok(false));
        assert_eq!(first.awaiting(), Some("page=b"));
        evidence.td_setup_shown.push((3, "page=b extra=1".into()));
        assert_eq!(first.progress(&TEST_ADMISSION, &evidence), Ok(true));
        assert_eq!(first.awaiting(), None);
        // A state that does not follow within the step timeout fails.
        let mut later = controller();
        let mut waiting = ConsoleEvidence::default();
        waiting.target = true;
        let start = Instant::now();
        assert_eq!(
            later.progress_at(&TEST_ADMISSION, &waiting, start),
            Ok(false)
        );
        assert_eq!(
            later.progress_at(&TEST_ADMISSION, &waiting, start + Duration::from_secs(300)),
            Ok(false)
        );
        assert!(later
            .progress_at(&TEST_ADMISSION, &waiting, start + Duration::from_secs(301))
            .unwrap_err()
            .contains("did not show \"page=a\" within 300s"));
        // A failed or unknown installation fails the drive at once; the
        // states before it do not.
        for state in ["page=failed", "page=unknown"] {
            let mut later = controller();
            let mut failed = ConsoleEvidence::default();
            failed.target = true;
            failed.td_setup_shown = vec![(1, "page=a".into()), (2, state.into())];
            assert!(later
                .progress(&TEST_ADMISSION, &failed)
                .unwrap_err()
                .contains(state));
            let mut later = controller();
            failed.td_setup_shown = vec![(1, "page=a".into())];
            assert_eq!(later.progress(&TEST_ADMISSION, &failed), Ok(false));
        }
        // A lost line fails the drive at once.
        let mut later = controller();
        evidence.td_setup_lost = Some("lost".into());
        assert!(later.progress(&TEST_ADMISSION, &evidence).is_err());
        // A step's every token must be the state's.
        assert!(setup_input::matches("page=a x=1 y=2", "page=a y=2"));
        assert!(!setup_input::matches("page=a x=1", "page=a x=12"));
        assert!(!setup_input::matches("page=ab", "page=a"));
        // Keys outside the oracle's closed set are refused.
        assert!(setup_input::setup_key("ret") && setup_input::setup_key("slash"));
        assert!(!setup_input::setup_key("ctrl") && !setup_input::setup_key("shift"));
    }

    #[test]
    fn a_firmware_boot_is_given_audit_off_unless_it_asks_for_audit() {
        assert_eq!(firmware_options(""), "audit=0");
        assert_eq!(firmware_options("td.autotest=1"), "audit=0 td.autotest=1");
        assert_eq!(firmware_options("audit=1 td.x=1"), "audit=1 td.x=1");
    }

    #[test]
    fn the_setup_token_belongs_to_exactly_the_live_setup_boot() {
        let dir =
            std::env::temp_dir().join(format!("td-setup-boot-{}-{}", std::process::id(), line!()));
        fs::create_dir(&dir).unwrap();
        let target = install::TargetDisk::with_capacity(&dir, "target.raw", 4096).unwrap();
        let medium = dir.join("medium.iso");
        fs::write(&medium, b"").unwrap();
        let script = [];
        let plan = |append: &'static str, read_only: bool| BootPlan {
            disk: Some(BootDisk::new(&medium, read_only)),
            mem: "64",
            target_marker: "never",
            kill_on_marker: false,
            extra_append: append,
            user_net: false,
            audio: false,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        };
        let kernel = Path::new("/nonexistent/bzImage");
        let live = BootSource::LiveSetup {
            code: kernel,
            vars: kernel,
            target: &target,
            script: &script,
        };
        let direct = BootSource::Direct {
            kernel,
            initramfs: kernel,
        };
        let token = "td.autotest=1 td.setup-input=1";
        assert_eq!(SETUP_INPUT_CMDLINE_TOKEN, "td.setup-input=1");
        for (source, append, read_only) in [
            (live, "td.autotest=1", true),
            (direct, token, true),
            (live, token, false),
        ] {
            let error = boot_source(
                &TEST_ADMISSION,
                "/nonexistent/qemu",
                source,
                plan(append, read_only),
                &dir,
                Duration::from_secs(1),
            )
            .err()
            .unwrap();
            assert!(
                error.contains("live setup boot"),
                "{append} {read_only}: {error}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Guest screens own QMP and the serial socket: a plan that also has
    /// a screen, a shell, answers or input is refused before QEMU runs.
    #[test]
    fn guest_screens_refuse_every_other_qmp_or_serial_controller() {
        let dir = std::env::temp_dir().join(format!(
            "td-guest-screens-{}-{}",
            std::process::id(),
            line!()
        ));
        fs::create_dir(&dir).unwrap();
        let steps = guest_screens::GuestScreens {
            prompt: "ASK",
            answer: "SEEN",
            screens: &[],
            order: &[],
            keep: None,
            wake: None,
        };
        let check = |_: &[u8]| Ok(true);
        let shell: [serial_shell::ShellStep; 0] = [];
        let answers = serial_shell::ConsoleAnswers {
            answers: &[],
            refusal: "never",
            line: serial_shell::AnswerLine::Serial,
        };
        let kernel = Path::new("/nonexistent/bzImage");
        for other in ["screen", "shell", "answers", "input"] {
            let plan = BootPlan {
                disk: None,
                mem: "64",
                target_marker: "never",
                kill_on_marker: false,
                extra_append: "",
                user_net: false,
                audio: false,
                physical_input: (other == "input").then_some(VolumeFrom::Unity),
                capture_firefox_audio: false,
                audio_switch: None,
                tpm_socket: None,
                side_channel: None,
                answers: (other == "answers").then_some(&answers),
                cut: false,
                keep_console: None,
                screens: Some(&steps),
                devices: Devices::ALL,
                screen: (other == "screen").then_some(ScreenExpect {
                    what: "anything",
                    check: &check,
                }),
                shell: (other == "shell").then_some(&shell[..]),
            };
            let source = BootSource::Direct {
                kernel,
                initramfs: kernel,
            };
            let error = boot_source(
                &TEST_ADMISSION,
                "/nonexistent/qemu",
                source,
                plan,
                &dir,
                Duration::from_secs(1),
            )
            .err()
            .unwrap();
            assert!(
                error.contains("guest screens cannot share"),
                "{other}: {error}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
