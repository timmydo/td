//! The SSH policy's publication and the boot's cutover record
//! (td-login/TOKEN-LOGIN.md, "SSH" and "Cutover"). The record's
//! bytes, writers and reader are td-authd/DESIGN.md amendment 7's.
//!
//! Stage 1 publishes through `cutover::publish`, which td-authd shares
//! for its own record write: a fixed-name temporary beside the target,
//! created exclusively without following a link, written, synced and
//! renamed into place, so td-sshd never reads a partial policy and td-authd
//! never reads a partial record.

use crate::cutover::{self, BootId, Reduced};
use crate::{login_state, principals, ssh_policy};
use std::path::Path;

/// The policy td-sshd requires (`-f`), relative to the root rendered under.
pub(crate) const POLICY: &str = "run/td-sshd.conf";

/// The reduced login state a form serves, which the record and
/// `console-login-state`'s output name.
pub(crate) fn reduced(form: ssh_policy::Form) -> Reduced {
    match form {
        ssh_policy::Form::Ordinary => Reduced::Unenrolled,
        ssh_policy::Form::Enforced => Reduced::Enforced,
    }
}

/// Only a verifiably unenrolled machine permits local automatic login. The
/// predicate reports every failure to read as unavailable, never unenrolled.
pub(crate) fn ssh_form(state: login_state::State) -> ssh_policy::Form {
    match state {
        login_state::State::Unenrolled => ssh_policy::Form::Ordinary,
        login_state::State::Enrolled
        | login_state::State::Protected
        | login_state::State::Unavailable(_) => ssh_policy::Form::Enforced,
    }
}

/// The form the login state under `root` selects.
pub(crate) fn selected(root: &Path, owner: login_state::Owner) -> ssh_policy::Form {
    ssh_form(login_state::state_as(
        root,
        owner,
        principals::primary_account::UID,
    ))
}

/// Stage 1 publishes the SSH policy for the machine profile, then the
/// console cutover record for the boot named by `boot_id`. The ID is read and checked first,
/// so a malformed one publishes nothing.
pub(crate) fn boot_render(
    root: &Path,
    primary: &str,
    boot_id: &Path,
    owner: login_state::Owner,
    provisioned: ssh_policy::Provisioned,
) -> Result<ssh_policy::Form, String> {
    let boot = BootId::read(boot_id)?;
    let provisioned = devbox(root, owner, provisioned)?;
    if provisioned != ssh_policy::Provisioned::No {
        check_provisioned_keys(root, owner, ssh_policy::SSHD_PROVISIONED_AUTHORIZED_KEYS)?;
    }
    if let Some((_, keys)) = provisioned.role_account() {
        check_provisioned_keys(root, owner, keys)?;
    }
    if provisioned == ssh_policy::Provisioned::Devbox {
        check_provisioned_keys(root, owner, ssh_policy::SSHD_DEVBOX_AUTHORIZED_KEYS)?;
    }
    let form = publish_policy(root, primary, owner, provisioned)?;
    cutover::publish(
        &root.join(cutover::RECORD),
        cutover::record(&boot, reduced(form)).as_bytes(),
        owner.uid,
        owner.gid,
    )?;
    Ok(form)
}

/// Whether the volume under `root` carries a forge enrollment, held to the
/// rule of the provisioned keys: its operator key is absent, or `owner`'s
/// alone to write.
pub(crate) fn forge_enrolled(root: &Path, owner: login_state::Owner) -> Result<bool, String> {
    check_provisioned_keys(root, owner, "/var/lib/td/forge-key")
}

/// A server whose volume carries the devbox marker renders the devbox's
/// policy (td-forge/DEVBOXES.md, "Provisioning"); every other render is
/// unchanged. The marker is held to the provisioned keys' rule, so only
/// `owner` can make a machine a devbox.
pub(crate) fn devbox(
    root: &Path,
    owner: login_state::Owner,
    provisioned: ssh_policy::Provisioned,
) -> Result<ssh_policy::Provisioned, String> {
    if provisioned == ssh_policy::Provisioned::Server
        && check_provisioned_keys(root, owner, ssh_policy::DEVBOX_MARKER)?
    {
        return Ok(ssh_policy::Provisioned::Devbox);
    }
    Ok(provisioned)
}

