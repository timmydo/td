//! A server's provisioned primary account (td-svc/DESIGN.md §10,
//! "Profiles"): the name the primary account takes and the Ed25519 public
//! keys its root-owned `/var/lib/td/authorized-keys` admits, staged into a
//! persistent volume's seed where `td-install` stages its settings.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use td_recipe::types::Step;

// Both are boot-harness sources, outside every recipe check's key
// (recipes/build.rs `HOST_CHECK_SOURCES`): strict base64 for key blobs, and
// the guest's own primary-name grammar.
#[path = "../../../../../td-encoding/src/encoding.rs"]
#[allow(dead_code, reason = "only the base64 pair serves key blobs")]
pub(crate) mod encoding;
#[path = "../../../../../td-authd/src/primary_account.rs"]
#[allow(
    dead_code,
    reason = "only the name grammar and passwd parse serve the host rule"
)]
mod primary_account;
use encoding::from_base64;

/// Seed-relative; the guest's `prepare-primary-profile` reads the first and
/// its sshd policy names the second. A live medium's seed takes the same pair
/// from its provision.
const USERNAME: &str = td_recipe::td_boot_protocol::PROVISIONED_NAME_PATH;
const AUTHORIZED_KEYS: &str = td_recipe::td_boot_protocol::PROVISIONED_KEYS_PATH;
const ADMIN_KEYS: &str = "@var/lib/td-admin/authorized_keys";
pub(crate) const KEY_TYPE: &str = "ssh-ed25519";
const MAX_KEYS: usize = 64;
const MAX_COMMENT: usize = 256;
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
    forge: Option<Forge>,
}

struct Forge {
    operator: String,
    primary: String,
    backup: String,
    hosts: String,
    public: Option<String>,
    review: Option<String>,
    direct: bool,
}

fn web_host(line: &str) -> Result<&str, String> {
    let mut words = line.strip_suffix('\n').unwrap_or(line).split(' ');
    let (Some(host), Some(email), Some(directory), Some("--accept-terms"), None) = (
        words.next(),
        words.next(),
        words.next(),
        words.next(),
        words.next(),
    ) else {
        return Err("expected HOST EMAIL DIRECTORY_URL --accept-terms".into());
    };
    if line.len() > 2047
        || [host, email, directory]
            .iter()
            .any(|field| field.is_empty() || !field.bytes().all(|b| b.is_ascii_graphic()))
        || host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|s| {
            s.is_empty()
                || s.len() > 63
                || s.starts_with('-')
                || s.ends_with('-')
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        || !email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && !domain.is_empty() && !domain.contains('@')
        })
        || !directory.strip_prefix("https://").is_some_and(|url| {
            !url.starts_with('/') && !url.is_empty() && !url.contains(['@', '#'])
        })
    {
        return Err(
            "expected a lowercase hostname, contact email and public HTTPS ACME directory".into(),
        );
    }
    Ok(host)
}

impl ProvisionedAccount {
    /// The primary account of the system recipe `stem`, renamed `name`.
    /// `public_keys` holds `authorized_keys` public key lines; blank and `#` lines are
    /// skipped and a repeated key is kept once. At least one key is required:
    /// a server's only login is SSH.
    pub(crate) fn new(stem: &str, name: &str, public_keys: &str) -> Result<Self, String> {
        Self::with_admin(stem, name, public_keys, None, false)
    }

    pub(crate) fn with_admin(
        stem: &str,
        name: &str,
        public_keys: &str,
        admin: Option<&str>,
        discovered: bool,
    ) -> Result<Self, String> {
        check_name(stem, name).map_err(|error| format!("account name {name:?}: {error}"))?;
        let mut keys: Vec<String> = Vec::new();
        for (number, line) in public_keys.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let key = parse_key(line)
                .map_err(|error| format!("public key line {}: {error}", number + 1))?;
            let blob = key.split(' ').nth(1);
            if !keys.iter().any(|kept| kept.split(' ').nth(1) == blob) {
                keys.push(key);
            }
        }
        if keys.is_empty() {
            return Err("a server account needs at least one ssh-ed25519 public key".into());
        }
        let mut account = Self {
            name: name.to_owned(),
            keys,
            admin_key: None,
            forge: None,
        };
        if let Some(admin) = admin {
            account.enroll_admin(admin, discovered)?;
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
        let mut lines = text.lines();
        let line = lines.next().ok_or("empty admin public key")?;
        if lines.next().is_some() {
            return Err("expected one admin public key line".into());
        }
        let key = parse_key(line)?;
        let blob = key.split(' ').nth(1);
        let is_login_key = |login: &String| login.split(' ').nth(1) == blob;
        if self.keys.iter().any(is_login_key) {
            if !discovered || self.keys.len() == 1 {
                return Err("supply a separate primary login key with --authorized-keys".into());
            }
            self.keys.retain(|login| !is_login_key(login));
        }
        self.admin_key = Some(key);
        Ok(())
    }

