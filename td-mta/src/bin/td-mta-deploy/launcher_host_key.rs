//! Enrolling the host's SSH key from a fingerprint the operator obtained
//! over another channel. The key the host offers must have exactly that
//! SHA-256 fingerprint; it goes, alone, into a known_hosts file beside
//! target.json that this tool owns and every SSH connection of the
//! launcher then uses, with ssh's own key learning off.
use super::*;
use crate::common::require_in;
use std::{
    io::{self, ErrorKind, Read},
    os::unix::fs::MetadataExt,
};

/// The refusal whose remedy is the operator's decision.
pub(super) const KEY_DIFFERS: &str =
    "the enrolled host key is another: pass --replace to enroll the one with this fingerprint";

/// `SHA256:` and 43 unpadded base64 characters, as ssh-keygen prints it.
pub(super) fn fingerprint<'a>(admission: &td_alloc::Alloc, value: &'a str) -> R<&'a str> {
    let body = value
        .strip_prefix("SHA256:")
        .ok_or("--host-key-sha256 takes SHA256:BASE64 as ssh-keygen -l prints it")?;
    require_in(
        admission,
        body.len() == 43
            && body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/'),
        "--host-key-sha256 takes SHA256:BASE64 as ssh-keygen -l prints it",
    )?;
    Ok(value)
}

/// The known_hosts file of the target at `target`: its own name and
/// `.known_hosts`, as an absolute path ssh takes literally.
pub(super) fn known_hosts(admission: &td_alloc::Alloc, target: &Path) -> R<PathBuf> {
    literal_path(admission, known_hosts_name(admission, target)?)
}

fn literal_path(admission: &td_alloc::Alloc, name: PathBuf) -> R<PathBuf> {
    let file = if name.is_absolute() {
        name
    } else {
        crate::common::child_in(
            admission,
            &std::env::current_dir()?,
            name.to_str().ok_or("known_hosts path")?,
        )?
    };
    // ssh expands `%`, `$` and `~` in the option, unescapes `\\` and
    // splits on white space.
    require_in(admission,
        file.to_str().is_some_and(|p| {
            !p.contains(|c: char| c.is_whitespace() || "%$\"'~\\".contains(c))
        }),
        "the target's path must not contain white space, quotes, backslashes, %, $ or ~ to enroll its host key",
    )?;
    Ok(file)
}

/// Whether `file` is a private regular file itself, not through a link;
/// None if absent.
fn private_file(file: &Path) -> R<Option<bool>> {
    match fs::symlink_metadata(file) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(meta) => Ok(Some(meta.is_file() && meta.mode() & 0o077 == 0)),
    }
}

/// The ssh options that make it trust exactly the enrolled key, when one
/// is enrolled; otherwise ssh's own known_hosts as before.
pub(super) fn ssh_options(admission: &td_alloc::Alloc, target: &Path) -> R<Vec<String>> {
    let mut options = Vec::new();
    let name = known_hosts_name(admission, target)?;
    let Some(private) = private_file(&name)? else {
        return Ok(options);
    };
    require_in(
        admission,
        fs::symlink_metadata(&name)?.is_file(),
        "the target's known_hosts path is not a regular file: remove it",
    )?;
    require_in(admission,
        private,
        "the target's known_hosts file must be a regular file only its owner can read: run td-mta/deploy --write-target with --host-key-sha256 again",
    )?;
    let file = literal_path(admission, name)?;
    let path = file.to_str().ok_or("known_hosts path")?;
    let prefix = "-oUserKnownHostsFile=";
    let mut option = String::new();
    td_alloc::reserve_string_in(
        admission,
        &mut option,
        prefix
            .len()
            .checked_add(path.len())
            .ok_or(td_alloc::Error)?,
    )?;
    td_alloc::push_str_in(admission, &mut option, prefix)?;
    td_alloc::push_str_in(admission, &mut option, path)?;
    td_alloc::reserve_vec_exact(admission, &mut options, 5)?;
    for option in [
        option,
        td_alloc::string_in(admission, "-oGlobalKnownHostsFile=/dev/null")?,
        td_alloc::string_in(admission, "-oUpdateHostKeys=no")?,
        td_alloc::string_in(admission, "-oCheckHostIP=no")?,
        td_alloc::string_in(admission, "-oVerifyHostKeyDNS=no")?,
    ] {
        td_alloc::push_in(admission, &mut options, option)?;
    }
    Ok(options)
}

