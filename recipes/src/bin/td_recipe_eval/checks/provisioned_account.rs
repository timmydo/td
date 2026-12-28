//! A server's provisioned primary account (td-svc/DESIGN.md §10,
//! "Profiles"): the name the primary account takes and the Ed25519 public
//! keys its root-owned `/var/lib/td/authorized-keys` admits, staged into a
//! persistent volume's seed where `td-install` stages its settings.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use td_engine::allocation::{push_str_in, Alloc};
use td_recipe::types::Step;

// Both are boot-harness sources, outside every recipe check's key
// (recipes/build.rs `HOST_CHECK_SOURCES`): strict base64 for key blobs, and
// the guest's own primary-name grammar.
#[path = "../../../../../td-encoding/src/encoding.rs"]
#[allow(dead_code, reason = "only the base64 pair serves key blobs")]
pub(crate) mod encoding;
#[path = "native_boot/enrollment.rs"]
mod enrollment;
#[path = "../../../../../td-authd/src/primary_account.rs"]
#[allow(
    dead_code,
    reason = "only the name grammar and passwd parse serve the host rule"
)]
mod primary_account;
pub(crate) use enrollment::KEY_TYPE;
#[cfg(test)]
use enrollment::MAX_COMMENT;
use enrollment::{key_blob, web_host, MAX_KEYS};

/// Seed-relative; the guest's `prepare-primary-profile` reads the first and
/// its sshd policy names the second. A live medium's seed takes the same pair
/// from its provision.
const USERNAME: &str = td_recipe::td_boot_protocol::PROVISIONED_NAME_PATH;
const AUTHORIZED_KEYS: &str = td_recipe::td_boot_protocol::PROVISIONED_KEYS_PATH;
const ADMIN_KEYS: &str = "@var/lib/td-admin/authorized_keys";
/// Seed-relative: td-firstboot's `DEVBOX_MARKER`, `/var/lib/td/devbox`.
const DEVBOX_MARKER: &str = "@var/lib/td/devbox";
/// The account forms td-firstboot reserves for sessions and applications:
/// one of these followed by decimal digits. The application and the sandbox
/// and workspace forms are the workload account ledger's.
const RESERVED_ACCOUNT_PREFIXES: &[&str] = &[
    td_engine::workload_accounts::APPLICATION_ACCOUNT_PREFIX,
    "tdb",
    "tdc",
    "tdi",
    "tdp",
    "tdv",
    td_engine::workload_accounts::WORKLOAD_ACCOUNT_PREFIX,
];

pub(crate) struct ProvisionedAccount {
    name: String,
    keys: Vec<String>,
    admin_key: Option<String>,
    pub(crate) publisher: Option<super::native_boot::server_image::Publisher>,
    forge: Option<Forge>,
    /// The operator keys and settings of a mail server (td-mta/SERVER.md).
    mail: Option<(String, String)>,
    /// Whether the volume carries the devbox marker (td-forge/DEVBOXES.md).
    devbox: bool,
}

struct Forge {
    operator: String,
    primary: String,
    backup: String,
    hosts: String,
    review: Option<String>,
    direct: bool,
}

impl ProvisionedAccount {
    /// The primary account of the system recipe `stem`, renamed `name`.
    /// `public_keys` holds `authorized_keys` public key lines; blank and `#` lines are
    /// skipped and a repeated key is kept once. At least one key is required:
    /// a server's only login is SSH.
    pub(crate) fn new(stem: &str, name: &str, public_keys: &str) -> Result<Self, String> {
        Self::with_roles(stem, name, public_keys, None, None, false)
    }

    /// An account no one holds a key for, with every setting `stem` takes but
    /// `--devbox`, a marker file that nothing composing the disk reads:
    /// what `./publish --server` composes a disk with and then deletes.
    pub(crate) fn rehearsal(stem: &str) -> Result<Self, String> {
        // 32 bytes of 7: a key's shape, whose private half nobody has.
        const KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcH";
        let mut account = Self::new(stem, "rehearsal", KEY)?;
        account.enroll_admin(KEY, false)?;
        if stem == super::native_boot::server_image::FORGE {
            account.enroll_forge(
                KEY,
                "local sha1".into(),
                "local sha1".into(),
                "local".into(),
            )?;
            account.forge_web(
                Some(
                    "review.example.invalid ops@example.invalid https://ca.invalid/directory \
                     --defer-acme"
                        .into(),
                ),
                Some("direct"),
            )?;
        }
        Ok(account)
    }

