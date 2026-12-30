//! Headless server metadata and runtime evidence shared by the native boot cases.
use super::nocloud;
use super::{
    CORE_TOOLS_RUNTIME_MARKER, GIT_RUNTIME_MARKER, GREETER_MARKER, RIPGREP_FD_RUNTIME_MARKER,
    ROOT_SSH_REFUSED_MARKER, SSHD_JAIL_MARKER, SSHD_MARKER, SU_ABSENT_MARKER,
    SYSTEM_ETC_MUTABLE_MARKER, SYSTEM_ETC_RO_MARKER, SYSTEM_LOGIN_DIRECTORY_MARKER,
    SYSTEM_ROOT_RO_MARKER, SYSTEM_STATE_OWNER_MARKER, SYSTEM_STATE_WRITABLE_MARKER,
    TD_BUSD_RUNTIME_MARKER, TD_COMPOSITOR_KMS_MARKER, TD_FIREFOX_BOOT_MARKER,
    TD_INIT_RUNTIME_MARKER, TD_JAIL_KILL_REAPS_MARKER, TD_JAIL_SECCOMP_PROBE_MARKER,
    TD_JAIL_TRANSITION_MARKER, TD_LOGIN_RUNTIME_MARKER, TD_PRINCIPALS_MARKER,
    TD_SANDBOX_KERNEL_MARKER, TD_TXT_RUNTIME_MARKER, TD_UTIL_RUNTIME_MARKER,
};
use std::path::Path;
use td_engine::allocation::Alloc;
pub(crate) const STEM: &str = "server-x86-64";

/// The hostname the disk image's seed names, not the image's default.
const SEED_HOSTNAME: &str = "td-seeded";
const METADATA_NONE_MARKER: &str = "TD-METADATA-NONE";
const CLOUD_METADATA_NONE_MARKER: &str = "TD-CLOUD-METADATA-NONE";
/// A boot with no seed and no cloud.
pub(super) const UNSEEDED: &[&str] = &[METADATA_NONE_MARKER, CLOUD_METADATA_NONE_MARKER];
pub(super) fn write_server_seed(admission: &Alloc, path: &Path, key: &str) -> Result<(), String> {
    let user = format!(
        "#cloud-config\n\
                 users:\n  \
                 - name: someone-else\n    \
                 ssh_authorized_keys:\n      \
                 - {}\n      \
                 - ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQ== not-ed25519\n",
        key
    );
    write_seed(
        admission,
        path,
        format!("instance-id: td-native-server\nlocal-hostname: {SEED_HOSTNAME}\n").as_bytes(),
        user.as_bytes(),
    )
}

/// Writes the NoCloud seed holding these files at `path`, which must not
/// exist.
pub(super) fn write_seed(
    admission: &Alloc,
    path: &Path,
    meta: &[u8],
    user: &[u8],
) -> Result<(), String> {
    use super::native_console::error;
    let len = nocloud::image_len(meta, user).map_err(|e| error(admission, "NoCloud seed", e))?;
    let mut image =
        td_engine::allocation::filled_vec(admission, len, 0u8).map_err(|_| String::new())?;
    nocloud::write_image(&mut image, meta, user)
        .map_err(|e| error(admission, "NoCloud seed", e))?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, &image))
        .map_err(|e| error(admission, "write the NoCloud seed", e))
}

pub(super) fn seeded_markers(device: &str) -> [String; 4] {
    [
        "TD-METADATA-SKIPPED 1 key(s) other than plain ssh-ed25519".to_string(),
        format!("TD-METADATA-APPLIED nocloud {device} hostname={SEED_HOSTNAME} keys=1"),
        format!("TD-HOSTNAME-READY {SEED_HOSTNAME}"),
        "TD-CLOUD-METADATA-SKIPPED nocloud".to_string(),
    ]
}

pub(super) fn missing_runtime_marker(evidence: &super::ConsoleEvidence) -> Option<&'static str> {
    let required = [
        (evidence.root_read_only, SYSTEM_ROOT_RO_MARKER),
        (evidence.etc_read_only, SYSTEM_ETC_RO_MARKER),
        (evidence.etc_mutable, SYSTEM_ETC_MUTABLE_MARKER),
        (evidence.state_writable, SYSTEM_STATE_WRITABLE_MARKER),
        (evidence.state_owner, SYSTEM_STATE_OWNER_MARKER),
        (evidence.login_directory, SYSTEM_LOGIN_DIRECTORY_MARKER),
        (evidence.core_tools_runtime, CORE_TOOLS_RUNTIME_MARKER),
        (evidence.ripgrep_fd_runtime, RIPGREP_FD_RUNTIME_MARKER),
        (evidence.git_runtime, GIT_RUNTIME_MARKER),
        (evidence.sshd, SSHD_MARKER),
        (evidence.root_ssh_refused, ROOT_SSH_REFUSED_MARKER),
        (evidence.sshd_jail, SSHD_JAIL_MARKER),
        (evidence.su_absent, SU_ABSENT_MARKER),
        (evidence.td_util_runtime, TD_UTIL_RUNTIME_MARKER),
        (evidence.td_txt_runtime, TD_TXT_RUNTIME_MARKER),
        (evidence.td_init_runtime, TD_INIT_RUNTIME_MARKER),
        (evidence.td_login_runtime, TD_LOGIN_RUNTIME_MARKER),
        (evidence.td_sandbox_kernel, TD_SANDBOX_KERNEL_MARKER),
        (evidence.td_jail_transition, TD_JAIL_TRANSITION_MARKER),
        (evidence.td_jail_seccomp, TD_JAIL_SECCOMP_PROBE_MARKER),
        (evidence.td_jail_kill_reaps, TD_JAIL_KILL_REAPS_MARKER),
    ];
    required
        .into_iter()
        .find_map(|(seen, marker)| (!seen).then_some(marker))
}

pub(super) fn desktop_marker(evidence: &super::ConsoleEvidence) -> Option<&'static str> {
    let desktop = [
        (evidence.greeter, GREETER_MARKER),
        (
            evidence.td_compositor_kms_anywhere,
            TD_COMPOSITOR_KMS_MARKER,
        ),
        (evidence.td_busd_runtime, TD_BUSD_RUNTIME_MARKER),
        (evidence.td_firefox, TD_FIREFOX_BOOT_MARKER),
        (evidence.principals_enrolled, TD_PRINCIPALS_MARKER),
    ];
    desktop
        .into_iter()
        .find_map(|(seen, marker)| seen.then_some(marker))
}