/// The file's name, whether or not its path can be enrolled.
fn known_hosts_name(admission: &td_alloc::Alloc, target: &Path) -> R<PathBuf> {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("deploy target path")?;
    crate::common::child_with_suffix(admission, files::parent(target)?, name, ".known_hosts")
}

/// One key: its type and base64 blob.
#[derive(PartialEq, Debug)]
pub(super) struct Key<'a> {
    pub(super) kind: &'a str,
    pub(super) blob: &'a str,
}

/// The `HOST TYPE BLOB` lines ssh-keyscan prints, comments skipped.
pub(super) fn scanned<'a>(
    admission: &td_alloc::Alloc,
    output: &'a str,
    host: &str,
) -> R<Vec<Key<'a>>> {
    let mut keys = Vec::new();
    for line in output.lines().filter(|l| !l.starts_with('#')) {
        let mut fields = line.split_ascii_whitespace();
        let (Some(name), Some(kind), Some(blob), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        require_in(
            admission,
            name == host,
            "ssh-keyscan answered for another host",
        )?;
        td_alloc::push_in(admission, &mut keys, Key { kind, blob })?;
    }
    Ok(keys)
}

/// The line the file holds for `host` and `key`.
pub(super) fn line(admission: &td_alloc::Alloc, host: &str, key: &Key<'_>) -> R<String> {
    let len = host
        .len()
        .checked_add(key.kind.len())
        .and_then(|n| n.checked_add(key.blob.len()))
        .and_then(|n| n.checked_add(3))
        .ok_or(td_alloc::Error)?;
    let mut line = String::new();
    td_alloc::reserve_string_in(admission, &mut line, len)?;
    td_alloc::write_fmt_in(
        admission,
        &mut line,
        format_args!("{host} {} {}\n", key.kind, key.blob),
    )?;
    Ok(line)
}

/// Decide whether to publish from the existing file's byte comparison.
pub(super) fn decision(matches: Option<bool>, replace: bool) -> R<&'static str> {
    match matches {
        None => Ok("host-key-enrolled"),
        Some(true) => Ok("host-key-unchanged"),
        Some(_) if replace => Ok("host-key-replaced"),
        Some(_) => Err(KEY_DIFFERS.into()),
    }
}

fn same_line(path: &Path, wanted: &[u8]) -> io::Result<bool> {
    let (mut file, metadata) = td_fs::open_real_file(path, "known_hosts")?;
    if wanted.len() > 64 * 1024 || metadata.len() != wanted.len() as u64 {
        return Ok(false);
    }
    let mut buffer = [0; 1024];
    for chunk in wanted.chunks(buffer.len()) {
        let bytes = buffer
            .get_mut(..chunk.len())
            .ok_or(ErrorKind::InvalidData)?;
        file.read_exact(bytes)?;
        if bytes != chunk {
            return Ok(false);
        }
    }
    match file.read_exact(&mut [0]) {
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(true),
        Err(error) => Err(error),
        Ok(()) => Ok(false),
    }
}

/// The enrolled line and what writing it does, decided before anything is
/// written.
pub(super) struct Enrollment {
    pub(super) line: String,
    pub(super) file: PathBuf,
    pub(super) result: &'static str,
    staged: Option<PathBuf>,
}