    pub(crate) fn with_roles(
        stem: &str,
        name: &str,
        public_keys: &str,
        admin: Option<&str>,
        operators: Option<&str>,
        discovered: bool,
    ) -> Result<Self, String> {
        check_name(stem, name).map_err(|error| format!("account name {name:?}: {error}"))?;
        let mut keys: Vec<String> = Vec::new();
        for (number, line) in public_keys.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            key_blob(line).map_err(|error| format!("public key line {}: {error}", number + 1))?;
            let mut key = String::new();
            append_key(&mut key, line)?;
            let blob = key.split(' ').nth(1);
            if !keys.iter().any(|kept| kept.split(' ').nth(1) == blob) {
                td_engine::allocation::push_in(&Alloc::UNLIMITED, &mut keys, key)
                    .map_err(|_| String::new())?;
            }
        }
        if keys.is_empty() {
            return Err("a server account needs at least one ssh-ed25519 public key".into());
        }
        let mut account = Self {
            name: name.to_owned(),
            keys,
            admin_key: None,
            publisher: None,
            forge: None,
            mail: None,
            devbox: false,
        };
        if let Some(admin) = admin {
            account.enroll_admin(admin, discovered)?;
        }
        if let Some(keys) = operators.filter(|_| discovered) {
            account.exclude_discovered(keys)?;
        }
        if account.keys.len() > MAX_KEYS {
            return Err(format!(
                "{} public keys exceed the {MAX_KEYS}-key bound",
                account.keys.len()
            ));
        }
        Ok(account)
    }

    pub(crate) fn enroll_admin(&mut self, text: &str, discovered: bool) -> Result<(), String> {
        let mut keys = String::new();
        role_keys(&mut keys, text, "")?;
        if discovered {
            self.exclude_discovered(&keys)?;
        }
        self.admin_key = Some(keys);
        Ok(())
    }

    // Only explicit --authorized-keys can grant a privileged key a shell.
    fn exclude_discovered(&mut self, role: &str) -> Result<(), String> {
        let mut privileged = [None; MAX_KEYS];
        for (slot, line) in privileged.iter_mut().zip(enrollment::key_lines(role)?) {
            *slot = line.split_ascii_whitespace().nth(1);
        }
        let included = |login: &String| privileged.contains(&login.split_ascii_whitespace().nth(1));
        if self.keys.iter().all(included) {
            return Err("name shared login keys explicitly with --authorized-keys".into());
        }
        self.keys.retain(|login| !included(login));
        Ok(())
    }

    pub(crate) fn enroll_forge(
        &mut self,
        key: &str,
        primary: String,
        backup: String,
        hosts: String,
    ) -> Result<(), String> {
        if self.devbox {
            return Err("a devbox is not the forge".into());
        }
        let mut operator = String::new();
        role_keys(&mut operator, key, "restrict,command=\"operator\" ")?;
        enrollment::destinations(&primary, &backup, &hosts)?;
        self.forge = Some(Forge {
            operator,
            primary,
            backup,
            hosts,
            review: None,
            direct: false,
        });
        Ok(())
    }

    pub(crate) fn forge_web(
        &mut self,
        review: Option<String>,
        listen: Option<&str>,
    ) -> Result<(), String> {
        let forge = self
            .forge
            .as_mut()
            .ok_or("enroll the operator before enabling HTTPS")?;
        let r = review.as_deref().map(web_host).transpose()?;
        forge.direct = match listen {
            None => false,
            Some("direct" | "direct\n") if r.is_some() => true,
            _ => return Err("forge listen requires 'direct' and the review origin".into()),
        };
        forge.review = review;
        Ok(())
    }

    /// `settings` is one line: host name, ACME contact, ACME directory.
    pub(crate) fn enroll_mail(&mut self, keys: &str, settings: String) -> Result<(), String> {
        if self.devbox {
            return Err("a devbox is not the mail server".into());
        }
        let mut operator = String::new();
        role_keys(&mut operator, keys, "restrict,command=\"operator\" ")?;
        // The forge's line without its last word.
        let mut line = String::new();
        append(&mut line, settings.trim_end())?;
        append(&mut line, " --defer-acme")?;
        web_host(&line).map_err(|error| {
            let own = error.trim_end_matches(" --accept-terms|--defer-acme");
            format!("mail: {own}")
        })?;
        self.mail = Some((operator, settings));
        Ok(())
    }

    /// Whether `validate_web` needs a td-https to ask.
    pub(crate) fn serves_https(&self) -> bool {
        self.forge
            .as_ref()
            .is_some_and(|forge| forge.review.is_some())
    }

    // The static executable from this deployment's source owns ACME syntax.
    // Check the review origin offline before writing the persistent volume.
    pub(crate) fn validate_web(&self, gateway: Option<&Path>) -> Result<(), String> {
        use std::process::{Command, Stdio};
        let Some(forge) = &self.forge else {
            return Ok(());
        };
        if let Some(line) = &forge.review {
            let gateway = gateway.ok_or("forge image has no HTTPS gateway")?;
            let status = Command::new(gateway)
                .env_clear()
                .stdin(Stdio::null())
                .arg("--check")
                .args(line.split(' ').take(3))
                .status()
                .map_err(|_| "could not run td-https for offline profile validation")?;
            if !status.success() {
                return Err("td-https rejected the forge profile".into());
            }
        }
        Ok(())
    }

    /// Marks the volume a devbox's (td-forge/DEVBOXES.md, "Provisioning"):
    /// its sshd policy keeps a NoCloud seed's keys and its primary account
    /// reports a push key. The forge's policy is its own.
    pub(crate) fn enroll_devbox(&mut self) -> Result<(), &'static str> {
        if self.forge.is_some() || self.mail.is_some() {
            return Err("a devbox is neither the forge nor the mail server");
        }
        self.devbox = true;
        Ok(())
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn is_devbox(&self) -> bool {
        self.devbox
    }

    /// `check_name` against the tables of a deployment this checkout did not
    /// build, whose accounts can differ from its recipe's.
    pub(crate) fn check_tables(
        &self,
        image: &str,
        passwd: &str,
        group: &str,
    ) -> Result<(), String> {
        name_is_free(image, &self.name, passwd, group)
    }

    pub(crate) fn key_count(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn admin_key(&self) -> Option<&str> {
        self.admin_key.as_deref()
    }

    /// The account as a server medium carries it for td-boot's live seed
    /// (td-install/MEDIA.md "Live boot"): the format line, `user NAME`, then
    /// one line per key.
    pub(crate) fn provision(&self) -> String {
        let mut text = format!(
            "{}{}{}\n",
            td_recipe::td_boot_protocol::PROVISION_FORMAT,
            td_recipe::td_boot_protocol::PROVISION_USER_PREFIX,
            self.name
        );
        for key in &self.keys {
            text.push_str(key);
            text.push('\n');
        }
        text
    }

    /// Writes both files under `seed`, mode 0644 in directories of mode
    /// 0755: `mkfs.btrfs --rootdir` copies modes verbatim, and the guest
    /// requires exactly these.
    pub(crate) fn stage(&self, seed: &Path) -> Result<(), String> {
        let admin_dir =
            (self.admin_key.is_some() || self.publisher.is_some()).then_some("@var/lib/td-admin");
        for directory in ["@var/lib", "@var/lib/td"].into_iter().chain(admin_dir) {
            let path = seed.join(directory);
            fs::create_dir_all(&path)
                .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o755)))
                .map_err(|error| format!("create {}: {error}", path.display()))?;
        }
        let write_line = |relative: &str, contents: &str| {
            let path = seed.join(relative);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&path)
                .and_then(|mut file| {
                    writeln!(file, "{contents}")?;
                    file.set_permissions(fs::Permissions::from_mode(0o644))
                })
                .map_err(|error| format!("write {}: {error}", path.display()))
        };
        if let Some(forge) = &self.forge {
            write_line("@var/lib/td/forge-key", &forge.operator)?;
            write_line("@var/lib/td/forge-primary", forge.primary.trim_end())?;
            write_line("@var/lib/td/forge-backup", forge.backup.trim_end())?;
            write_line("@var/lib/td/forge-hosts", forge.hosts.trim_end())?;
            if let Some(line) = &forge.review {
                write_line("@var/lib/td/forge-review", line.trim_end())?;
            }
            if forge.direct {
                write_line("@var/lib/td/forge-listen", "direct")?;
            }
        }
        if let Some((operator, settings)) = &self.mail {
            write_line("@var/lib/td/mail-key", operator)?;
            write_line("@var/lib/td/mail", settings.trim_end())?;
        }
        if self.devbox {
            write_line(DEVBOX_MARKER, "td-devbox")?;
        }
        write_line(USERNAME, &self.name)?;
        write_line(AUTHORIZED_KEYS, &self.keys.join("\n"))?;
        if let Some(key) = &self.admin_key {
            write_line(ADMIN_KEYS, key)?;
        }
        if let Some(publisher) = &self.publisher {
            publisher.stage(seed)?;
        }
        Ok(())
    }
}

