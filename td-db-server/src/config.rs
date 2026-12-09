//! The serving process's configuration (DESIGN.md §16, "Process"): one
//! `key value...` setting a line, `#` comments and blank lines ignored,
//! every key at most once but `role`, unknown keys and values out of
//! range refused with their line. Parsed without allocating.

use td_db::blob::MAX_UPLOADS;

/// Roles a configuration may name: the schema's limit (DESIGN.md §18).
pub const ROLES_MAX: usize = 16;
/// A role's name: a schema identifier.
pub const NAME_MAX: usize = 64;
/// The configuration file's bound.
pub const FILE_MAX: u64 = 64 << 10;
/// Role connection slots: with the admin's two, each holding two reader
/// slots, and the four beside them, the engine's 1,024 readers suffice
/// (DESIGN.md §18).
pub const CONNECTIONS_MAX: u32 = 508;
/// The admin's slots, beside the roles' (DESIGN.md §16).
pub const ADMIN_SLOTS: u32 = 2;
// Only an admin slot holds a checkpoint, one at a time (DESIGN.md §17).
const _: () = assert!(ADMIN_SLOTS as usize <= td_db::db::MAX_HOLDS);
/// The name of the admin's socket directory, which no role may take.
pub const ADMIN: &str = "admin";
/// Executors serving queries when the configuration names none: the
/// connections, at most this many.
pub const EXECUTORS_DEFAULT: u32 = 16;
/// Uploads and unlinked tickets a connection may hold, and a role, by
/// default; the store's are 16 (DESIGN.md §11).
pub const UPLOADS_PER_CONNECTION: u32 = 2;
pub const UPLOADS_PER_ROLE: u32 = 4;

/// One role's socket and slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Role {
    name: [u8; NAME_MAX],
    name_len: u8,
    /// The group its socket and directory belong to.
    pub gid: u32,
    /// Slots held for it whatever the other roles use.
    pub reserve: u32,
    /// Slots it may hold at most.
    pub quota: u32,
    /// How long its connection may idle outside a snapshot.
    pub idle_ms: u32,
    /// Uploads and unlinked tickets its connections may hold together.
    pub uploads: u32,
    /// Pooled executors its queries may hold at once, and those held
    /// for it whatever the other roles use.
    pub executors: u32,
    pub executor_reserve: u32,
}

impl Role {
    pub fn name(&self) -> &str {
        let b = self
            .name
            .get(..usize::from(self.name_len))
            .unwrap_or_default();
        std::str::from_utf8(b).unwrap_or_default()
    }
}

const EMPTY_ROLE: Role = Role {
    name: [0; NAME_MAX],
    name_len: 0,
    gid: 0,
    reserve: 0,
    quota: 0,
    idle_ms: 0,
    uploads: 0,
    executors: UNSET,
    executor_reserve: UNSET,
};

/// A role setting `check` defaults.
const UNSET: u32 = u32::MAX;

/// The longest directory path a setting names.
pub const DIR_MAX: usize = 512;

/// Whether byte `c` ends a word of the configuration: ASCII whitespace
/// or control, or `#`, which begins a comment.
pub(crate) fn ends_word(c: u8) -> bool {
    c.is_ascii_whitespace() || c.is_ascii_control() || c == b'#'
}

/// Whether `b` is one word as [`Config::parse`] reads one: UTF-8, not
/// empty, and no byte that ends a word. Whatever names a directory the
/// configuration can name is one, and so prints as one token in
/// `Stats`.
pub fn is_word(b: &[u8]) -> bool {
    !b.is_empty() && std::str::from_utf8(b).is_ok() && !b.iter().copied().any(ends_word)
}

/// A directory a setting names, held without allocating: one
/// `archive::parent_path` admits, as `archive-enable` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dir {
    b: [u8; DIR_MAX],
    n: u16,
}

impl Dir {
    fn of(v: &str) -> Option<Self> {
        let b = v.as_bytes();
        if !crate::archive::parent_path(std::path::Path::new(v)) {
            return None;
        }
        let mut d = Dir {
            b: [0; DIR_MAX],
            n: u16::try_from(b.len()).ok()?,
        };
        d.b.get_mut(..b.len())?.copy_from_slice(b);
        Some(d)
    }

    pub fn bytes(&self) -> &[u8] {
        self.b.get(..usize::from(self.n)).unwrap_or_default()
    }