    pub(crate) fn enroll_forge(
        &mut self,
        key: &str,
        primary: String,
        backup: String,
        hosts: String,
    ) -> Result<(), String> {
        let mut lines = key.lines();
        let key = parse_key(lines.next().ok_or("empty forge key")?)?;
        if lines.next().is_some()
            || self
                .keys
                .iter()
                .chain(self.admin_key.iter())
                .any(|k| k.split(' ').nth(1) == key.split(' ').nth(1))
        {
            return Err("supply a single separate forge operator public key".into());
        }
        let safe = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        let valid = |name: &str| {
            name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.bytes().all(safe)
        };
        for peer in [&primary, &backup] {
            if peer.trim_end().len() >= 1024
                || peer.lines().count() != 1
                || !peer.trim_end().is_ascii()
            {
                return Err("expected one forge destination per file".into());
            }
            if matches!(peer.trim_end(), "local sha1" | "local sha256") {
                continue;
            }
            let (remote, repo) = peer
                .trim_end()
                .split_once(' ')
                .ok_or("expected HOST REPOSITORY")?;
            let host = match remote.split_once('@') {
                Some((user, host)) if valid(user) => host,
                Some(_) => return Err("invalid SSH user".into()),
                None => remote,
            };
            if !valid(host)
                || repo.is_empty()
                || repo.starts_with('-')
                || !repo.bytes().all(|b| safe(b) || b == b'/')
                || !hosts.lines().any(|line| {
                    line.split_once(' ')
                        .is_some_and(|(name, key)| name == host && parse_key(key).is_ok())
                })
            {
                return Err("expected a pinned SSH peer and a literal repository path".into());
            }
        }
        if hosts.is_empty() {
            return Err("missing forge host pins".into());
        }
        if hosts.trim_end() != "local" {
            for line in hosts.lines() {
                let (host, key) = line
                    .split_once(' ')
                    .ok_or("expected HOST ssh-ed25519 KEY")?;
                if !valid(host) {
                    return Err("invalid pinned hostname".into());
                }
                parse_key(key)?;
            }
        }
        let operator = td_engine::allocation::format_in(
            &td_engine::allocation::Alloc::UNLIMITED,
            format_args!("restrict,command=\"operator\" {key}"),
        )
        .map_err(|_| String::new())?;
        self.forge = Some(Forge {
            operator,
            primary,
            backup,
            hosts,
            public: None,
            review: None,
            direct: false,
        });
        Ok(())
    }

    pub(crate) fn forge_web(
        &mut self,
        public: Option<String>,
        review: Option<String>,
        listen: Option<&str>,
    ) -> Result<(), String> {
        let forge = self
            .forge
            .as_mut()
            .ok_or("enroll the operator before enabling HTTPS")?;
        let p = public.as_deref().map(web_host).transpose()?;
        let r = review.as_deref().map(web_host).transpose()?;
        if p.is_some() && p == r {
            return Err("public and private forge hosts must differ".into());
        }
        forge.direct = match listen {
            None => false,
            Some("direct" | "direct\n") if p.is_some() && r.is_some() => true,
            _ => return Err("forge listen requires 'direct' and both public and review".into()),
        };
        forge.public = public;
        forge.review = review;
        Ok(())
    }

