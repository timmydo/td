//! A devbox's keys (td-forge/DEVBOXES.md, "Provisioning"): the seed keys
//! `metadata` keeps past the boot that offered them, and the console lines
//! that report the machine's host key and the primary account's push key;
//! and the grant of `/dev/kvm` to that account ("KVM").
//! A machine is a devbox when its volume carries root's marker, which only
//! the volume's builder writes.

use crate::allocation::{self, Alloc};
use crate::{login_state, principals, saved, ssh_policy, ssh_render};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

/// The push key, relative to the primary account's home: the identity
/// td-ssh's client offers when none is named.
const PUSH_KEY: &str = ".ssh/id_ed25519";
const PUSH_KEY_PUB: &str = ".ssh/id_ed25519.pub";
const SSH_DIR: &str = ".ssh";
/// One public key line with a comment fits several times over.
const KEY_LINE_LIMIT: usize = 4096;
/// Linux's path bound.
const PATH_LIMIT: usize = 4096;

fn text(admission: &Alloc, args: std::fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, args).unwrap_or_default()
}

/// `home/relative`, written into `storage`.
fn child<'a>(
    admission: &Alloc,
    storage: &'a mut [u8; PATH_LIMIT],
    home: &Path,
    relative: &str,
) -> Result<&'a Path, String> {
    let bad = || {
        text(
            admission,
            format_args!("{} is no usable home", home.display()),
        )
    };
    let home = home.to_str().ok_or_else(bad)?;
    allocation::format_into(storage, format_args!("{home}/{relative}"))
        .map(Path::new)
        .map_err(|_| bad())
}

/// Whether the volume under `root` carries the devbox marker, held to the
/// rule of the server's provisioned keys: absent, or root's alone.
pub(crate) fn marked(root: &Path) -> Result<bool, String> {
    marked_by(root, login_state::Owner::ROOT)
}

fn marked_by(root: &Path, owner: login_state::Owner) -> Result<bool, String> {
    ssh_render::check_provisioned_keys(root, owner, ssh_policy::DEVBOX_MARKER)
}

/// Run as root on a devbox: grants the primary account's group the KVM
/// device at `node`, and says whether there is one. `owner` is whose marker
/// under `root` counts.
pub(crate) fn grant_kvm(
    admission: &Alloc,
    root: &Path,
    owner: login_state::Owner,
    node: &Path,
) -> Result<bool, String> {
    if !marked_by(root, owner)? {
        return Err(text(admission, format_args!("this machine is no devbox")));
    }
    // The account's group is its uid (primary_account.rs refuses another).
    td_kvm_node::assign(node, principals::primary_account::UID)
        .map_err(|error| text(admission, format_args!("{}: {error}", node.display())))
}

/// On a devbox, `keys`, the seed's file, replaces the kept keys the
/// devbox's policy names, so they admit the account on later boots with no
/// seed. Says whether it kept them.
pub(crate) fn keep(keys: &[u8]) -> Result<bool, String> {
    if !marked(Path::new("/"))? {
        return Ok(false);
    }
    saved::write_synced(
        Path::new(ssh_policy::SSHD_DEVBOX_AUTHORIZED_KEYS),
        keys,
        0o644,
        Some((0, 0)),
    )?;
    Ok(true)
}

