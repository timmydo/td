//! The operator's deployment target: how the launcher reaches the host, and
//! what the supervisor on that host requires of itself. Neither is compiled
//! in; td-mta/PRODUCTION.md, "Deploy target configuration", owns the format.
use crate::{common::child_in, R};
use std::io::Read;
use std::{
    ffi::OsString,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
};
use td_alloc::Alloc;
use td_json::arena::{self, ParseLimits, Token};

/// The supervisor's root-owned description of the host it runs on.
pub const HOST_CONFIG: &str = "/var/lib/td-mta-operator/host.json";
const LIMIT: usize = 4096;
const LAUNCHER_KEYS: [&str; 6] = [
    "host",
    "host_name",
    "account",
    "identity",
    "jmap_account",
    "jmap_url",
];
const HOST_KEYS: [&str; 4] = ["host_name", "build_account", "build_home", "public_name"];
/// The flags `--write-target` takes, one per `target.json` field.
pub const TARGET_FLAGS: &[(&str, &str)] = &[
    ("--host", "host"),
    ("--host-name", "host_name"),
    ("--account", "account"),
    ("--identity", "identity"),
    ("--jmap-account", "jmap_account"),
    ("--jmap-url", "jmap_url"),
];
/// The flags `--provision-host` takes; `host_name` comes from target.json.
pub const HOST_FLAGS: &[(&str, &str)] = &[
    ("--build-account", "build_account"),
    ("--build-home", "build_home"),
    ("--public-name", "public_name"),
];

/// The development machine's `target.json`.
#[derive(Debug, PartialEq)]
pub struct Target {
    /// `account@host`, the SSH destination and the push remote's prefix.
    pub destination: String,
    /// What the host's own host.json must name, checked before any change.
    pub host_name: String,
    pub identity: PathBuf,
    pub jmap_account: String,
    pub jmap_url: String,
}

/// The host's `host.json`.
#[derive(Debug, PartialEq)]
pub struct HostConfig {
    pub host_name: String,
    pub build_account: String,
    pub build_home: String,
    pub public_name: String,
}

/// Decode only the fixed flat string object, in caller storage. A valid
/// launcher file uses exactly thirteen tokens including its root and keys.
fn with_fields<T, const N: usize>(
    bytes: &mut [u8],
    keys: &[&str; N],
    what: &'static str,
    build: impl FnOnce([&str; N]) -> R<T>,
) -> R<T> {
    let mut tokens = [Token::EMPTY; 1 + 2 * LAUNCHER_KEYS.len()];
    let doc = arena::parse(
        bytes,
        &mut tokens,
        ParseLimits {
            max_bytes: LIMIT,
            max_depth: 1,
            max_tokens: 1 + 2 * N,
        },
    )
    .map_err(|_| what)?;
    let root = doc.root();
    if root.as_object().is_none_or(|obj| obj.len() != N) {
        return Err(what.into());
    }
    let mut values = [""; N];
    for (slot, key) in values.iter_mut().zip(keys) {
        *slot = root.get(key).and_then(|v| v.as_str()).ok_or(what)?;
    }
    build(values)
}

fn read_file<T>(
    mut file: std::fs::File,
    unreadable: &'static str,
    read: impl FnOnce(&mut [u8]) -> R<T>,
) -> R<T> {
    let mut bytes = [0; LIMIT + 1];
    let mut used = 0;
    loop {
        let spare = bytes
            .get_mut(used..)
            .filter(|b| !b.is_empty())
            .ok_or(unreadable)?;
        match file.read(spare) {
            Ok(0) => return read(bytes.get_mut(..used).ok_or(unreadable)?),
            Ok(n) => used += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(unreadable.into()),
        }
    }
}

fn with_copy<T>(bytes: &[u8], what: &'static str, read: impl FnOnce(&mut [u8]) -> R<T>) -> R<T> {
    let mut storage = [0; LIMIT];
    let dst = storage.get_mut(..bytes.len()).ok_or(what)?;
    dst.copy_from_slice(bytes);
    read(dst)
}

