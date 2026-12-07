//! The host key file, judged as strictly as any other credential.

use super::account::SingleUser;
use super::authkeys::check_path;
use crate::error::{Error, Result};
use crate::keyfile::{PrivateKey, PrivateKeyFile, MAX_PRIVATE_KEY_FILE};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const GROUP_OTHER_ACCESS: u32 = 0o077;

pub fn load_host_key(
    admission: &td_alloc::Alloc,
    path: &Path,
    single_user: Option<&SingleUser>,
) -> Result<PrivateKey> {
    // /etc/ssh/ssh_host_ed25519_key is a reviewed link into persistent state.
    let resolved = fs::canonicalize(path).map_err(|error| {
        Error::refused_in(admission, format_args!("{}: {error}", path.display()))
    })?;
    let owner = single_user.map_or(0, |single| single.uid);
    check_path(&resolved, owner)?;
    let mut input = fs::File::open(&resolved).map_err(|error| {
        Error::refused_in(admission, format_args!("{}: {error}", resolved.display()))
    })?;
    let metadata = input.metadata().map_err(|error| {
        Error::refused_in(admission, format_args!("{}: {error}", resolved.display()))
    })?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & GROUP_OTHER_ACCESS != 0
        || metadata.len() > MAX_PRIVATE_KEY_FILE as u64
    {
        return Err(Error::refused_in(
            admission,
            format_args!(
                "{}: a host key must be a small regular file only uid {owner} can access",
                resolved.display()
            ),
        ));
    }
    let file = PrivateKeyFile::read_file(admission, &mut input)?;
    if file.is_encrypted() {
        return Err(Error::refused_in(
            admission,
            format_args!("{}: a host key cannot be encrypted", resolved.display()),
        ));
    }
    file.decrypt(admission, None)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A real `ssh-keygen -Z aes256-ctr` file, passphrase `hunter2`: a test fixture,
    /// not a real identity.
    const ENCRYPTED_KEY: &str = include_str!("../../tests/fixtures/protected_ed25519");

    fn single(uid: u32) -> SingleUser {
        SingleUser {
            name: "t".into(),
            uid,
            gid: uid,
            home: "/".into(),
            shell: "/bin/sh".into(),
        }
    }

    #[test]
    fn modes_owner_and_encryption_are_all_enforced() {
        let dir = td_fs::TempDir::new("td-ssh-hostkey").unwrap();
        let path = dir.path().join("key");
        let uid = fs::metadata("/proc/self").unwrap().uid();
        let key = PrivateKey::from_seed_in(&UNLIMITED, &[1; 32], "").unwrap();
        fs::write(&path, key.to_file_in(&UNLIMITED, 1).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for limit in 0..4 {
            assert!(
                matches!(load_host_key(&td_alloc::Alloc::new(limit), &path, Some(&single(uid))),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::OutOfMemory)
            );
        }
        assert!(td_alloc::with_reservation_limit(0, || load_host_key(
            &td_alloc::Alloc::new(4),
            &path,
            Some(&single(uid))
        ))
        .is_ok());
        let refused = |path: &Path, owner| match load_host_key(
            &td_alloc::Alloc::UNLIMITED,
            path,
            Some(&single(owner)),
        ) {
            Err(Error::Refused(message)) => Some(message),
            _ => None,
        };
        assert!(refused(&path, uid.wrapping_add(1)).is_some());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(refused(&path, uid).is_some());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, ENCRYPTED_KEY).unwrap();
        assert!(refused(&path, uid).is_some_and(|why| why.contains("cannot be encrypted")));
        fs::write(&path, "not a key").unwrap();
        assert!(refused(&path, uid).is_some());
        assert!(refused(&dir.path().join("gone"), uid).is_some());
    }
}