    pub fn path(&self) -> &std::path::Path {
        use std::os::unix::ffi::OsStrExt;
        std::path::Path::new(std::ffi::OsStr::from_bytes(self.bytes()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    roles: [Role; ROLES_MAX],
    roles_len: usize,
    /// Connection threads, each owning a slot; the admin's two are
    /// beside them.
    pub connections: u32,
    /// Executors the connections' queries share; a query finding none
    /// free waits for one, at most 100 ms and within its deadline, then
    /// is answered `Busy` (DESIGN.md §16).
    pub executors: u32,
    pub cache_frames: u32,
    pub snapshot_max_ms: u32,
    /// A query's deadline (DESIGN.md §16).
    pub statement_deadline_ms: u32,
    pub blob_max: u64,
    /// The longest an upload or its ticket is held unlinked.
    pub upload_timeout_ms: u32,
    pub uploads_per_connection: u32,
    /// How long an answer may wait for its peer to read it.
    pub write_timeout_ms: u32,
    pub admin_idle_ms: u32,
    /// The longest a backup, or an online verify, holds its checkpoint
    /// (DESIGN.md §17).
    pub backup_max_ms: u32,
    /// The directory of the log archive's epoch directories (DESIGN.md
    /// §17): named exactly when the store's archive flag is set.
    pub archive: Option<Dir>,
}

/// A refused configuration: the line and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub line: u32,
    pub what: &'static str,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "configuration line {}: {}", self.line, self.what)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roles: [EMPTY_ROLE; ROLES_MAX],
            roles_len: 0,
            connections: 128,
            executors: 0,
            cache_frames: 8192,
            snapshot_max_ms: 30_000,
            statement_deadline_ms: 5_000,
            blob_max: 64 << 20,
            upload_timeout_ms: 300_000,
            uploads_per_connection: UPLOADS_PER_CONNECTION,
            write_timeout_ms: 10_000,
            admin_idle_ms: 600_000,
            backup_max_ms: 3_600_000,
            archive: None,
        }
    }
}

fn number(v: Option<&str>, lo: u64, hi: u64, what: &'static str) -> Result<u64, &'static str> {
    let v = v.ok_or(what)?;
    if v.is_empty() || v.len() > 20 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(what);
    }
    let n: u64 = v.parse().map_err(|_| what)?;
    if n < lo || n > hi {
        return Err(what);
    }
    Ok(n)
}

