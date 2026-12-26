//! Fixed server policy shared by the boot provisioner and realized recipe test.

// Both /etc paths are reviewed persistent-state links in the image recipe.
pub const SSHD_HOST_KEY: &str = "/etc/ssh/ssh_host_ed25519_key";
pub const SSHD_AUTHORIZED_KEYS: &str = "/etc/ssh/authorized_keys";
pub const SSHD_SELFTEST_AUTHORIZED_KEYS: &str = "/run/td-ssh-selftest-authorized_keys";
/// Relative to the admitted account's passwd home, never the server HOME.
pub const SSHD_USER_AUTHORIZED_KEYS: &str = ".ssh/authorized_keys";
/// Root-owned keys a server image's provisioning seeds for the primary
/// account; only a server's policy names them (td-login/TOKEN-LOGIN.md, "SSH").
pub const SSHD_PROVISIONED_AUTHORIZED_KEYS: &str = "/var/lib/td/authorized-keys";
/// Root-owned keys a server's instance metadata offered this boot, which
/// `td-firstboot metadata` or `cloud-metadata` writes after this policy is
/// rendered.
pub const SSHD_METADATA_AUTHORIZED_KEYS: &str = "/run/td-metadata-authorized-keys";
/// The root-owned marker a devbox's volume carries (td-forge/DEVBOXES.md,
/// "Provisioning"): its builder writes it, and no image does.
pub const DEVBOX_MARKER: &str = "/var/lib/td/devbox";
/// Root-owned keys a devbox's NoCloud seed offered, which `td-firstboot
/// metadata` keeps here so they outlive the boot the seed was attached to.
/// Only a devbox's policy names them.
pub const SSHD_DEVBOX_AUTHORIZED_KEYS: &str = "/var/lib/td/devbox-authorized-keys";

/// Reduced console state at boot. Only the server uses it for SSH admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// A verifiably unenrolled machine.
    Ordinary,
    /// Enrolled, protected or unavailable.
    Enforced,
}

/// Whether the primary's `Match` block also names the provisioned keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provisioned {
    /// The desktop: the self-test key and, in every login state, the
    /// account's own keys.
    No,
    /// A server: the root-owned provisioned and instance-metadata keys too,
    /// in both forms. The image's builder and the instance's metadata wrote
    /// them, not the account, so the enforced form's withdrawal of
    /// owner-managed keys does not reach them.
    Server,
    /// The server plus a Git-only account with per-key forced commands.
    Forge,
    /// The server plus the mail server's account, whose keys each force the
    /// commands of one role.
    Mail,
    /// The server plus the seed keys a devbox kept, in both forms.
    Devbox,
}

impl Provisioned {
    /// The service account that takes SSH requests, and its root-owned keys.
    /// Each key forces one role.
    pub const fn role_account(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Forge => Some(("td-git", "/var/lib/td/forge-key")),
            Self::Mail => Some(("td-mta", "/var/lib/td/mail-key")),
            Self::No | Self::Server | Self::Devbox => None,
        }
    }
}

/// `td-sshd -f`'s file, in exactly td-ssh/DESIGN.md §5's subset: td-sshd refuses
/// a whole file for one keyword outside it, and the rest of the policy is
/// compiled behaviour. The caller supplies the already admitted primary account
/// name, never raw input.
pub fn config(primary_name: &str, form: Form, provisioned: Provisioned) -> String {
    let (space, kept) = match provisioned {
        Provisioned::Devbox => (" ", SSHD_DEVBOX_AUTHORIZED_KEYS),
        _ => ("", ""),
    };
    let provisioned_keys = match provisioned {
        Provisioned::No => String::new(),
        _ => format!(
            " {SSHD_PROVISIONED_AUTHORIZED_KEYS} {SSHD_METADATA_AUTHORIZED_KEYS}{space}{kept}"
        ),
    };
    let role_account = provisioned.role_account();
    let allow = match (role_account, provisioned, form) {
        (Some((name, _)), ..) => format!("AllowUsers {primary_name} td-admin {name}\n"),
        (None, Provisioned::No, _) | (None, _, Form::Enforced) => {
            format!("AllowUsers {primary_name} td-admin\n")
        }
        (None, _, Form::Ordinary) => String::new(),
    };
    let roles = role_account.map_or(String::new(), |(name, keys)| {
        format!("Match User {name}\n\tAuthorizedKeysFile {keys} .ssh/authorized_keys\n\tPermitTTY no\n\tMaxSessions 1\n")
    });
    let admin = "Match User td-admin\n\tAuthorizedKeysFile /var/lib/td-admin/authorized_keys\n\tForceCommand /bin/td-admin ssh\n\tPermitTTY no\n\tMaxSessions 1\n";
    let remote_keys = match (provisioned, form) {
        (Provisioned::No, _) | (_, Form::Ordinary) => format!(" {SSHD_USER_AUTHORIZED_KEYS}"),
        (_, Form::Enforced) => String::new(),
    };
    format!(
        "Port 22\n\
         ListenAddress 0.0.0.0\n\
         HostKey {SSHD_HOST_KEY}\n\
         AuthorizedKeysFile {SSHD_AUTHORIZED_KEYS}\n\
         PermitRootLogin no\n\
         {allow}\
         LoginGraceTime 30\n\
         MaxAuthTries 3\n\
         MaxSessions 4\n\
         {admin}{roles}\
         Match User {primary_name}\n\
         \tAuthorizedKeysFile {SSHD_SELFTEST_AUTHORIZED_KEYS}{provisioned_keys}{remote_keys}\n"
    )
}