/// Run as the primary account on a devbox: generates its push key when it
/// has none, then prints the host key and the push key, each as
/// `PREFIX ssh-ed25519 BLOB`.
pub(crate) fn report(
    admission: &Alloc,
    keygen: &str,
    host_key: &Path,
    prefixes: (&str, &str),
) -> Result<(), String> {
    if !marked(Path::new("/"))? {
        return Err(text(admission, format_args!("this machine is no devbox")));
    }
    let uid = std::fs::metadata("/proc/self")
        .map_err(|error| text(admission, format_args!("inspect /proc/self: {error}")))?
        .uid();
    if uid != principals::primary_account::UID {
        return Err(text(
            admission,
            format_args!(
                "runs as the primary account, uid {}, not {uid}",
                principals::primary_account::UID
            ),
        ));
    }
    let account = principals::primary_account::load()
        .map_err(|error| text(admission, format_args!("{error}")))?;
    let home = account.home();
    let owned = std::fs::metadata(&home)
        .map_err(|error| text(admission, format_args!("{}: {error}", home.display())))?;
    if !owned.is_dir() || owned.uid() != uid {
        return Err(text(
            admission,
            format_args!("{} is not the account's own directory", home.display()),
        ));
    }
    push_key(admission, keygen, &home, uid)?;
    // Both keys are read before either line is printed, so the report is
    // whole or absent.
    let mut lines = [[0; KEY_LINE_LIMIT]; 2];
    let [host, push] = &mut lines;
    let host = key_line(admission, host_key, 0, host)?;
    let mut path = [0; PATH_LIMIT];
    let public = child(admission, &mut path, &home, PUSH_KEY_PUB)?;
    let push = key_line(admission, public, uid, push)?;
    crate::emit_args(format_args!("{}{host}\n{}{push}\n", prefixes.0, prefixes.1))
}

/// Makes a new directory entry durable, as `provision`'s host key is.
fn sync_dir(admission: &Alloc, dir: &Path) -> Result<(), String> {
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| text(admission, format_args!("sync {}: {error}", dir.display())))
}

/// Makes `~/.ssh` mode 0700 when absent and the key pair when neither half
/// exists. A half pair is refused, never replaced.
fn push_key(admission: &Alloc, keygen: &str, home: &Path, uid: u32) -> Result<(), String> {
    let mut paths = [[0; PATH_LIMIT]; 3];
    let [dir, private, public] = &mut paths;
    let dir = child(admission, dir, home, SSH_DIR)?;
    let private = child(admission, private, home, PUSH_KEY)?;
    let public = child(admission, public, home, PUSH_KEY_PUB)?;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() && meta.uid() == uid => {}
        Ok(_) => {
            return Err(text(
                admission,
                format_args!("{} is not the account's own directory", dir.display()),
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|error| {
                    text(admission, format_args!("create {}: {error}", dir.display()))
                })?;
            sync_dir(admission, home)?;
        }
        Err(error) => return Err(text(admission, format_args!("{}: {error}", dir.display()))),
    }
    let exists = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(text(admission, format_args!("{}: {error}", path.display()))),
    };
    match (exists(private)?, exists(public)?) {
        (true, true) => Ok(()),
        (false, false) => {
            let status = std::process::Command::new(keygen)
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(private)
                .stdin(std::process::Stdio::null())
                .status()
                .map_err(|error| text(admission, format_args!("run {keygen}: {error}")))?;
            if status.success() {
                // The forge grants the key this run reports; a power cut
                // must not lose it or leave half of it.
                sync_dir(admission, dir)
            } else {
                Err(text(
                    admission,
                    format_args!("{keygen} could not make the push key: {}", status),
                ))
            }
        }
        _ => Err(text(
            admission,
            format_args!(
                "{} is half a key pair; move it aside to make a new push key",
                private.display()
            ),
        )),
    }
}