fn printable(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

/// A DNS name or IPv4 address: what both ssh and Git's scp-like remote
/// syntax accept unbracketed, and what may go in SNI and a Host header.
fn dns_name(value: &str) -> bool {
    value.len() <= 253
        && value.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn host_name(value: &str) -> bool {
    value.len() <= 64 && dns_name(value)
}

fn account(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 32
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
}

/// Absolute, with no empty, `.` or `..` component.
fn absolute(value: &str) -> bool {
    printable(value)
        && value.strip_prefix('/').is_some_and(|rest| {
            rest.split('/')
                .all(|c| !c.is_empty() && c != "." && c != "..")
        })
}

/// Absolute, or `~/` and a relative path below the home directory, with
/// none of the `%` and `$` expansions `ssh -i` performs.
fn identity(value: &str) -> bool {
    absolute(value.strip_prefix('~').unwrap_or(value)) && !value.contains(['%', '$'])
}

/// A build home also goes into a `PATH` list.
fn build_home(value: &str) -> bool {
    absolute(value) && !value.contains(':')
}

/// A certificate's DNS name: dotted, and not an IPv4 literal.
fn public_name(value: &str) -> bool {
    dns_name(value)
        && value.contains('.')
        && value
            .rsplit('.')
            .next()
            .is_some_and(|tld| !tld.bytes().all(|b| b.is_ascii_digit()))
}

fn url(value: &str) -> bool {
    printable(value)
        && !value.contains(char::is_whitespace)
        && value
            .strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .is_some_and(dns_name)
}

/// One JSON object with `values` under `keys`, in that order: the text the
/// two commands that create these files write.
fn ordered<'a, const N: usize>(keys: &[&str; N], values: &[(&str, &'a str)]) -> R<[&'a str; N]> {
    if values.len() != N {
        return Err("every configuration field needs exactly one value".into());
    }
    let mut out = [""; N];
    for (slot, key) in out.iter_mut().zip(keys) {
        *slot = values
            .iter()
            .find(|(k, _)| k == key)
            .ok_or("every configuration field needs exactly one value")?
            .1;
    }
    Ok(out)
}

fn render(admission: &Alloc, keys: &[&str], values: &[&str]) -> R<String> {
    struct Fields<'a>(&'a [&'a str], &'a [&'a str]);
    impl std::fmt::Display for Fields<'_> {
        fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("{")?;
            for (i, (key, value)) in self.0.iter().zip(self.1).enumerate() {
                if i != 0 {
                    out.write_str(",")?;
                }
                td_json::write_escaped(key, out)?;
                out.write_str(":")?;
                td_json::write_escaped(value, out)?;
            }
            out.write_str("}\n")
        }
    }
    let mut storage = [0; LIMIT];
    let text = td_alloc::format_into(&mut storage, format_args!("{}", Fields(keys, values)))
        .map_err(|_| "configuration too large")?;
    Ok(td_alloc::string_in(admission, text)?)
}

/// The file `Target::load` reads: `path`, else `target.json` under
/// `$XDG_CONFIG_HOME/td-mta-deploy` when that is absolute, else under
/// `~/.config/td-mta-deploy`.
pub fn target_path(
    admission: &Alloc,
    path: Option<&Path>,
    home: &Path,
    xdg: Option<&Path>,
) -> R<PathBuf> {
    match path {
        Some(path) => owned_path(admission, path),
        None => match xdg.filter(|base| base.is_absolute()) {
            Some(base) => child_in(admission, base, "td-mta-deploy/target.json"),
            None => child_in(admission, home, ".config/td-mta-deploy/target.json"),
        },
    }
}

const TARGET_SHAPE: &str = "deploy target configuration needs exactly host, host_name, account, identity, jmap_account and jmap_url";
const HOST_SHAPE: &str =
    "host configuration needs exactly host_name, build_account, build_home and public_name";
const TARGET_READ: &str = "cannot read the deploy target configuration: write it with td-mta/deploy --write-target (td-mta/PRODUCTION.md, \"Deploy target configuration\")";

impl Target {
    pub fn render(admission: &Alloc, values: &[(&str, &str)], home: &Path) -> R<(String, Self)> {
        let fields = ordered(&LAUNCHER_KEYS, values)?;
        let target = Self::from_fields(admission, fields, home)?;
        Ok((render(admission, &LAUNCHER_KEYS, &fields)?, target))
    }

    /// The administrator account, the login part of `destination`.
    pub fn account(&self) -> Option<&str> {
        self.destination.split_once('@').map(|(account, _)| account)
    }

    /// The SSH host of `destination`.
    pub fn host(&self) -> Option<&str> {
        self.destination.split_once('@').map(|(_, host)| host)
    }

    /// Read the file `target_path` names. `~/` in `identity` names `home`.
    pub fn load(admission: &Alloc, path: &Path, home: &Path) -> R<Self> {
        let file = std::fs::File::open(path).map_err(|_| TARGET_READ)?;
        read_file(file, TARGET_READ, |bytes| {
            with_fields(bytes, &LAUNCHER_KEYS, TARGET_SHAPE, |f| {
                Self::from_fields(admission, f, home)
            })
        })
    }

    #[cfg(test)]
    fn parse(admission: &Alloc, bytes: &[u8], home: &Path) -> R<Self> {
        with_copy(bytes, "deploy target configuration too large", |b| {
            with_fields(b, &LAUNCHER_KEYS, TARGET_SHAPE, |f| {
                Self::from_fields(admission, f, home)
            })
        })
    }