/// Bytes a provisioned keys file may hold: 64 keys and their comments.
const PROVISIONED_KEYS_LIMIT: u64 = 64 * 1024;

/// The server's provisioned keys are `owner`'s alone to write: absent, or
/// one regular, singly linked, mode-0644 file of bounded size that `owner`
/// owns, under directories `owner` owns that no group or other may write.
/// td-sshd's strict modes would also accept a file the account owned, which would let
/// the account rewrite the keys only the volume's builder may set. Says
/// whether the file is there.
pub(crate) fn check_provisioned_keys(
    root: &Path,
    owner: login_state::Owner,
    keys: &str,
) -> Result<bool, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let relative = keys.trim_start_matches('/');
    let path = root.join(relative);
    let mut directory = root.to_path_buf();
    let parents: Vec<_> = Path::new(relative)
        .parent()
        .map(|parent| parent.components().collect())
        .unwrap_or_default();
    for component in parents {
        directory.push(component);
        let meta = match std::fs::symlink_metadata(&directory) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("{}: {error}", directory.display())),
        };
        if !meta.is_dir() || meta.uid() != owner.uid || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "provisioned keys directory {} requires a directory owned by {} that no \
                 group or other may write",
                directory.display(),
                owner.uid
            ));
        }
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(principals::O_NOFOLLOW | principals::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !meta.is_file()
        || (meta.uid(), meta.gid()) != (owner.uid, owner.gid)
        || meta.mode() & 0o7777 != 0o644
        || meta.nlink() != 1
        || meta.len() > PROVISIONED_KEYS_LIMIT
    {
        return Err(format!(
            "provisioned keys {} require one {}:{} mode-0644 regular file of at most \
             {PROVISIONED_KEYS_LIMIT} bytes",
            path.display(),
            owner.uid,
            owner.gid
        ));
    }
    Ok(true)
}