    // The static executable from this deployment owns ACME syntax.
    // Check both origins offline before writing the persistent volume.
    pub(crate) fn validate_web(&self, gateway: Option<&Path>) -> Result<(), String> {
        use std::process::{Command, Stdio};
        let Some(forge) = &self.forge else {
            return Ok(());
        };
        for line in [&forge.public, &forge.review].into_iter().flatten() {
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

    pub(crate) fn name(&self) -> &str {
        &self.name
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
        let admin_dir = self.admin_key.as_ref().map(|_| "@var/lib/td-admin");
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
            if let Some(line) = &forge.public {
                write_line("@var/lib/td/forge-public", line.trim_end())?;
            }
            if let Some(line) = &forge.review {
                write_line("@var/lib/td/forge-review", line.trim_end())?;
            }
            if forge.direct {
                write_line("@var/lib/td/forge-listen", "direct")?;
            }
        }
        write_line(USERNAME, &self.name)?;
        write_line(AUTHORIZED_KEYS, &self.keys.join("\n"))?;
        if let Some(key) = &self.admin_key {
            write_line(ADMIN_KEYS, key)?;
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
            parse_key(line).map_err(|error| format!("line {}: {error}", number + 1))?;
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
    let passwd = etc_table(stem, "passwd")?;
    let primary = primary_account::parse(&passwd).map_err(|error| error.to_string())?;
    let taken = [passwd, etc_table(stem, "group")?].iter().any(|table| {
        table
            .lines()
            .filter_map(|line| line.split(':').next())
            .any(|account| account == name && account != primary.name())
    });
    if taken {
        return Err(format!(
            "{stem} already has an account or group of that name"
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

/// One `ssh-ed25519 BASE64 [comment]` line, re-spelled with single spaces.
/// The blob must be exactly the RFC 8709 public key encoding; options,
/// other key types and control characters are refused.
fn parse_key(line: &str) -> Result<String, String> {
    let mut fields = line.split_ascii_whitespace();
    let kind = fields.next().unwrap_or_default();
    if kind != KEY_TYPE {
        return Err(format!(
            "only {KEY_TYPE} keys are admitted (td-sshd knows no other), and a \
             line may carry no options; found {:?}",
            kind.chars().take(32).collect::<String>()
        ));
    }
    let blob = fields.next().ok_or("the key has no base64 blob")?;
    let bytes = from_base64(blob).ok_or("the key blob is not canonical base64")?;
    let mut expected = Vec::with_capacity(51);
    expected.extend_from_slice(&11u32.to_be_bytes());
    expected.extend_from_slice(KEY_TYPE.as_bytes());
    expected.extend_from_slice(&32u32.to_be_bytes());
    if bytes.len() != 51 || bytes.get(..19) != Some(expected.as_slice()) {
        return Err(format!(
            "the key blob is not one {KEY_TYPE} public key (51 bytes)"
        ));
    }
    let comment = fields.collect::<Vec<_>>().join(" ");
    if comment.len() > MAX_COMMENT || !comment.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return Err(format!(
            "the key comment must be printable ASCII of at most {MAX_COMMENT} bytes"
        ));
    }
    Ok(if comment.is_empty() {
        format!("{KEY_TYPE} {blob}")
    } else {
        format!("{KEY_TYPE} {blob} {comment}")
    })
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
            assert!(parse_key(&line).is_err(), "{line}");
            assert!(
                ProvisionedAccount::new(STEM, "ada", &line).is_err(),
                "{line}"
            );
        }
        assert!(parse_key(&format!("{KEY_TYPE} {good} {}", "x".repeat(MAX_COMMENT))).is_ok());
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
            ProvisionedAccount::with_admin(STEM, "ada", &many, Some(admin), true)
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
        assert!(account
            .enroll_admin(&format!("{admin}\n{admin}"), false)
            .is_err());
        account.enroll_admin(&admin, false).unwrap();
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
    fn forge_enrollment_separates_authority_and_requires_pinned_destinations() {
        let stem = "forge-server-x86-64";
        let key = |v| format!("{KEY_TYPE} {}", blob(KEY_TYPE, &[v; 32]));
        for user in [
            "td-git",
            "td-publish",
            "td-https",
            "td-review-https",
            "td-route",
            "td-public",
        ] {
            assert!(ProvisionedAccount::new(stem, user, &key(1)).is_err());
        }
        let mut account = ProvisionedAccount::new(stem, "ada", &key(1)).unwrap();
        account.enroll_admin(&key(2), false).unwrap();
        let pins = format!("example {}", key(4));
        for operator in [key(1), key(2), format!("{}\n{}", key(3), key(4))] {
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
        for path in ["@var/lib/td/forge-public", "@var/lib/td/forge-review"] {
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
    fn forge_web_profiles_are_opt_in_per_origin() {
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
        let public =
            "forge.example.org ops@example.org https://ca.invalid/directory --accept-terms\n";
        let review = public.replace("forge.example.org", "review.example.org");
        for bad in [
            public.replace("https://", "http://"),
            public.replace(" --accept-terms", ""),
            public.repeat(2),
            public.replace("forge.", "FORGE."),
            public.replace("ops@", "ops\n@"),
            public.replace("ca.invalid", "user@ca.invalid"),
        ] {
            fs::write(root.join("public"), bad).unwrap();
            assert!(account(&options).is_err());
        }
        fs::write(root.join("public"), public).unwrap();
        fs::write(root.join("review"), public).unwrap();
        assert!(account(&options).is_err());
        for (p, r, listen) in [
            (None, None, None),
            (Some(public), None, None),
            (None, Some(review.as_str()), None),
            (Some(public), Some(review.as_str()), None),
            (Some(public), Some(review.as_str()), Some("direct")),
            (Some(public), Some(review.as_str()), Some("direct\n")),
        ] {
            for (file, content) in [("public", p), ("review", r), ("listen", listen)] {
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
            if p.is_none() && r.is_none() {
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
                ("@var/lib/td/forge-public", p),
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
            if p.is_none() || r.is_none() {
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
        assert!(account.enroll_admin(&admin, false).is_err());
        account.enroll_admin(&admin, true).unwrap();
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
        let profile = include_str!("../../../../../td-firstboot/src/primary_profile.rs");
        assert!(profile.contains(&format!(
            "self.root.join(\"var{}\")",
            USERNAME.strip_prefix("@var").unwrap()
        )));
    }
}