    fn from_fields(
        admission: &Alloc,
        [host, hostname, user, key, jmap_account, jmap_url]: [&str; 6],
        home: &Path,
    ) -> R<Self> {
        for (valid, why) in [
            (dns_name(host), "deploy target: invalid host"),
            (host_name(hostname), "deploy target: invalid host_name"),
            (account(user), "deploy target: invalid account"),
            (identity(key), "deploy target: invalid identity"),
            (
                printable(jmap_account),
                "deploy target: invalid jmap_account",
            ),
            (url(jmap_url), "deploy target: invalid jmap_url"),
        ] {
            if !valid {
                return Err(why.into());
            }
        }
        let identity = match key.strip_prefix("~/") {
            Some(rest) => child_in(admission, home, rest)?,
            None => owned_path(admission, Path::new(key))?,
        };
        let mut destination = String::new();
        // Valid account and DNS name lengths are bounded above.
        td_alloc::reserve_string_in(admission, &mut destination, user.len() + 1 + host.len())?;
        td_alloc::write_fmt_in(admission, &mut destination, format_args!("{user}@{host}"))?;
        Ok(Self {
            destination,
            host_name: td_alloc::string_in(admission, hostname)?,
            identity,
            jmap_account: td_alloc::string_in(admission, jmap_account)?,
            jmap_url: td_alloc::string_in(admission, jmap_url)?,
        })
    }

    pub fn matches_file(&self, path: &Path, home: &Path) -> R<bool> {
        read_file(
            std::fs::File::open(path).map_err(|_| TARGET_READ)?,
            TARGET_READ,
            |bytes| {
                with_fields(
                    bytes,
                    &LAUNCHER_KEYS,
                    TARGET_SHAPE,
                    |[host, hostname, account, key, jmap_account, jmap_url]| {
                        let same_key = identity(key)
                            && match key.strip_prefix("~/") {
                                Some(rest) => self
                                    .identity
                                    .strip_prefix(home)
                                    .is_ok_and(|p| p == Path::new(rest)),
                                None => self.identity == Path::new(key),
                            };
                        Ok(self.host() == Some(host)
                            && self.account() == Some(account)
                            && self.host_name == hostname
                            && same_key
                            && self.jmap_account == jmap_account
                            && self.jmap_url == jmap_url)
                    },
                )
            },
        )
    }
}

impl HostConfig {
    pub fn render(admission: &Alloc, values: &[(&str, &str)]) -> R<(String, Self)> {
        let fields = ordered(&HOST_KEYS, values)?;
        let config = Self::from_fields(admission, fields)?;
        Ok((render(admission, &HOST_KEYS, &fields)?, config))
    }

    pub fn load(admission: &Alloc) -> R<Self> {
        Self::load_file(admission, Path::new(HOST_CONFIG), 0)
    }

    fn load_file(admission: &Alloc, path: &Path, owner: u32) -> R<Self> {
        let unreadable = "cannot read /var/lib/td-mta-operator/host.json: provision it with td-mta/deploy --provision-host";
        let (file, meta) =
            td_fs::open_real_file(path, "host configuration").map_err(|_| unreadable)?;
        if meta.uid() != owner || meta.mode() & 0o7777 != 0o600 || meta.len() > LIMIT as u64 {
            return Err(
                "/var/lib/td-mta-operator/host.json must be root's, mode 0600, at most 4096 bytes"
                    .into(),
            );
        }
        read_file(file, unreadable, |bytes| {
            with_fields(bytes, &HOST_KEYS, HOST_SHAPE, |f| {
                Self::from_fields(admission, f)
            })
        })
    }

    pub fn parse(admission: &Alloc, bytes: &[u8]) -> R<Self> {
        with_copy(bytes, "host configuration too large", |b| {
            with_fields(b, &HOST_KEYS, HOST_SHAPE, |f| {
                Self::from_fields(admission, f)
            })
        })
    }

    pub fn matches(&self, bytes: &[u8]) -> R<bool> {
        with_copy(bytes, "host configuration too large", |b| {
            with_fields(b, &HOST_KEYS, HOST_SHAPE, |fields| {
                Ok(fields
                    == [
                        self.host_name.as_str(),
                        &self.build_account,
                        &self.build_home,
                        &self.public_name,
                    ])
            })
        })
    }

    fn from_fields(admission: &Alloc, [name, user, home, public]: [&str; 4]) -> R<Self> {
        for (valid, why) in [
            (host_name(name), "host configuration: invalid host_name"),
            (account(user), "host configuration: invalid build_account"),
            (build_home(home), "host configuration: invalid build_home"),
            (
                public_name(public),
                "host configuration: invalid public_name",
            ),
        ] {
            if !valid {
                return Err(why.into());
            }
        }
        Ok(Self {
            host_name: td_alloc::string_in(admission, name)?,
            build_account: td_alloc::string_in(admission, user)?,
            build_home: td_alloc::string_in(admission, home)?,
            public_name: td_alloc::string_in(admission, public)?,
        })
    }

    pub fn mirror(&self, admission: &Alloc) -> R<PathBuf> {
        child_in(admission, Path::new(&self.build_home), "src/td")
    }
}

pub(crate) fn owned_path(admission: &Alloc, path: &Path) -> R<PathBuf> {
    Ok(PathBuf::from(OsString::from_vec(td_alloc::copy_vec(
        admission,
        path.as_os_str().as_bytes(),
    )?)))
}

#[cfg(test)]
#[path = "tests/target.rs"]
mod tests;