/// That every key line of one file is one `new` admits, so an error can
/// name the file before files are joined.
pub(crate) fn check_keys(text: &str) -> Result<(), String> {
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if !line.is_empty() && !line.starts_with('#') {
            key_blob(line).map_err(|error| format!("line {}: {error}", number + 1))?;
        }
    }
    Ok(())
}

/// The rule td-firstboot's `check-primary-name` holds a saved name to: the
/// guest's grammar, no reserved session or application form, and no account
/// or group but the primary's own in the image's tables, read from the
/// recipe's own `/etc` writes. The guest refuses any other name at boot,
/// which would leave the image unreachable, so the host refuses it first.
fn check_name(stem: &str, name: &str) -> Result<(), String> {
    primary_account::validate_name(name).map_err(|error| error.to_string())?;
    if RESERVED_ACCOUNT_PREFIXES.iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
    }) {
        return Err("the name is reserved for a session or application account".into());
    }
    name_is_free(
        stem,
        name,
        &etc_table(stem, "passwd")?,
        &etc_table(stem, "group")?,
    )
}

/// That no account or group but the primary's own holds `name`.
fn name_is_free(image: &str, name: &str, passwd: &str, group: &str) -> Result<(), String> {
    let primary = primary_account::parse(passwd).map_err(|error| error.to_string())?;
    let taken = [passwd, group].iter().any(|table| {
        table
            .lines()
            .filter_map(|line| line.split(':').next())
            .any(|account| account == name && account != primary.name())
    });
    if taken {
        return Err(format!(
            "{image} already has an account or group named {name:?}"
        ));
    }
    Ok(())
}