/// `ssh-ed25519 BLOB` from the public key file at `path`, a regular file
/// of `owner` read through `line`: the key, without its comment.
fn key_line<'a>(
    admission: &Alloc,
    path: &Path,
    owner: u32,
    line: &'a mut [u8; KEY_LINE_LIMIT],
) -> Result<&'a str, String> {
    let unreadable =
        |why: &dyn std::fmt::Display| text(admission, format_args!("{}: {why}", path.display()));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(principals::O_NONBLOCK)
        .open(path)
        .map_err(|error| unreadable(&error))?;
    let meta = file.metadata().map_err(|error| unreadable(&error))?;
    if !meta.is_file() || meta.uid() != owner {
        return Err(unreadable(&"not a regular file of its owner"));
    }
    let mut length = 0;
    loop {
        let mut spare = [0; 1];
        let rest = match line.get_mut(length..) {
            Some(rest) if !rest.is_empty() => rest,
            // Full: one more byte means the file is past the bound.
            _ => &mut spare,
        };
        match file.read(rest) {
            Ok(0) => break,
            Ok(_) if length == KEY_LINE_LIMIT => return Err(unreadable(&"too long")),
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(unreadable(&error)),
        }
    }
    let read = line.get(..length).unwrap_or_default();
    let read = std::str::from_utf8(read).map_err(|_| unreadable(&"not UTF-8"))?;
    let read = read.strip_suffix('\n').unwrap_or(read);
    // One line of printable ASCII: nothing a console would act on.
    if !read.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return Err(unreadable(&"not one line of printable ASCII"));
    }
    let blob = read
        .strip_prefix("ssh-ed25519 ")
        .and_then(|rest| rest.split(' ').next())
        .filter(|blob| !blob.is_empty());
    let key = blob.and_then(|blob| read.get(.."ssh-ed25519 ".len() + blob.len()));
    match key {
        Some(key) if crate::metadata::canonical_key(key).as_deref() == Some(key) => Ok(key),
        _ => Err(unreadable(&"not one Ed25519 public key")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g";

    fn uid(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().uid()
    }

    /// Only a valid marker reaches the node: an absent or invalid one is
    /// refused first. With one, an absent node is no error and a node that
    /// is not KVM's is refused.
    #[test]
    fn kvm_is_granted_only_under_a_valid_marker_and_only_the_kvm_device() {
        let scratch = td_fs::TempDir::new("td-firstboot-devbox-kvm").unwrap();
        let root = scratch.path();
        let meta = std::fs::metadata(root).unwrap();
        let owner = login_state::Owner {
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(root, 0o755);
        let marker = root.join(ssh_policy::DEVBOX_MARKER.trim_start_matches('/'));
        let absent = root.join("kvm");
        let grant = |node: &Path| grant_kvm(&Alloc::UNLIMITED, root, owner, node);
        // Every refusal below names the marker, never the node.
        let wrong = Path::new("/dev/null");
        let unmarked = |why: &str| {
            for node in [wrong, &absent] {
                let error = grant(node).unwrap_err();
                assert!(!error.contains(node.to_str().unwrap()), "{why}: {error}");
            }
        };

        unmarked("no state directory");
        let mut directory = root.to_path_buf();
        for part in ["var", "lib", "td"] {
            directory.push(part);
            std::fs::create_dir(&directory).unwrap();
            mode(&directory, 0o755);
        }
        unmarked("no marker");
        assert!(grant(&absent).unwrap_err().contains("no devbox"));

        std::os::unix::fs::symlink("/etc/passwd", &marker).unwrap();
        unmarked("a link");
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        mode(&marker, 0o644);
        unmarked("a directory");
        std::fs::remove_dir(&marker).unwrap();

        std::fs::write(&marker, "td-devbox\n").unwrap();
        for bits in [0o600, 0o664, 0o666, 0o755] {
            mode(&marker, bits);
            unmarked("another mode");
        }
        mode(&marker, 0o644);
        let second = marker.with_extension("second");
        std::fs::hard_link(&marker, &second).unwrap();
        unmarked("two links");
        std::fs::remove_file(&second).unwrap();
        let other = login_state::Owner {
            uid: owner.uid.wrapping_add(1),
            ..owner
        };
        assert!(grant_kvm(&Alloc::UNLIMITED, root, other, &absent).is_err());

        assert_eq!(grant(&absent), Ok(false));
        let error = grant(wrong).unwrap_err();
        assert!(error.contains("/dev/null"), "{error}");
    }

    /// The report prints the key alone, and refuses a file that is not one
    /// Ed25519 public key of its owner.
    #[test]
    fn a_key_line_is_the_kind_and_blob_of_one_ed25519_key() {
        let scratch = td_fs::TempDir::new("td-firstboot-devbox-key").unwrap();
        let path = scratch.path().join("key.pub");
        let owner = uid(scratch.path());
        let mut line = [0; KEY_LINE_LIMIT];
        let alloc = Alloc::UNLIMITED;
        for (body, wanted) in [
            (format!("ssh-ed25519 {BLOB} someone@host\n"), true),
            (format!("ssh-ed25519 {BLOB}\n"), true),
            (format!("ssh-ed25519 {BLOB}"), true),
            (format!("ssh-rsa {BLOB}\n"), false),
            ("ssh-ed25519 AAAA\n".to_string(), false),
            (format!("ssh-ed25519 {BLOB}\nssh-ed25519 {BLOB}\n"), false),
            (String::new(), false),
            (format!("ssh-ed25519  {BLOB}\n"), false),
            (format!(" ssh-ed25519 {BLOB}\n"), false),
            (format!("ssh-ed25519 {BLOB}\tcomment\n"), false),
            (format!("ssh-ed25519 {BLOB}\r\x1b[2Kforged\n"), false),
            (format!("ssh-ed25519 {BLOB} caf\u{e9}\n"), false),
            (format!("ssh-ed25519 {BLOB}\n\n"), false),
        ] {
            std::fs::write(&path, &body).unwrap();
            let read = key_line(&alloc, &path, owner, &mut line).map(str::to_owned);
            if wanted {
                assert_eq!(read.unwrap(), format!("ssh-ed25519 {BLOB}"), "{body:?}");
            } else {
                assert!(read.is_err(), "{body:?}");
            }
        }
        std::fs::write(&path, format!("ssh-ed25519 {BLOB}\n")).unwrap();
        assert!(key_line(&alloc, &path, owner.wrapping_add(1), &mut line).is_err());
        // A valid key whose comment runs past the bound is refused, not cut.
        let prefix = format!("ssh-ed25519 {BLOB} ");
        let mut long = prefix.clone().into_bytes();
        long.resize(KEY_LINE_LIMIT, b'a');
        std::fs::write(&path, &long).unwrap();
        assert_eq!(
            key_line(&alloc, &path, owner, &mut line).unwrap(),
            format!("ssh-ed25519 {BLOB}")
        );
        long.push(b'a');
        std::fs::write(&path, &long).unwrap();
        let error = key_line(&alloc, &path, owner, &mut line).unwrap_err();
        assert!(error.contains("too long"), "{error}");
    }

    /// `~/.ssh` is made mode 0700, a whole pair is kept as it is, and a half
    /// pair is refused without running the key tool.
    #[test]
    fn the_push_key_is_made_once_and_a_half_pair_is_refused() {
        let scratch = td_fs::TempDir::new("td-firstboot-devbox-push").unwrap();
        let home = scratch.path();
        let owner = uid(home);
        let alloc = Alloc::UNLIMITED;
        let absent = home.join("no-such-keygen");
        let keygen = absent.to_str().unwrap();
        // With neither half, the tool runs; an absent one fails the run.
        assert!(push_key(&alloc, keygen, home, owner).is_err());
        let dir = home.join(SSH_DIR);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        std::fs::write(home.join(PUSH_KEY_PUB), format!("ssh-ed25519 {BLOB}\n")).unwrap();
        let error = push_key(&alloc, keygen, home, owner).unwrap_err();
        assert!(error.contains("half a key pair"), "{error}");
        std::fs::write(home.join(PUSH_KEY), b"private").unwrap();
        assert_eq!(push_key(&alloc, keygen, home, owner), Ok(()));
        assert_eq!(std::fs::read(home.join(PUSH_KEY)).unwrap(), b"private");
        // A `.ssh` that is a link, or another's, is refused.
        assert!(push_key(&alloc, keygen, home, owner.wrapping_add(1)).is_err());
        let other = td_fs::TempDir::new("td-firstboot-devbox-link").unwrap();
        std::os::unix::fs::symlink(&dir, other.path().join(SSH_DIR)).unwrap();
        assert!(push_key(&alloc, keygen, other.path(), owner).is_err());
    }
}