impl Enrollment {
    pub(super) fn plan(
        local: &Host,
        host: &str,
        expected: &str,
        target: &Path,
        replace: bool,
    ) -> R<Self> {
        let scan = |host: &str| -> R<Vec<u8>> {
            Ok(local
                .exec(
                    Command::new("ssh-keyscan").args(["-T", "10", "--", host]),
                    &[],
                    Duration::from_secs(30),
                    false,
                )
                .map_err(|error| crate::common::command_error(error, "ssh-keyscan did not finish: OpenSSH's client tools must be installed and the host name must resolve"))?
                .stdout)
        };
        let fingerprint = |line: &str| -> R<Vec<u8>> {
            Ok(local
                .exec(
                    Command::new("ssh-keygen").args(["-l", "-E", "sha256", "-f", "-"]),
                    line.as_bytes(),
                    Duration::from_secs(10),
                    true,
                )
                .map_err(|error| {
                    crate::common::command_error(
                        error,
                        "ssh-keygen could not fingerprint a key the host offered",
                    )
                })?
                .stdout)
        };
        Self::plan_with(
            &local.admission,
            host,
            expected,
            target,
            replace,
            scan,
            fingerprint,
        )
    }

    /// `plan` with what ssh-keyscan prints for a host (`scan`) and what
    /// ssh-keygen prints for one known_hosts line (`fingerprint`).
    pub(super) fn plan_with(
        admission: &td_alloc::Alloc,
        host: &str,
        expected: &str,
        target: &Path,
        replace: bool,
        scan: impl FnOnce(&str) -> R<Vec<u8>>,
        fingerprint: impl Fn(&str) -> R<Vec<u8>>,
    ) -> R<Self> {
        // ssh names hosts in lowercase in what it prints and looks up.
        require_in(
            admission,
            !host.bytes().any(|b| b.is_ascii_uppercase()),
            "--host must be lowercase to enroll its key",
        )?;
        // Before anything is written: the path later connections can use.
        let file = known_hosts(admission, target)?;
        let scan = scan(host)?;
        let keys = scanned(admission, std::str::from_utf8(&scan)?, host)?;
        require_in(
            admission,
            !keys.is_empty(),
            "the host offered no SSH key: it must be reachable on SSH's port",
        )?;
        let mut chosen = None;
        for key in keys {
            let candidate = line(admission, host, &key)?;
            let printed = fingerprint(&candidate)?;
            let printed = std::str::from_utf8(&printed)?;
            if printed.split_ascii_whitespace().nth(1) == Some(expected) {
                chosen = Some(candidate);
                break;
            }
        }
        let wanted = chosen.ok_or(
            "none of the keys the host offers has that fingerprint: check the fingerprint and that this is the host",
        )?;
        let private = private_file(&file)?;
        require_in(
            admission,
            private != Some(false) || fs::symlink_metadata(&file)?.is_file(),
            "the target's known_hosts path is not a regular file: remove it",
        )?;
        // An unreadable or damaged file is one that says something else.
        let matches = private.map(|_| same_line(&file, wanted.as_bytes()).unwrap_or(false));
        let mut result = decision(matches, replace)?;
        // The right key in a file others can read is rewritten privately.
        if result == "host-key-unchanged" && private == Some(false) {
            result = "host-key-repaired";
        }
        Self::prepare(admission, wanted, file, result)
    }

    pub(super) fn prepare(
        admission: &td_alloc::Alloc,
        line: String,
        file: PathBuf,
        result: &'static str,
    ) -> R<Self> {
        let staged = if result == "host-key-unchanged" {
            None
        } else {
            Some(files::stage_path(admission, files::parent(&file)?)?)
        };
        Ok(Self {
            staged,
            line,
            file,
            result,
        })
    }

    pub(super) fn apply(&self) -> R<()> {
        let Some(staged) = &self.staged else {
            return Ok(());
        };
        let directory = files::parent(&self.file)?;
        files::publish(
            staged,
            directory,
            &self.file,
            &self.line,
            self.result != "host-key-enrolled",
        )
        .map_err(|_| {
            "target.json is written but the host key could not be: run the same command again"
        })?;
        Ok(())
    }
}
