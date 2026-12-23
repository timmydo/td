//! Canonical deployment identities; names never allocate Unix credentials.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[allow(
    dead_code,
    clippy::duplicate_mod,
    reason = "firstboot shares live primary lookup and preflight parsing; authd also embeds these validators"
)]
#[path = "../../td-authd/src/primary_account.rs"]
pub(crate) mod primary_account;
#[path = "../../engine/src/principals.rs"]
mod table;
use table::decimal;
pub(crate) use table::{Registry, MAX_BYTES};

pub(crate) fn application_home(uid: u32) -> PathBuf {
    Path::new("/var/lib/td/applications").join(uid.to_string())
}

// The ledger's accounts come from the ledger, so no passwd or group entry
// may take a workload account name form or hold a uid it allocates.
use crate::workload_accounts::{ledger_account_name, BROWSER_KEY_GID, LEDGER_UIDS, RENDER_GID};
pub(crate) use crate::workload_accounts::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};

const TABLE_NAME: &str = "td-principals.tsv";

fn root_directory(path: &Path, owner: Option<(u32, u32)>) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(path)
        .map_err(|error| format!("open principal configuration directory: {error}"))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_dir()
        || owner.is_some_and(|owner| owner != (metadata.uid(), metadata.gid()))
        || metadata.mode() & 0o022 != 0
    {
        return Err(
            "principal configuration directories have inconsistent ownership or other writers"
                .into(),
        );
    }
    Ok(file)
}

fn etc_directory(root: &Path, owner: Option<(u32, u32)>) -> Result<File, String> {
    let root = root_directory(root, owner)?;
    let metadata = root.metadata().map_err(|error| error.to_string())?;
    root_directory(
        Path::new(&format!("/proc/self/fd/{}/etc", root.as_raw_fd())),
        Some((metadata.uid(), metadata.gid())),
    )
}

fn read_root_file(etc: &File, name: &str, mode: Option<u32>) -> Result<String, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(format!("/proc/self/fd/{}/{name}", etc.as_raw_fd()))
        .map_err(|error| format!("open principal configuration {name}: {error}"))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    let owner = etc.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != owner.uid()
        || metadata.gid() != owner.gid()
        || metadata.mode() & 0o022 != 0
        || metadata.mode() & 0o7000 != 0
        || mode.is_some_and(|mode| metadata.mode() & 0o7777 != mode)
        || metadata.nlink() != 1
        || metadata.len() > MAX_BYTES as u64
    {
        return Err(format!(
            "{name} must be one bounded consistently owned regular file with the required mode"
        ));
    }
    let mut text = String::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("read principal configuration {name}: {error}"))?;
    if text.len() > MAX_BYTES {
        return Err("principal configuration grew beyond its bound".into());
    }
    Ok(text)
}

pub(crate) fn check_deployment(root: &Path) -> Result<Registry, String> {
    let etc = etc_directory(root, None)?;
    let registry = Registry::parse(&read_root_file(&etc, TABLE_NAME, Some(0o444))?)?;
    registry.verify_retained_accounts(
        &registry,
        &read_root_file(&etc, "passwd", None)?,
        &read_root_file(&etc, "group", None)?,
    )?;
    Ok(registry)
}

/// Read-only admission against a caller-supplied, already verified deployment.
pub(crate) fn check_primary_name(root: &Path, name: &str) -> Result<(), String> {
    primary_account::validate_name(name).map_err(|error| error.to_string())?;
    let etc = etc_directory(root, None)?;
    let registry = Registry::parse(&read_root_file(&etc, TABLE_NAME, Some(0o444))?)?;
    registry.check_primary_name(
        &read_root_file(&etc, "passwd", Some(0o644))?,
        &read_root_file(&etc, "group", Some(0o644))?,
        name,
    )
}