fn small(v: Option<&str>, lo: u32, hi: u32, what: &'static str) -> Result<u32, &'static str> {
    number(v, u64::from(lo), u64::from(hi), what).map(|n| u32::try_from(n).unwrap_or(hi))
}

/// A role as the schema may name it, by the grammar's own rule.
fn valid_name(n: &str) -> bool {
    n.len() <= NAME_MAX && td_db_client::schema::is_role_name(n.as_bytes())
}

const UPLOADS: u32 = MAX_UPLOADS as u32;

impl Config {
    pub fn roles(&self) -> &[Role] {
        self.roles.get(..self.roles_len).unwrap_or_default()
    }

    /// The role named `name`, by its index.
    pub fn role(&self, name: &str) -> Option<usize> {
        self.roles().iter().position(|r| r.name() == name)
    }

    /// Connection slots in all: the roles' and the admin's.
    pub fn slots(&self) -> usize {
        (self.connections + ADMIN_SLOTS) as usize
    }

    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        let mut c = Config::default();
        let mut seen = 0u32;
        for (i, line) in text.lines().enumerate() {
            let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
            let err = |what| ConfigError {
                line: line_no,
                what,
            };
            let content = line.split('#').next().unwrap_or_default();
            // Words are what `is_word` holds: split where one ends.
            let mut words = content
                .split(|c: char| u8::try_from(c).is_ok_and(ends_word))
                .filter(|w| !w.is_empty());
            let Some(key) = words.next() else {
                continue;
            };
            let bit = match key {
                "connections" => 1,
                "cache-frames" => 2,
                "snapshot-max-ms" => 4,
                "statement-deadline-ms" => 8,
                "blob-max" => 16,
                "write-timeout-ms" => 32,
                "admin-idle-ms" => 64,
                "executors" => 128,
                "upload-timeout-ms" => 256,
                "uploads-per-connection" => 512,
                "backup-max-ms" => 1024,
                "archive" => 2048,
                "role" => 0,
                _ => return Err(err("unknown key")),
            };
            if seen & bit != 0 {
                return Err(err("a key given twice"));
            }
            seen |= bit;
            let v = words.next();
            match key {
                "connections" => {
                    c.connections =
                        small(v, 1, CONNECTIONS_MAX, "connections: 1 to 508").map_err(err)?
                }
                "executors" => {
                    c.executors = small(v, 1, CONNECTIONS_MAX, "executors: 1 to the connections")
                        .map_err(err)?
                }
                "cache-frames" => {
                    c.cache_frames =
                        small(v, 1024, 1 << 22, "cache-frames: 1024 to 4194304").map_err(err)?
                }
                "snapshot-max-ms" => {
                    c.snapshot_max_ms =
                        small(v, 1, 300_000, "snapshot-max-ms: 1 to 300000").map_err(err)?
                }
                "statement-deadline-ms" => {
                    c.statement_deadline_ms =
                        small(v, 1, 30_000, "statement-deadline-ms: 1 to 30000").map_err(err)?
                }
                "blob-max" => {
                    c.blob_max = number(v, 1, 1 << 30, "blob-max: 1 to 1073741824").map_err(err)?
                }
                "upload-timeout-ms" => {
                    c.upload_timeout_ms =
                        small(v, 1, 3_600_000, "upload-timeout-ms: 1 to 3600000").map_err(err)?
                }
                "uploads-per-connection" => {
                    c.uploads_per_connection =
                        small(v, 1, UPLOADS, "uploads-per-connection: 1 to 16").map_err(err)?
                }
                "write-timeout-ms" => {
                    c.write_timeout_ms =
                        small(v, 1, 600_000, "write-timeout-ms: 1 to 600000").map_err(err)?
                }
                "admin-idle-ms" => {
                    c.admin_idle_ms =
                        small(v, 1, 86_400_000, "admin-idle-ms: 1 to 86400000").map_err(err)?
                }
                "backup-max-ms" => {
                    c.backup_max_ms =
                        small(v, 1, 86_400_000, "backup-max-ms: 1 to 86400000").map_err(err)?
                }
                "archive" => {
                    let what = "archive: an absolute directory path, at most 512 bytes";
                    c.archive = Some(v.and_then(Dir::of).ok_or(err(what))?);
                }
                _ => c.role_line(v, &mut words).map_err(err)?,
            }
            if key != "role" && words.next().is_some() {
                return Err(err("words after the value"));
            }
        }
        c.check().map_err(|what| ConfigError { line: 0, what })?;
        Ok(c)
    }

    /// `role NAME group GID [reserve N] [quota N] [idle-ms N]
    /// [uploads N] [executors N] [executor-reserve N]`.
    fn role_line<'a>(
        &mut self,
        name: Option<&str>,
        words: &mut impl Iterator<Item = &'a str>,
    ) -> Result<(), &'static str> {
        let name = name.ok_or("role: a name")?;
        if !valid_name(name) || name == ADMIN {
            return Err("role: a schema identifier other than admin");
        }
        if self.role(name).is_some() {
            return Err("role: named twice");
        }
        let mut r = Role {
            idle_ms: 60_000,
            uploads: UPLOADS_PER_ROLE,
            ..EMPTY_ROLE
        };
        r.name
            .get_mut(..name.len())
            .ok_or("role: name")?
            .copy_from_slice(name.as_bytes());
        r.name_len = u8::try_from(name.len()).map_err(|_| "role: name")?;
        let mut gid = None;
        let mut quota = None;
        let mut given = 0u32;
        while let Some(k) = words.next() {
            let bit = match k {
                "group" => 1,
                "reserve" => 2,
                "quota" => 4,
                "idle-ms" => 8,
                "uploads" => 16,
                "executors" => 32,
                "executor-reserve" => 64,
                _ => {
                    return Err(
                        "role: group, reserve, quota, idle-ms, uploads, executors or \
                         executor-reserve",
                    )
                }
            };
            if given & bit != 0 {
                return Err("role: a setting given twice");
            }
            given |= bit;
            let v = words.next();
            match k {
                "group" => gid = Some(small(v, 1, u32::MAX - 1, "role: group a GID")?),
                "reserve" => r.reserve = small(v, 0, CONNECTIONS_MAX, "role: reserve")?,
                "quota" => quota = Some(small(v, 1, CONNECTIONS_MAX, "role: quota")?),
                "uploads" => r.uploads = small(v, 0, UPLOADS, "role: uploads 0 to 16")?,
                "executors" => {
                    r.executors = small(v, 1, CONNECTIONS_MAX, "role: executors 1 to the pool")?
                }
                "executor-reserve" => {
                    r.executor_reserve = small(
                        v,
                        0,
                        CONNECTIONS_MAX,
                        "role: executor-reserve 0 to the pool",
                    )?
                }
                _ => r.idle_ms = small(v, 1, 86_400_000, "role: idle-ms 1 to 86400000")?,
            }
        }
        r.gid = gid.ok_or("role: its group")?;
        r.quota = quota.unwrap_or(u32::MAX);
        let slot = self
            .roles
            .get_mut(self.roles_len)
            .ok_or("more than 16 roles")?;
        *slot = r;
        self.roles_len += 1;
        Ok(())
    }

    fn check(&mut self) -> Result<(), &'static str> {
        let n = self.connections;
        if self.executors == 0 {
            self.executors = n.min(EXECUTORS_DEFAULT);
        } else if self.executors > n {
            return Err("executors past the connections");
        }
        let mut reserved = 0u32;
        for r in self.roles.iter_mut().take(self.roles_len) {
            r.quota = r.quota.min(n);
            if r.reserve > r.quota {
                return Err("a role's reserve past its quota");
            }
            reserved = reserved.saturating_add(r.reserve);
        }
        if reserved > n {
            return Err("reserves past the connections");
        }
        // Each role holds one executor of the pool by default when the
        // pool has one for each, and may take what no other role holds.
        let pool = self.executors;
        let roles = u32::try_from(self.roles_len).unwrap_or(u32::MAX);
        let default_reserve = u32::from(roles <= pool);
        let mut held = 0u32;
        for r in self.roles.iter_mut().take(self.roles_len) {
            if r.executor_reserve == UNSET {
                r.executor_reserve = default_reserve;
            }
            held = held.saturating_add(r.executor_reserve);
        }
        if held > pool {
            return Err("executor reserves past the executors");
        }
        for r in self.roles.iter_mut().take(self.roles_len) {
            let free = pool - (held - r.executor_reserve);
            r.executors = if r.executors == UNSET {
                free
            } else {
                r.executors.min(free)
            };
            if r.executors < r.executor_reserve {
                return Err("a role's executors below its executor reserve");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_parses_and_each_rule_refuses() {
        let c = Config::parse(
            "# comment\nconnections 8\ncache-frames 1024\n\
             role mail group 100 reserve 2 quota 4 idle-ms 500 uploads 3 # trailing\n\
             role web group 101\n",
        )
        .unwrap();
        assert_eq!(c.connections, 8);
        assert_eq!(c.executors, 8, "the connections, at most 16");
        assert_eq!(c.roles().len(), 2);
        assert_eq!(c.roles()[0].name(), "mail");
        assert_eq!(
            (c.roles()[0].gid, c.roles()[0].reserve, c.roles()[0].quota),
            (100, 2, 4)
        );
        assert_eq!(c.roles()[0].uploads, 3);
        assert_eq!(c.roles()[1].uploads, UPLOADS_PER_ROLE);
        // Eight executors, two roles: one held for each, the rest shared.
        assert_eq!(
            (c.roles()[0].executor_reserve, c.roles()[0].executors),
            (1, 7)
        );
        let x = Config::parse(
            "executors 4\nrole a group 1 executor-reserve 2\n\
             role b group 1 executors 1\nrole c group 1 executor-reserve 0\n",
        )
        .unwrap();
        let r = x.roles();
        assert_eq!((r[0].executor_reserve, r[0].executors), (2, 3));
        assert_eq!((r[1].executor_reserve, r[1].executors), (1, 1));
        assert_eq!((r[2].executor_reserve, r[2].executors), (0, 1));
        // More roles than executors: none held, all shared.
        let x = Config::parse("executors 1\nrole a group 1\nrole b group 1\n").unwrap();
        assert_eq!(
            (x.roles()[0].executor_reserve, x.roles()[0].executors),
            (0, 1)
        );
        assert_eq!(c.uploads_per_connection, UPLOADS_PER_CONNECTION);
        assert_eq!(c.upload_timeout_ms, 300_000);
        assert_eq!(c.roles()[1].quota, 8, "an unbounded quota is the pool");
        assert_eq!(c.roles()[1].idle_ms, 60_000);
        assert_eq!(c.slots(), 10);
        assert_eq!(Config::parse("").unwrap().executors, 16);
        let c = Config::parse("executors 3\nconnections 5\n").unwrap();
        assert_eq!(c.executors, 3);
        for (text, line) in [
            ("bogus 1", 1),
            ("connections 0", 1),
            ("connections 509", 1),
            ("connections 2\nconnections 3", 2),
            ("connections 2 3", 1),
            ("connections -1", 1),
            ("connections 1x", 1),
            ("cache-frames 1023", 1),
            ("snapshot-max-ms 300001", 1),
            ("statement-deadline-ms 30001", 1),
            ("upload-timeout-ms 3600001", 1),
            ("uploads-per-connection 17", 1),
            ("executors 0", 1),
            ("role admin group 1", 1),
            ("role 9mail group 1", 1),
            ("role mail", 1),
            ("role mail group 1\nrole mail group 2", 2),
            ("role mail group 1 group 2", 1),
            ("role mail group 1 colour 2", 1),
            ("role mail group 1 reserve", 1),
            ("role mail group 1 uploads 17", 1),
            ("role mail group 1 executors 0", 1),
            ("executors 2\nrole a group 1 executor-reserve 3", 0),
            (
                "executors 2\nrole a group 1 executor-reserve 2 executors 1",
                0,
            ),
            ("connections 2\nexecutors 3", 0),
            ("connections 2\nrole a group 1 reserve 3", 0),
            (
                "connections 4\nrole a group 1 reserve 3\nrole b group 1 reserve 3",
                0,
            ),
            ("role a group 1 reserve 3 quota 2", 0),
        ] {
            let e = Config::parse(text).unwrap_err();
            assert_eq!(e.line, line, "{text}: {e}");
        }
        let many: String = (0..17).map(|i| format!("role r{i} group 1\n")).collect();
        assert_eq!(Config::parse(&many).unwrap_err().line, 17);
    }

    /// A role is named as the schema's grammar names one: a name the
    /// grammar takes, capitals included, is served; one it refuses is
    /// refused here too, and `admin` besides (DESIGN.md §13, §16).
    #[test]
    fn role_names_are_the_schemas() {
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let long = "r".repeat(NAME_MAX);
        let longer = "r".repeat(NAME_MAX + 1);
        for name in [
            "mail",
            "Mail",
            "MAIL",
            "_x",
            "x9",
            "role",
            "key",
            &long,
            "9x",
            "and",
            "where",
            "migration",
            "a-b",
            "é",
            &longer,
        ] {
            let src = format!("store s version 1;\nrole {name};\n");
            let schema = td_db_client::schema::Schema::parse(src.as_bytes(), &budget).is_ok();
            let config = Config::parse(&format!("role {name} group 1\n")).is_ok();
            assert_eq!(config, schema, "{name}");
        }
        assert!(Config::parse("role Mail group 1\n").is_ok());
        assert!(Config::parse("role admin group 1\n").is_err());
    }

    #[test]
    fn archive_parses_and_refuses() {
        let c = Config::parse("archive /var/td/archive\n").unwrap();
        assert_eq!(c.archive.unwrap().bytes(), b"/var/td/archive");
        assert_eq!(Config::parse("").unwrap().archive, None);
        for (text, line) in [
            ("archive", 1),
            ("archive relative/dir", 1),
            ("archive /a/../b", 1),
            ("archive /a/./b", 1),
            ("archive /a/b/", 1),
            ("archive /a//b", 1),
            ("archive /", 1),
            ("archive /a\0b", 1),
            ("archive /a /b", 1),
            ("archive /a\narchive /b", 2),
            ("archive-mode required", 1),
        ] {
            let e = Config::parse(text).unwrap_err();
            assert_eq!(e.line, line, "{text}: {e}");
        }
        let long = format!("archive /{}\n", "a".repeat(DIR_MAX));
        assert_eq!(Config::parse(&long).unwrap_err().line, 1);
    }

    /// A directory with a space, a tab, a `#`, a newline or a control
    /// character in it is no word of the configuration: no line names
    /// it, and neither the configuration nor `archive-enable` takes it.
    #[test]
    fn an_archive_directory_is_one_word() {
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;
        for bad in ["/a b", "/a\tb", "/a#b", "/a\nb", "/a\rb", "/a\u{1}b"] {
            assert!(!is_word(bad.as_bytes()), "{bad:?}");
            assert!(!crate::archive::parent_path(Path::new(bad)), "{bad:?}");
            assert!(Dir::of(bad).is_none(), "{bad:?}");
            let line = format!("archive {bad}\n");
            let named = Config::parse(&line).ok().and_then(|c| c.archive);
            assert!(named.is_none_or(|d| d.bytes() != bad.as_bytes()), "{bad:?}");
        }
        let raw: &[u8] = b"/a\xffb";
        assert!(!is_word(raw));
        assert!(!crate::archive::parent_path(Path::new(
            std::ffi::OsStr::from_bytes(raw)
        )));
        assert!(is_word(b"/a/b"));
        let c = Config::parse("archive /a/b # here\n").unwrap();
        assert_eq!(c.archive.map(|d| d.bytes() == b"/a/b"), Some(true));
    }
}