/// The one `/etc/NAME` the system recipe writes into its root.
fn etc_table(stem: &str, name: &str) -> Result<String, String> {
    let recipe = td_recipe::catalog::lookup(stem).ok_or_else(|| format!("no recipe {stem}"))?;
    let path = format!("{{root}}/real-root/etc/{name}");
    let mut written = recipe.steps.iter().flatten().filter_map(|step| match step {
        Step::WriteFile {
            path: at, content, ..
        } if *at == path => Some(content.clone()),
        _ => None,
    });
    match (written.next(), written.next()) {
        (Some(table), None) => Ok(table),
        _ => Err(format!("{stem} does not write exactly one {path}")),
    }
}

fn append(out: &mut String, part: &str) -> Result<(), String> {
    push_str_in(&Alloc::UNLIMITED, out, part).map_err(|_| String::new())
}

fn role_keys(out: &mut String, text: &str, prefix: &str) -> Result<(), String> {
    for line in enrollment::key_lines(text)? {
        if !out.is_empty() {
            append(out, "\n")?;
        }
        append(out, prefix)?;
        append_key(out, line)?;
    }
    Ok(())
}

fn append_key(out: &mut String, line: &str) -> Result<(), String> {
    for (i, word) in line.split_ascii_whitespace().enumerate() {
        if i != 0 {
            append(out, " ")?;
        }
        append(out, word)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::encoding::base64;
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const STEM: &str = "server-x86-64";

    /// The host's rule refuses each name the guest's registry would: every
    /// other account and group in the image, and the reserved forms.
    #[test]
    fn the_name_rule_is_the_guests() {
        let passwd = etc_table(STEM, "passwd").unwrap();
        let group = etc_table(STEM, "group").unwrap();
        let primary = primary_account::parse(&passwd).unwrap();
        assert_eq!(check_name(STEM, primary.name()), Ok(()));
        for name in [
            "ada", "operator", "test", "tda", "tdb-1", "tdax1", "tdw", "tdwalter",
        ] {
            assert_eq!(check_name(STEM, name), Ok(()), "{name}");
        }
        let mut others = 0;
        for table in [&passwd, &group] {
            for account in table.lines().filter_map(|line| line.split(':').next()) {
                if account != primary.name() {
                    assert!(check_name(STEM, account).is_err(), "{account}");
                    others += 1;
                }
            }
        }
        assert!(others > 4, "{others}");
        for name in [
            "root", "sshd", "wheel", "tda1000", "tdb1", "tdc2", "tdi3", "tdp4", "tdv1000",
            "tdw98304", "", "Ada", "1ada",
        ] {
            assert!(check_name(STEM, name).is_err(), "{name:?}");
        }
        assert!(
            include_str!("../../../../../td-firstboot/src/principals.rs")
                .contains(r#"if ["tda", "tdb", "tdc", "tdi", "tdp", "tdv", "tdw"]"#)
        );
        assert_eq!(
            RESERVED_ACCOUNT_PREFIXES,
            ["tda", "tdb", "tdc", "tdi", "tdp", "tdv", "tdw"]
        );
        assert!(check_name("td-no-such-recipe", "ada").is_err());
    }

    /// A name this checkout's image leaves free is refused where the image
    /// it goes into has taken it.
    #[test]
    fn a_name_is_held_to_the_tables_of_the_image_it_enters() {
        let passwd = etc_table(STEM, "passwd").unwrap();
        let group = etc_table(STEM, "group").unwrap();
        let account = ProvisionedAccount::new(
            STEM,
            "ada",
            &format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[7; 32])),
        )
        .unwrap();
        assert_eq!(account.check_tables("it", &passwd, &group), Ok(()));
        let user = format!("{passwd}ada:!:981:981:Service:/run/ada:/bin/false\n");
        let members = format!("{group}ada:x:981:\n");
        for (passwd, group) in [(&user, &group), (&passwd, &members)] {
            let refused = account.check_tables("it", passwd, group).unwrap_err();
            assert!(refused.contains("it already has"), "{refused}");
        }
        assert!(account.check_tables("it", "", &group).is_err());
    }

    fn blob(kind: &str, key: &[u8]) -> String {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&u32::try_from(kind.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(kind.as_bytes());
        bytes.extend_from_slice(&u32::try_from(key.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(key);
        base64(&bytes)
    }

    #[test]
    fn ed25519_lines_are_admitted_respelled_and_deduplicated() {
        let one = blob(KEY_TYPE, &[7; 32]);
        let two = blob(KEY_TYPE, &[9; 32]);
        let account = ProvisionedAccount::new(
            STEM,
            "ada",
            &format!(
                "# keys\n\nssh-ed25519   {one}  ada@host  laptop\n{KEY_TYPE} {two}\n{KEY_TYPE} {one} again\n"
            ),
        )
        .unwrap();
        assert_eq!(account.name(), "ada");
        assert_eq!(
            account.keys,
            [
                format!("{KEY_TYPE} {one} ada@host laptop"),
                format!("{KEY_TYPE} {two}")
            ]
        );
    }

    #[test]
    fn anything_but_one_ed25519_key_a_line_is_refused() {
        let good = blob(KEY_TYPE, &[7; 32]);
        for line in [
            format!("ssh-rsa {good}"),
            format!("from=\"10.0.0.1\" {KEY_TYPE} {good}"),
            KEY_TYPE.to_string(),
            format!("{KEY_TYPE} not-base64!"),
            format!("{KEY_TYPE} {}", &good[1..]),
            format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[7; 31])),
            format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[7; 33])),
            format!("{KEY_TYPE} {}", blob("ssh-ed25518", &[7; 32])),
            format!("{KEY_TYPE} {good} tab\u{7f}"),
            format!("{KEY_TYPE} {good} caf\u{e9}"),
            format!("{KEY_TYPE} {good} {}", "x".repeat(MAX_COMMENT + 1)),
        ] {
            assert!(key_blob(&line).is_err(), "{line}");
            assert!(
                ProvisionedAccount::new(STEM, "ada", &line).is_err(),
                "{line}"
            );
        }
        assert!(key_blob(&format!("{KEY_TYPE} {good} {}", "x".repeat(MAX_COMMENT))).is_ok());
    }

    #[test]
    fn the_account_needs_a_valid_name_and_a_bounded_nonempty_key_set() {
        let line = format!("{KEY_TYPE} {}\n", blob(KEY_TYPE, &[7; 32]));
        for name in ["", "root", "Ada", "1ada", "ada smith"] {
            assert!(
                ProvisionedAccount::new(STEM, name, &line).is_err(),
                "{name:?}"
            );
        }
        assert!(ProvisionedAccount::new(STEM, "ada", "").is_err());
        assert!(ProvisionedAccount::new(STEM, "ada", "# only a comment\n").is_err());
        let many: String = (0..=MAX_KEYS)
            .map(|index| {
                let mut key = [0u8; 32];
                key[..8].copy_from_slice(&(index as u64).to_be_bytes());
                format!("{KEY_TYPE} {}\n", blob(KEY_TYPE, &key))
            })
            .collect();
        assert!(ProvisionedAccount::new(STEM, "ada", &many).is_err());
        let admin = many.lines().next().unwrap();
        assert_eq!(
            ProvisionedAccount::with_roles(STEM, "ada", &many, Some(admin), None, true)
                .unwrap()
                .key_count(),
            MAX_KEYS
        );
        assert_eq!(
            ProvisionedAccount::with_roles(STEM, "ada", &many, None, Some(admin), true)
                .unwrap()
                .key_count(),
            MAX_KEYS
        );
        let bounded: String = many
            .lines()
            .skip(1)
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(
            ProvisionedAccount::new(STEM, "ada", &bounded)
                .unwrap()
                .keys
                .len(),
            MAX_KEYS
        );
    }

    #[test]
    fn staging_writes_both_files_with_the_modes_the_guest_requires() {
        let seed = crate::test_temp::TempDir::new("td-provisioned-account").unwrap();
        fs::create_dir(seed.path().join("@var")).unwrap();
        let key = blob(KEY_TYPE, &[7; 32]);
        let mut account =
            ProvisionedAccount::new(STEM, "ada", &format!("{KEY_TYPE} {key} c\n")).unwrap();
        let admin = format!("{KEY_TYPE} {} admin", blob(KEY_TYPE, &[9; 32]));
        account
            .enroll_admin(&format!("{admin}\n{admin}"), false)
            .unwrap();
        account.stage(seed.path()).unwrap();
        let mode = |relative: &str| {
            fs::symlink_metadata(seed.path().join(relative))
                .unwrap()
                .mode()
                & 0o7777
        };
        assert_eq!(
            fs::read_to_string(seed.path().join(USERNAME)).unwrap(),
            "ada\n"
        );
        assert_eq!(
            fs::read_to_string(seed.path().join(AUTHORIZED_KEYS)).unwrap(),
            format!("{KEY_TYPE} {key} c\n")
        );
        assert_eq!(
            fs::read_to_string(seed.path().join(ADMIN_KEYS)).unwrap(),
            format!("{admin}\n")
        );
        for (relative, expected) in [
            ("@var/lib", 0o755),
            ("@var/lib/td", 0o755),
            ("@var/lib/td-admin", 0o755),
            (ADMIN_KEYS, 0o644),
            (USERNAME, 0o644),
            (AUTHORIZED_KEYS, 0o644),
        ] {
            assert_eq!(mode(relative), expected, "{relative}");
        }
        // A second stage would overwrite what an earlier writer left: refused.
        assert!(account.stage(seed.path()).is_err());
    }

    #[test]
    fn overlapping_key_lists_keep_each_forced_command_and_no_extra_logins() {
        let key = |v| format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[v; 32]));
        let keys = format!("{}\n# alt\n{} x\n{} copy\n", key(1), key(2), key(1));
        let mut account = ProvisionedAccount::with_roles(
            "forge-server-x86-64",
            "ada",
            &key(1),
            Some(&keys),
            Some(&keys),
            false,
        )
        .unwrap();
        account
            .enroll_forge(
                &keys,
                "local sha1".into(),
                "local sha1".into(),
                "local".into(),
            )
            .unwrap();
        let seed = crate::test_temp::TempDir::new("forge-shared-keys").unwrap();
        account.stage(seed.path()).unwrap();
        assert_eq!(
            fs::read_to_string(seed.path().join(AUTHORIZED_KEYS)).unwrap(),
            format!("{}\n", key(1))
        );
        assert_eq!(
            fs::read_to_string(seed.path().join(ADMIN_KEYS)).unwrap(),
            format!("{}\n{} x\n", key(1), key(2))
        );
        assert_eq!(
            fs::read_to_string(seed.path().join("@var/lib/td/forge-key")).unwrap(),
            format!(
                "restrict,command=\"operator\" {}\nrestrict,command=\"operator\" {} x\n",
                key(1),
                key(2)
            )
        );
    }

    /// The devbox marker is root-owned 0644 on the volume td-firstboot
    /// reads it from, and only where asked; the forge is never a devbox.
    #[test]
    fn devbox_enrollment_stages_the_marker() {
        let key = |v| format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[v; 32]));
        let plain = ProvisionedAccount::new("server-x86-64", "ada", &key(1)).unwrap();
        let seed = crate::test_temp::TempDir::new("devbox-plain").unwrap();
        plain.stage(seed.path()).unwrap();
        assert!(!seed.path().join(DEVBOX_MARKER).exists());
        let mut devbox = ProvisionedAccount::new("server-x86-64", "ada", &key(1)).unwrap();
        devbox.enroll_devbox().unwrap();
        let seed = crate::test_temp::TempDir::new("devbox-marked").unwrap();
        devbox.stage(seed.path()).unwrap();
        let marker = seed.path().join(DEVBOX_MARKER);
        assert_eq!(fs::read_to_string(&marker).unwrap(), "td-devbox\n");
        assert_eq!(
            fs::metadata(&marker).unwrap().permissions().mode() & 0o7777,
            0o644
        );
        let mut forge = ProvisionedAccount::new("forge-server-x86-64", "ada", &key(1)).unwrap();
        forge.enroll_admin(&key(2), false).unwrap();
        forge
            .enroll_forge(
                &key(3),
                "local sha1".into(),
                "local sha1".into(),
                format!("example {}", key(4)),
            )
            .unwrap();
        assert!(forge.enroll_devbox().is_err());
        let mut marked = ProvisionedAccount::new("forge-server-x86-64", "ada", &key(1)).unwrap();
        marked.enroll_admin(&key(2), false).unwrap();
        marked.enroll_devbox().unwrap();
        assert!(marked
            .enroll_forge(
                &key(3),
                "local sha1".into(),
                "local sha1".into(),
                format!("example {}", key(4)),
            )
            .is_err());
    }

    #[test]
    fn mail_enrollment_stages_the_operator_keys_and_the_settings() {
        let stem = "mail-server-x86-64";
        let key = |v| format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[v; 32]));
        for user in ["td-mta", "td-mta-in", "td-mta-web"] {
            assert!(ProvisionedAccount::new(stem, user, &key(1)).is_err());
        }
        let mut account = ProvisionedAccount::new(stem, "ada", &key(1)).unwrap();
        const LINE: &str = "mail.example.test ops@example.test https://ca.example.test/directory";
        for wrong in [
            "",
            "mail.example.test",
            "Mail.example.test ops@example.test https://ca.example.test/directory",
            "mail.example.test ops https://ca.example.test/directory",
            "mail.example.test ops@example.test http://ca.example.test/directory",
            "a.test b@c.test https://d.test/ --defer-acme",
            "a.test b@c.test https://d.test/\na.test b@c.test https://d.test/",
        ] {
            assert!(
                account.enroll_mail(&key(2), wrong.into()).is_err(),
                "{wrong}"
            );
        }
        assert!(account.enroll_mail("", LINE.into()).is_err());
        account.enroll_mail(&key(2), format!("{LINE}\n")).unwrap();
        assert!(account.enroll_devbox().is_err());
        let seed = crate::test_temp::TempDir::new("mail-enrollment").unwrap();
        account.stage(seed.path()).unwrap();
        for (name, text) in [
            (
                "mail-key",
                format!("restrict,command=\"operator\" {}\n", key(2)),
            ),
            ("mail", format!("{LINE}\n")),
        ] {
            let path = seed.path().join("@var/lib/td").join(name);
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o644);
        }
    }

    #[test]
    fn forge_enrollment_requires_pinned_destinations() {
        let stem = "forge-server-x86-64";
        let key = |v| format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[v; 32]));
        for user in ["td-git", "td-publish", "td-review-https"] {
            assert!(ProvisionedAccount::new(stem, user, &key(1)).is_err());
        }
        let mut account = ProvisionedAccount::new(stem, "ada", &key(1)).unwrap();
        account.enroll_admin(&key(2), false).unwrap();
        let pins = format!("example {}", key(4));
        for operator in [
            String::new(),
            "#none".into(),
            format!("{}\ninvalid", key(3)),
        ] {
            assert!(account
                .enroll_forge(
                    &operator,
                    "git@example owner/project".into(),
                    "local sha1".into(),
                    pins.clone()
                )
                .is_err());
        }
        for peer in [
            "git@other owner/project",
            "git@@example owner/project",
            "git@ owner/project",
            &format!("git@example {}", "a".repeat(1012)),
            "-option path",
            "git@example foo;id",
            "local sha1\nextra",
        ] {
            assert!(account
                .enroll_forge(&key(3), peer.into(), "local sha1".into(), pins.clone())
                .is_err());
        }
        for bad in [
            String::new(),
            format!("* {}", key(4)),
            format!(" {}", key(4)),
        ] {
            assert!(account
                .enroll_forge(&key(3), "local sha1".into(), "local sha1".into(), bad)
                .is_err());
        }
        account
            .enroll_forge(
                &key(3),
                "git@example owner/project".into(),
                "local sha1".into(),
                pins,
            )
            .unwrap();
        let seed = crate::test_temp::TempDir::new("forge-seed").unwrap();
        fs::create_dir(seed.path().join("@var")).unwrap();
        account.stage(seed.path()).unwrap();
        for path in ["@var/lib/td/forge-review", "@var/lib/td/forge-listen"] {
            assert!(!seed.path().join(path).exists());
        }
        assert_eq!(
            fs::read_to_string(seed.path().join("@var/lib/td/forge-key")).unwrap(),
            format!("restrict,command=\"operator\" {}\n", key(3))
        );
        assert_eq!(
            fs::read_to_string(seed.path().join(AUTHORIZED_KEYS)).unwrap(),
            format!("{}\n", key(1))
        );
    }

    #[test]
    fn forge_review_profile_is_opt_in() {
        use crate::checks::native_boot::server_image::{account, parse_args};
        let config = crate::test_temp::TempDir::new("forge-profile").unwrap();
        let root = config.path();
        let key = |v| format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[v; 32]));
        fs::write(root.join("operator.pub"), key(1)).unwrap();
        fs::write(root.join("primary"), "local sha1").unwrap();
        fs::write(root.join("backup"), "local sha1").unwrap();
        fs::write(root.join("known_hosts"), "local").unwrap();
        let login = root.join("login.pub");
        fs::write(&login, key(2)).unwrap();
        let options = parse_args(&[
            "--user".into(),
            "ada".into(),
            "--forge".into(),
            root.to_str().unwrap().into(),
            "--authorized-keys".into(),
            login.to_str().unwrap().into(),
        ])
        .unwrap();
        let review =
            "review.example.org ops@example.org https://ca.invalid/directory --accept-terms\n";
        for bad in [
            review.replace("https://", "http://"),
            review.replace(" --accept-terms", ""),
            review.repeat(2),
            review.replace("review.", "REVIEW."),
            review.replace("ops@", "ops\n@"),
            review.replace("ca.invalid", "user@ca.invalid"),
        ] {
            fs::write(root.join("review"), bad).unwrap();
            assert!(account(&options).is_err());
        }
        let held = review.replace("--accept-terms", "--defer-acme");
        for (r, listen) in [
            (None, None),
            (Some(review), None),
            (Some(review), Some("direct")),
            (Some(held.as_str()), Some("direct")),
            (Some(review), Some("direct\n")),
        ] {
            for (file, content) in [("review", r), ("listen", listen)] {
                let path = root.join(file);
                if let Some(text) = content {
                    fs::write(path, text).unwrap();
                } else if path.exists() {
                    fs::remove_file(path).unwrap();
                }
            }
            let seed = crate::test_temp::TempDir::new("forge-web").unwrap();
            fs::create_dir(seed.path().join("@var")).unwrap();
            let profile = account(&options).unwrap();
            if r.is_none() {
                profile.validate_web(None).unwrap();
            } else {
                assert_eq!(
                    profile.validate_web(None).unwrap_err(),
                    "forge image has no HTTPS gateway"
                );
                assert_eq!(
                    profile
                        .validate_web(Some(&root.join("missing")))
                        .unwrap_err(),
                    "could not run td-https for offline profile validation"
                );
                // The test harness rejects the gateway's --check option.
                let harness = std::env::current_exe().unwrap();
                assert_eq!(
                    profile.validate_web(Some(&harness)).unwrap_err(),
                    "td-https rejected the forge profile"
                );
            }
            profile.stage(seed.path()).unwrap();
            for (name, expected) in [
                ("@var/lib/td/forge-review", r),
                ("@var/lib/td/forge-listen", listen.map(|_| "direct\n")),
            ] {
                let file = seed.path().join(name);
                if let Some(expected) = expected {
                    assert_eq!(fs::read_to_string(&file).unwrap(), expected);
                    assert_eq!(
                        fs::metadata(file).unwrap().permissions().mode() & 0o7777,
                        0o644
                    );
                } else {
                    assert!(!file.exists());
                }
            }
            if r.is_none() {
                fs::write(root.join("listen"), "direct").unwrap();
                assert!(account(&options).is_err());
            }
        }
        for invalid in ["other", "direct\nextra", "direct\n\n"] {
            fs::write(root.join("listen"), invalid).unwrap();
            assert!(account(&options).is_err());
        }
    }

    #[test]
    fn admin_key_is_excluded_from_primary_discovery_by_blob() {
        let admin = format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[9; 32]));
        let login = format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[1; 32]));
        let mut account = ProvisionedAccount::new(STEM, "ada", &admin).unwrap();
        assert!(account.enroll_admin(&admin, true).is_err());
        let mut account =
            ProvisionedAccount::new(STEM, "ada", &format!("{admin} copy\n{login}")).unwrap();
        account.enroll_admin(&admin, false).unwrap();
        assert_eq!(account.key_count(), 2);
        account.enroll_admin(&admin, true).unwrap();
        assert_eq!(account.keys, [login.clone()]);
        let other = format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[2; 32]));
        let mut account =
            ProvisionedAccount::new(STEM, "ada", &format!("{login}\n{admin}\n{other}")).unwrap();
        account
            .exclude_discovered(&format!(
                "# {}\n{admin}\n{other}\u{a0}",
                login.split_whitespace().nth(1).unwrap()
            ))
            .unwrap();
        assert_eq!(account.keys, [login]);
    }

    /// The guest names the same paths: its sshd policy and the saved name.
    #[test]
    fn the_seed_paths_are_the_guests() {
        let policy = include_str!("../../../../../td-firstboot/src/ssh_policy.rs");
        assert!(policy.contains(&format!(
            "pub const SSHD_PROVISIONED_AUTHORIZED_KEYS: &str = \"/var{}\";",
            AUTHORIZED_KEYS.strip_prefix("@var").unwrap()
        )));
        assert!(policy.contains(&format!(
            "pub const DEVBOX_MARKER: &str = \"/var{}\";",
            DEVBOX_MARKER.strip_prefix("@var").unwrap()
        )));
        let profile = include_str!("../../../../../td-firstboot/src/primary_profile.rs");
        assert!(profile.contains(&format!(
            "self.root.join(\"var{}\")",
            USERNAME.strip_prefix("@var").unwrap()
        )));
    }
}