fn publish_policy(
    root: &Path,
    primary: &str,
    owner: login_state::Owner,
    provisioned: ssh_policy::Provisioned,
) -> Result<ssh_policy::Form, String> {
    let form = selected(root, owner);
    cutover::publish(
        &root.join(POLICY),
        ssh_policy::config(primary, form, provisioned).as_bytes(),
        owner.uid,
        owner.gid,
    )?;
    Ok(form)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::cutover::{beside, create, lock, temporary, BOOT_ID, RECORD};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    fn publish(path: &Path, bytes: &[u8], owner: login_state::Owner) -> Result<(), String> {
        cutover::publish(path, bytes, owner.uid, owner.gid)
    }

    const ID: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";

    /// A root holding `run` and a valid `var/lib/td/login`, owned by the
    /// test's IDs, and a boot ID file beside them.
    struct Root {
        _scratch: td_fs::TempDir,
        root: PathBuf,
        owner: login_state::Owner,
    }

    impl Root {
        fn new() -> Self {
            let scratch = td_fs::TempDir::new("td-firstboot-ssh-render").unwrap();
            let root = scratch.path().to_path_buf();
            for directory in ["var/lib/td", "run"] {
                std::fs::DirBuilder::new()
                    .mode(0o755)
                    .recursive(true)
                    .create(root.join(directory))
                    .unwrap();
            }
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(login_state::directory(&root))
                .unwrap();
            let meta = std::fs::metadata(&root).unwrap();
            let root = Self {
                _scratch: scratch,
                root,
                owner: login_state::Owner {
                    uid: meta.uid(),
                    gid: meta.gid(),
                },
            };
            root.boot_id(format!("{ID}\n").as_bytes());
            root
        }

        fn boot_id(&self, bytes: &[u8]) {
            std::fs::write(self.root.join("boot_id"), bytes).unwrap();
        }

        fn boot(&self) -> Result<ssh_policy::Form, String> {
            boot_render(
                &self.root,
                "alice",
                &self.root.join("boot_id"),
                self.owner,
                ssh_policy::Provisioned::No,
            )
        }

        fn server_boot(&self) -> Result<ssh_policy::Form, String> {
            boot_render(
                &self.root,
                "alice",
                &self.root.join("boot_id"),
                self.owner,
                ssh_policy::Provisioned::Server,
            )
        }

        fn keys(&self) -> PathBuf {
            self.root.join("var/lib/td/authorized-keys")
        }

        fn enroll(&self) {
            std::fs::write(login_state::directory(&self.root).join("1000"), b"").unwrap();
        }

        fn read(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.root.join(name)).unwrap()
        }

        /// Mode 0600, the test's owner, a regular file, and no temporary.
        fn published(&self, name: &str) {
            let meta = std::fs::symlink_metadata(self.root.join(name)).unwrap();
            assert!(meta.file_type().is_file(), "{name}");
            assert_eq!(meta.mode() & 0o7777, 0o600, "{name}");
            assert_eq!((meta.uid(), meta.gid()), (self.owner.uid, self.owner.gid));
            assert_eq!(meta.nlink(), 1);
            assert!(std::fs::symlink_metadata(temporary(&self.root.join(name))).is_err());
        }
    }

    /// A server's render publishes its form when the provisioned keys are
    /// absent or the owner's alone, and publishes nothing otherwise.
    #[test]
    fn the_server_render_admits_only_owner_held_provisioned_keys() {
        let root = Root::new();
        assert_eq!(root.server_boot(), Ok(ssh_policy::Form::Ordinary));
        assert_eq!(
            root.read(POLICY),
            ssh_policy::config(
                "alice",
                ssh_policy::Form::Ordinary,
                ssh_policy::Provisioned::Server
            )
            .as_bytes()
        );
        std::fs::write(root.keys(), b"ssh-ed25519 AAAA k\n").unwrap();
        std::fs::set_permissions(root.keys(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(root.server_boot(), Ok(ssh_policy::Form::Ordinary));
        let forge_key = root.root.join("var/lib/td/forge-key");
        std::fs::rename(root.keys(), &forge_key).unwrap();
        std::fs::set_permissions(&forge_key, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(boot_render(
            &root.root,
            "alice",
            &root.root.join("boot_id"),
            root.owner,
            ssh_policy::Provisioned::Forge
        )
        .is_err());
        std::fs::rename(forge_key, root.keys()).unwrap();
        // The desktop never looks at the file.
        std::fs::set_permissions(root.keys(), std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(root.boot(), Ok(ssh_policy::Form::Ordinary));

        let refused = |setup: &dyn Fn(&Root)| {
            let root = Root::new();
            setup(&root);
            assert!(root.server_boot().is_err());
            assert!(std::fs::symlink_metadata(root.root.join(POLICY)).is_err());
            assert!(std::fs::symlink_metadata(root.root.join(RECORD)).is_err());
        };
        let write = |root: &Root, mode: u32| {
            std::fs::write(root.keys(), b"ssh-ed25519 AAAA k\n").unwrap();
            std::fs::set_permissions(root.keys(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // Owned by anyone but the render's owner, file or directory alike.
        let root = Root::new();
        write(&root, 0o644);
        assert_eq!(
            check_provisioned_keys(
                &root.root,
                root.owner,
                ssh_policy::SSHD_PROVISIONED_AUTHORIZED_KEYS
            ),
            Ok(true)
        );
        for foreign in [
            login_state::Owner {
                uid: root.owner.uid.wrapping_add(1),
                gid: root.owner.gid,
            },
            login_state::Owner {
                uid: root.owner.uid,
                gid: root.owner.gid.wrapping_add(1),
            },
        ] {
            assert!(check_provisioned_keys(
                &root.root,
                foreign,
                ssh_policy::SSHD_PROVISIONED_AUTHORIZED_KEYS
            )
            .is_err());
        }
        std::fs::remove_file(root.keys()).unwrap();
        let foreign_uid = login_state::Owner {
            uid: root.owner.uid.wrapping_add(1),
            gid: root.owner.gid,
        };
        // An absent file under directories another uid owns is still refused.
        assert!(check_provisioned_keys(
            &root.root,
            foreign_uid,
            ssh_policy::SSHD_PROVISIONED_AUTHORIZED_KEYS
        )
        .is_err());
        refused(&|root| write(root, 0o664));
        refused(&|root| write(root, 0o600));
        refused(&|root| {
            write(root, 0o644);
            std::fs::hard_link(root.keys(), root.root.join("run/second")).unwrap();
        });
        refused(&|root| {
            write(root, 0o644);
            let moved = root.root.join("run/keys");
            std::fs::rename(root.keys(), &moved).unwrap();
            std::os::unix::fs::symlink(&moved, root.keys()).unwrap();
        });
        refused(&|root| {
            std::fs::create_dir(root.keys()).unwrap();
        });
        refused(&|root| {
            write(root, 0o644);
            let file = std::fs::OpenOptions::new()
                .append(true)
                .open(root.keys())
                .unwrap();
            file.set_len(PROVISIONED_KEYS_LIMIT + 1).unwrap();
        });
        refused(&|root| {
            write(root, 0o644);
            let td = root.root.join("var/lib/td");
            std::fs::set_permissions(td, std::fs::Permissions::from_mode(0o775)).unwrap();
        });
        refused(&|root| {
            write(root, 0o644);
            let lib = root.root.join("var/lib");
            std::fs::set_permissions(lib, std::fs::Permissions::from_mode(0o757)).unwrap();
        });
    }

    /// Only a server whose volume carries the owner's devbox marker renders
    /// the devbox's policy, and then only with owner-held kept keys; the
    /// desktop and the forge never look at the marker.
    #[test]
    fn the_devbox_marker_selects_the_devbox_policy_on_a_server_alone() {
        let place = |root: &Root, name: &str, mode: u32| {
            let path = root.root.join(name);
            std::fs::write(&path, b"x\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let marker = ssh_policy::DEVBOX_MARKER.trim_start_matches('/');
        let kept = ssh_policy::SSHD_DEVBOX_AUTHORIZED_KEYS.trim_start_matches('/');
        let policy =
            |provisioned| ssh_policy::config("alice", ssh_policy::Form::Ordinary, provisioned);
        let root = Root::new();
        assert_eq!(root.server_boot(), Ok(ssh_policy::Form::Ordinary));
        assert_eq!(
            root.read(POLICY),
            policy(ssh_policy::Provisioned::Server).as_bytes()
        );
        place(&root, marker, 0o644);
        for kept_mode in [None, Some(0o644)] {
            if let Some(mode) = kept_mode {
                place(&root, kept, mode);
            }
            assert_eq!(root.server_boot(), Ok(ssh_policy::Form::Ordinary));
            assert_eq!(
                root.read(POLICY),
                policy(ssh_policy::Provisioned::Devbox).as_bytes()
            );
        }
        assert!(String::from_utf8(root.read(POLICY))
            .unwrap()
            .contains(ssh_policy::SSHD_DEVBOX_AUTHORIZED_KEYS));
        root.boot().unwrap();
        assert_eq!(
            root.read(POLICY),
            policy(ssh_policy::Provisioned::No).as_bytes()
        );
        assert_eq!(
            devbox(&root.root, root.owner, ssh_policy::Provisioned::Forge),
            Ok(ssh_policy::Provisioned::Forge)
        );
        for (name, mode) in [(marker, 0o664), (marker, 0o600), (kept, 0o666)] {
            let root = Root::new();
            place(&root, marker, 0o644);
            place(&root, name, mode);
            assert!(root.server_boot().is_err(), "{name} {mode:o}");
            assert!(std::fs::symlink_metadata(root.root.join(POLICY)).is_err());
        }
        assert!(!ssh_policy::config(
            "alice",
            ssh_policy::Form::Enforced,
            ssh_policy::Provisioned::Server
        )
        .contains(ssh_policy::SSHD_DEVBOX_AUTHORIZED_KEYS));
    }

    /// td-authd/DESIGN.md amendment 7's three lines, written out.
    #[test]
    fn the_record_is_the_amendments_exact_bytes_for_both_forms() {
        let root = Root::new();
        assert_eq!(root.boot(), Ok(ssh_policy::Form::Ordinary));
        assert_eq!(
            root.read(RECORD),
            b"td-login-cutover-v1\n0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0\nunenrolled\n"
        );
        root.published(RECORD);
        root.published(POLICY);
        assert_eq!(
            root.read(POLICY),
            ssh_policy::config(
                "alice",
                ssh_policy::Form::Ordinary,
                ssh_policy::Provisioned::No
            )
            .as_bytes()
        );
        root.enroll();
        assert_eq!(root.boot(), Ok(ssh_policy::Form::Enforced));
        assert_eq!(
            root.read(RECORD),
            b"td-login-cutover-v1\n0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0\nenforced\n"
        );
        assert_eq!(
            root.read(POLICY),
            ssh_policy::config(
                "alice",
                ssh_policy::Form::Enforced,
                ssh_policy::Provisioned::No
            )
            .as_bytes()
        );
        root.published(RECORD);
        root.published(POLICY);
        assert_eq!(RECORD, "run/td-login-cutover");
        assert_eq!(POLICY, "run/td-sshd.conf");
        assert_eq!(BOOT_ID, "/proc/sys/kernel/random/boot_id");
    }

    #[test]
    fn a_stale_temporary_is_replaced_and_a_link_is_never_followed() {
        let root = Root::new();
        let outside = root.root.join("outside");
        for name in [POLICY, RECORD] {
            let target = root.root.join(name);
            let temporary = temporary(&target);
            // A stale regular temporary, with bytes the result must not keep.
            std::fs::write(&temporary, b"stale stale stale stale stale").unwrap();
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o644)).unwrap();
            root.boot().unwrap();
            root.published(name);
            // A link at the temporary is unlinked, not written through.
            std::os::unix::fs::symlink(&outside, &temporary).unwrap();
            root.boot().unwrap();
            assert!(!outside.exists());
            root.published(name);
            // A link at the target is replaced by the rename, not followed.
            std::fs::write(&outside, b"outside").unwrap();
            std::fs::remove_file(&target).unwrap();
            std::os::unix::fs::symlink(&outside, &target).unwrap();
            root.boot().unwrap();
            assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
            root.published(name);
            std::fs::remove_file(&outside).unwrap();
        }
        // The exclusive creation itself refuses a link, dangling or not.
        let temporary = root.root.join("run/raced.tmp");
        std::os::unix::fs::symlink(&outside, &temporary).unwrap();
        assert!(create(&temporary).is_err());
        assert!(!outside.exists());
        std::fs::write(&outside, b"outside").unwrap();
        assert!(create(&temporary).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        // A directory at the target fails the publication.
        let blocked = root.root.join("run/blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("kept"), b"").unwrap();
        assert!(publish(&blocked, b"x", root.owner).is_err());
        assert!(blocked.join("kept").exists());
    }

    /// A publisher waits for the lock beside its target, so two never
    /// interleave; the lock is a root-only file, not the shared directory.
    #[test]
    fn a_publisher_waits_for_the_lock_beside_its_target() {
        let root = Root::new();
        let target = root.root.join(POLICY);
        let owner = root.owner;
        let held = lock(&target, owner.uid, owner.gid).unwrap();
        let publisher = {
            let target = target.clone();
            std::thread::spawn(move || publish(&target, b"policy", owner))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!publisher.is_finished());
        assert!(std::fs::symlink_metadata(&target).is_err());
        drop(held);
        assert_eq!(publisher.join().unwrap(), Ok(()));
        assert_eq!(std::fs::read(&target).unwrap(), b"policy");
        root.published(POLICY);
        // The lock persists, owner-only, and is reused.
        let lock_path = beside(&target, ".lock");
        let meta = std::fs::symlink_metadata(&lock_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert_eq!((meta.uid(), meta.gid()), (owner.uid, owner.gid));
        publish(&target, b"again", owner).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"again");
        // A shared directory lock does not stall a publisher.
        let run = std::fs::File::open(root.root.join("run")).unwrap();
        run.lock().unwrap();
        publish(&target, b"unblocked", owner).unwrap();
        drop(run);
        // A link standing for the directory is refused, not locked through.
        let elsewhere = root.root.join("elsewhere");
        std::os::unix::fs::symlink(root.root.join("run"), &elsewhere).unwrap();
        assert!(publish(&elsewhere.join("td-sshd.conf"), b"x", owner).is_err());
    }

    /// A lock file anyone else could hold is refused, never repaired.
    #[test]
    fn a_lock_that_is_not_the_owners_alone_is_refused() {
        let root = Root::new();
        let target = root.root.join(POLICY);
        let lock_path = beside(&target, ".lock");
        let refused = |owner: login_state::Owner| {
            let error = publish(&target, b"x", owner).unwrap_err();
            assert!(error.contains(".lock"), "{error}");
            assert!(std::fs::symlink_metadata(&target).is_err());
        };
        std::fs::write(&lock_path, b"").unwrap();
        for mode in [0o644, 0o666, 0o400, 0o4600] {
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(mode)).unwrap();
            refused(root.owner);
            assert_eq!(std::fs::metadata(&lock_path).unwrap().mode() & 0o7777, mode);
        }
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        refused(login_state::Owner {
            uid: root.owner.uid ^ 1,
            ..root.owner
        });
        refused(login_state::Owner {
            gid: root.owner.gid ^ 1,
            ..root.owner
        });
        let second = root.root.join("run/second-link");
        std::fs::hard_link(&lock_path, &second).unwrap();
        refused(root.owner);
        std::fs::remove_file(&second).unwrap();
        // A link at the lock is not followed, and creates nothing outside.
        let outside = root.root.join("outside");
        std::fs::remove_file(&lock_path).unwrap();
        std::os::unix::fs::symlink(&outside, &lock_path).unwrap();
        assert!(publish(&target, b"x", root.owner).is_err());
        assert!(!outside.exists());
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::create_dir(&lock_path).unwrap();
        assert!(publish(&target, b"x", root.owner).is_err());
        std::fs::remove_dir(&lock_path).unwrap();
        publish(&target, b"x", root.owner).unwrap();
        root.published(POLICY);
    }

    /// A malformed boot ID fails the boot render before anything is
    /// published.
    #[test]
    fn a_malformed_boot_id_is_refused() {
        let root = Root::new();
        let upper = ID.to_uppercase();
        let shifted = format!("{}-{}{}", &ID[..7], &ID[7..8], &ID[9..]);
        let long = format!("{ID}0");
        let bad: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"\n".to_vec(),
            ID.as_bytes().to_vec(),
            format!("{ID}\n\n").into_bytes(),
            format!("{upper}\n").into_bytes(),
            format!("{long}\n").into_bytes(),
            format!("{}\n", &ID[..35]).into_bytes(),
            format!("{shifted}\n").into_bytes(),
            format!("{}\n", ID.replace('-', "0")).into_bytes(),
            format!("{}g\n", &ID[..35]).into_bytes(),
            format!("{}\u{e9}\n", &ID[..34]).into_bytes(),
            format!(" {}\n", &ID[1..]).into_bytes(),
        ];
        for bytes in &bad {
            root.boot_id(bytes);
            assert!(root.boot().is_err(), "{:?}", String::from_utf8_lossy(bytes));
            assert!(std::fs::symlink_metadata(root.root.join(POLICY)).is_err());
            assert!(std::fs::symlink_metadata(root.root.join(RECORD)).is_err());
        }
        assert!(BootId::read(&root.root.join("absent")).is_err());
        root.boot_id(format!("{ID}\n").as_bytes());
        assert!(root.boot().is_ok());
    }

    /// The record cannot be published, so the render fails; the policy it
    /// published first is complete.
    #[test]
    fn a_record_that_cannot_be_published_fails_the_boot_render() {
        let root = Root::new();
        std::fs::create_dir(root.root.join(RECORD)).unwrap();
        std::fs::write(root.root.join(RECORD).join("kept"), b"").unwrap();
        assert!(root.boot().is_err());
        root.published(POLICY);
        // An absent directory fails the policy itself.
        let bare = Root::new();
        std::fs::remove_dir(bare.root.join("run")).unwrap();
        assert!(bare.boot().is_err());
    }

    /// The live kernel's ID, where the host has one, is the shape the record
    /// requires.
    #[test]
    fn the_running_kernels_boot_id_is_admitted() {
        if Path::new(BOOT_ID).exists() {
            assert!(BootId::read(Path::new(BOOT_ID)).is_ok());
        }
    }
}