/// Admit the complete root-owned account set before early home preparation.
pub(crate) fn primary_in_root(root: &Path) -> Result<primary_account::PrimaryAccount, String> {
    let etc = etc_directory(root, Some((0, 0)))?;
    let passwd = read_root_file(&etc, "passwd", Some(0o644))?;
    let primary = primary_account::parse(&passwd).map_err(|error| error.to_string())?;
    let registry = Registry::parse(&read_root_file(&etc, TABLE_NAME, Some(0o444))?)?;
    registry.check_primary_name(
        &passwd,
        &read_root_file(&etc, "group", Some(0o644))?,
        primary.name(),
    )?;
    Ok(primary)
}

/// Prepare account data only; the caller owns deployment verification and activation.
pub(crate) fn stage_primary_name(root: &Path, name: &str, output: &Path) -> Result<(), String> {
    primary_account::validate_name(name).map_err(|error| error.to_string())?;
    stage_tables(root, &selected_tables(root, Some(name))?, output)
}

/// A deployment's account tables as boot would publish them: its
/// principal table, and its passwd and group with the primary account
/// renamed to the selected name, if any.
pub(crate) struct SelectedTables {
    pub(crate) registry: Registry,
    table: String,
    pub(crate) passwd: String,
    pub(crate) group: String,
    /// The primary account in `passwd`.
    pub(crate) primary: primary_account::PrimaryAccount,
}

impl SelectedTables {
    /// The complete admission these tables must pass, with `passwd` and
    /// `group` in place of their own.
    pub(crate) fn admit(&self, passwd: &str, group: &str) -> Result<(), String> {
        self.registry
            .check_primary_name(passwd, group, self.primary.name())
    }
}

/// ROOT's tables, the primary renamed to `name` when one is selected,
/// admitted whole.
pub(crate) fn selected_tables(root: &Path, name: Option<&str>) -> Result<SelectedTables, String> {
    let etc = etc_directory(root, None)?;
    let table = read_root_file(&etc, TABLE_NAME, Some(0o444))?;
    let registry = Registry::parse(&table)?;
    let passwd = read_root_file(&etc, "passwd", Some(0o644))?;
    let group = read_root_file(&etc, "group", Some(0o644))?;
    let (passwd, group) = match name {
        Some(name) => {
            let tables = rename_primary_tables(&registry, &passwd, &group, name)?;
            (tables.passwd, tables.group)
        }
        None => (passwd, group),
    };
    let primary = primary_account::parse(&passwd).map_err(|error| error.to_string())?;
    let tables = SelectedTables {
        registry,
        table,
        passwd,
        group,
        primary,
    };
    tables.admit(&tables.passwd, &tables.group)?;
    Ok(tables)
}

/// Stage `tables` in a new private OUTPUT, as `stage-primary-name` does.
pub(crate) fn stage_tables(
    root: &Path,
    tables: &SelectedTables,
    output: &Path,
) -> Result<(), String> {
    tables.admit(&tables.passwd, &tables.group)?;
    let etc = etc_directory(root, None)?;
    let owner = etc.metadata().map_err(|error| error.to_string())?;
    let table = tables.table.as_str();
    let leaf = output
        .file_name()
        .ok_or("account staging output needs a directory name")?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = root_directory(parent, Some((owner.uid(), owner.gid())))?;
    let destination = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(leaf);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&destination)
        .map_err(|error| format!("create new account staging directory: {error}"))?;
    // The pinned parent excludes other writers; restore owner access before open.
    std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("set private account staging mode: {error}"))?;
    let destination = root_directory(&destination, Some((owner.uid(), owner.gid())))?;
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", destination.as_raw_fd()));
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(pinned.join("etc"))
        .map_err(|error| format!("create staged account directory: {error}"))?;
    std::fs::set_permissions(pinned.join("etc"), std::fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("set staged account directory mode: {error}"))?;
    let staged = root_directory(&pinned.join("etc"), Some((owner.uid(), owner.gid())))?;
    for (file_name, contents, mode) in [
        (TABLE_NAME, table, 0o444),
        ("passwd", tables.passwd.as_str(), 0o644),
        ("group", tables.group.as_str(), 0o644),
    ] {
        let path = format!("/proc/self/fd/{}/{file_name}", staged.as_raw_fd());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .mode(mode)
            .open(path)
            .map_err(|error| format!("create staged {file_name}: {error}"))?;
        file.write_all(contents.as_bytes())
            .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(mode)))
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("write staged {file_name}: {error}"))?;
    }
    staged
        .sync_all()
        .and_then(|()| destination.sync_all())
        .and_then(|()| parent.sync_all())
        .map_err(|error| format!("sync staged account tables: {error}"))
}

struct PrimaryTables {
    passwd: String,
    group: String,
}

fn append_account_row(output: &mut String, fields: &[&str]) -> Result<(), String> {
    let row = fields.join(":");
    if output.len().saturating_add(row.len()).saturating_add(1) > MAX_BYTES {
        return Err("renamed account table exceeds its bound".into());
    }
    output.push_str(&row);
    output.push('\n');
    Ok(())
}

fn rename_primary_tables(
    registry: &Registry,
    passwd: &str,
    group: &str,
    name: &str,
) -> Result<PrimaryTables, String> {
    registry.check_primary_name(passwd, group, name)?;
    let primary = primary_account::parse(passwd).map_err(|error| error.to_string())?;
    let home = format!("/home/{name}");
    let mut result = PrimaryTables {
        passwd: String::new(),
        group: String::new(),
    };
    for row in account_rows(passwd)? {
        let [account, password, uid, gid, comment, old_home, shell] = row.as_slice() else {
            return Err("invalid primary-name passwd row".into());
        };
        let (account, home) = if *account == primary.name() {
            (name, home.as_str())
        } else {
            (*account, *old_home)
        };
        append_account_row(
            &mut result.passwd,
            &[account, password, uid, gid, comment, home, shell],
        )?;
    }
    for row in account_rows(group)? {
        let [account, password, gid, members] = row.as_slice() else {
            return Err("invalid primary-name group row".into());
        };
        let account = if *account == primary.name() {
            name
        } else {
            *account
        };
        let members = members
            .split(',')
            .map(|member| {
                if member == primary.name() {
                    name
                } else {
                    member
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        append_account_row(&mut result.group, &[account, password, gid, &members])?;
    }
    registry.check_primary_name(&result.passwd, &result.group, name)?;
    Ok(result)
}

fn account_rows(text: &str) -> Result<Vec<Vec<&str>>, String> {
    if text.len() > MAX_BYTES || !text.ends_with('\n') || text.contains('\0') || text.contains('\r')
    {
        return Err("account table is not bounded canonical lines".into());
    }
    Ok(text
        .split_terminator('\n')
        .map(|row| row.split(':').take(10).collect())
        .collect())
}

/// The installed passwd and group, as published.
pub(crate) fn installed_tables() -> Result<(String, String), String> {
    let etc = etc_directory(Path::new("/"), Some((0, 0)))?;
    Ok((
        read_root_file(&etc, "passwd", None)?,
        read_root_file(&etc, "group", None)?,
    ))
}

/// ROOT's published passwd, which `owner` owns.
pub(crate) fn published_passwd(root: &Path, owner: (u32, u32)) -> Result<String, String> {
    read_root_file(&etc_directory(root, Some(owner))?, "passwd", Some(0o644))
}

/// Every uid and gid the installed passwd and group name, which an
/// allocated workload account must not take.
pub(crate) fn installed_ids() -> Result<BTreeSet<u32>, String> {
    let etc = etc_directory(Path::new("/"), Some((0, 0)))?;
    account_ids(
        &read_root_file(&etc, "passwd", None)?,
        &read_root_file(&etc, "group", None)?,
    )
}

/// The uids and gids `passwd` assigns and the gids `group` does.
fn account_ids(passwd: &str, group: &str) -> Result<BTreeSet<u32>, String> {
    let mut ids = BTreeSet::new();
    for (table, columns) in [(passwd, &[2, 3][..]), (group, &[2][..])] {
        for row in account_rows(table)? {
            for column in columns {
                let id = row.get(*column).ok_or("account row lacks its id")?;
                ids.insert(decimal(id, 0..=u32::MAX)?);
            }
        }
    }
    Ok(ids)
}

impl Registry {
    pub(crate) fn check_primary_name(
        &self,
        passwd: &str,
        group: &str,
        name: &str,
    ) -> Result<(), String> {
        primary_account::validate_name(name).map_err(|error| error.to_string())?;
        let primary = primary_account::parse(passwd).map_err(|error| error.to_string())?;
        self.verify_retained_accounts(self, passwd, group)?;
        if ["tda", "tdb", "tdc", "tdi", "tdp", "tdv", "tdw"]
            .iter()
            .any(|prefix| {
                name.strip_prefix(prefix).is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            || self
                .account_names()
                .values()
                .any(|reserved| reserved == name)
        {
            return Err("primary name is reserved for a service or application".into());
        }
        let mut names = BTreeSet::new();
        for row in account_rows(passwd)? {
            let [account, ..] = row.as_slice() else {
                return Err("missing account name".into());
            };
            if *account == name && *account != primary.name() {
                return Err("primary name conflicts with another account".into());
            }
            names.insert(*account);
        }
        let mut primary_group = false;
        let primary_gid = primary_account::UID.to_string();
        for row in account_rows(group)? {
            let [account, "x", gid, members] = row.as_slice() else {
                return Err("invalid primary-name group row".into());
            };
            if *gid == primary_gid {
                if *account != primary.name() {
                    return Err("human primary group must have the human account name".into());
                }
                primary_group = true;
            } else if *account == primary.name() {
                return Err("deployment primary name belongs to another group".into());
            } else if *account == name {
                return Err("proposed primary name conflicts with another group".into());
            }
            // A currently unresolved member must not acquire authority by rename.
            let mut seen = BTreeSet::new();
            if !members.is_empty()
                && members
                    .split(',')
                    .any(|member| !names.contains(member) || !seen.insert(member))
            {
                return Err("group contains an unknown or duplicate account member".into());
            }
        }
        if !primary_group {
            return Err("human account lacks its named primary group".into());
        }
        Ok(())
    }

    pub fn verify_launch_session(
        &self,
        user: &str,
        owner: u32,
        compositor: u32,
    ) -> Result<(), String> {
        let etc = etc_directory(Path::new("/"), Some((0, 0)))?;
        self.launch_session(
            user,
            owner,
            compositor,
            &read_root_file(&etc, "passwd", None)?,
        )
    }

    fn launch_session(
        &self,
        user: &str,
        owner: u32,
        compositor: u32,
        passwd: &str,
    ) -> Result<(), String> {
        if !self
            .session(owner)
            .is_some_and(|session| session.compositor == compositor)
        {
            return Err("launch compositor does not own this session".into());
        }
        let mut found = false;
        for row in account_rows(passwd)? {
            let [name, _, uid, gid, _, _, _] = row.as_slice() else {
                let name: String = row
                    .first()
                    .copied()
                    .unwrap_or("<missing name>")
                    .chars()
                    .take(32)
                    .collect();
                return Err(format!("invalid launch account record for {name:?}"));
            };
            if *name == user {
                if found
                    || decimal(uid, 1000..=65533)? != owner
                    || decimal(gid, 1000..=65533)? != owner
                {
                    return Err("launch account has the wrong identity".into());
                }
                found = true;
            }
        }
        if !found {
            return Err("launch account is absent".into());
        }
        Ok(())
    }

    pub fn load() -> Result<Self, String> {
        Self::parse(&read_root_file(
            &etc_directory(Path::new("/"), Some((0, 0)))?,
            TABLE_NAME,
            Some(0o444),
        )?)
    }

    pub fn verify_installed_accounts(&self, active: &Self) -> Result<(), String> {
        let etc = etc_directory(Path::new("/"), Some((0, 0)))?;
        self.verify_retained_accounts(
            active,
            &read_root_file(&etc, "passwd", None)?,
            &read_root_file(&etc, "group", None)?,
        )
    }

    fn account_names(&self) -> BTreeMap<u32, String> {
        let mut names = BTreeMap::new();
        for session in self.sessions() {
            for (uid, role) in [
                (session.compositor, "c"),
                (session.broker, "b"),
                (session.portal, "p"),
            ] {
                names.insert(uid, format!("td{role}{}", session.owner));
            }
        }
        for (owner, uid) in self.notebooks() {
            names.insert(uid, format!("tdv{owner}"));
        }
        names
    }

    /// Whether an account or group entry speaks for a workload account: a
    /// ledger account name form, an id the ledger allocates from, or a retained
    /// application reservation's uid. Workload accounts come from the
    /// ledger, so passwd and group carry none.
    fn workload_entry(&self, name: &str, ids: [u32; 2]) -> bool {
        ledger_account_name(name)
            || ids.into_iter().any(|id| {
                LEDGER_UIDS.contains(&id)
                    || self.applications().any(|application| application.uid == id)
            })
    }

    #[cfg(test)]
    pub(crate) fn verify_accounts(&self, passwd: &str, group: &str) -> Result<(), String> {
        self.verify_retained_accounts(self, passwd, group)
    }

    fn verify_retained_accounts(
        &self,
        active: &Self,
        passwd: &str,
        group: &str,
    ) -> Result<(), String> {
        let names = self.account_names();
        let mut seen_uids = BTreeSet::new();
        let mut seen_names = BTreeSet::new();
        let mut present = BTreeSet::new();
        for row in account_rows(passwd)? {
            let [name, password, uid, gid, _, _, shell] = row.as_slice() else {
                return Err("invalid principal passwd row".into());
            };
            let uid = decimal(uid, 0..=u32::MAX)?;
            let gid = decimal(gid, 0..=u32::MAX)?;
            if matches!(gid, RENDER_GID | BROWSER_KEY_GID) || self.workload_entry(name, [uid, gid])
            {
                return Err(
                    "an account takes a workload account's name or id or the render group or security key group".into(),
                );
            }
            if !seen_uids.insert(uid) || !seen_names.insert(*name) {
                return Err("ambiguous account name or uid".into());
            }
            if let Some(expected) = names.get(&uid) {
                if expected != name || gid != uid || *shell != "/bin/false" {
                    return Err("reserved principal uid belongs to another account".into());
                }
                if *password != "!td-service" {
                    return Err("principal account permits human login".into());
                }
                present.insert(*name);
            } else if names.values().any(|expected| expected == name) || names.contains_key(&gid) {
                return Err("another account claims a reserved principal name or gid".into());
            }
        }
        if active
            .sessions()
            .any(|session| !seen_uids.contains(&session.owner))
        {
            return Err("principal session has no human account".into());
        }
        if active.notebooks().any(|(_, uid)| !seen_uids.contains(&uid)) {
            return Err("active notebook service has no reserved account".into());
        }
        let mut seen_gids = BTreeSet::new();
        let mut group_names = BTreeSet::new();
        for row in account_rows(group)? {
            let [name, "x", gid, members] = row.as_slice() else {
                return Err("invalid principal group row".into());
            };
            let gid = decimal(gid, 0..=u32::MAX)?;
            if matches!(gid, RENDER_GID | BROWSER_KEY_GID)
                || self.workload_entry(name, [gid, gid])
                || members.split(',').any(ledger_account_name)
            {
                return Err(
                    "a group takes or admits a workload account or takes the render group or security key group".into(),
                );
            }
            if !seen_gids.insert(gid) || !group_names.insert(*name) {
                return Err("ambiguous group name or gid".into());
            }
            if let Some(expected) = names.get(&gid) {
                if expected != name || !members.is_empty() {
                    return Err("reserved principal group has another name or members".into());
                }
            } else if names.values().any(|expected| expected == name) {
                return Err("another group claims a reserved principal name".into());
            }
            if members
                .split(',')
                .any(|member| names.values().any(|expected| expected == member))
            {
                return Err("principal account has supplementary group authority".into());
            }
        }
        if present.iter().any(|name| !group_names.contains(name)) {
            return Err("principal account lacks its canonical primary group".into());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "principals_tests.rs"]
mod tests;
