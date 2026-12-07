//! Each workload account's private, root-controlled home. An application's
//! is made at boot, with the human's legacy state moved into it for an
//! application whose account predates the workload account ledger, or empty
//! for one an install allocated, then, while the human's session runs, by
//! the install. A sandbox's or workspace's is made empty when root
//! allocates its account, and its scratch tree beside it.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::ApplicationHome;

const NOFOLLOW: i32 = 0x20000;
const DIRECTORY: i32 = 0x10000;
const NONBLOCK: i32 = 0x800;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_DEPTH: usize = 64;

fn at(parent: &File, name: impl AsRef<OsStr>) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(name.as_ref())
}

fn directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | DIRECTORY)
        .open(path)
}

type Owner = (u32, u32);

/// How preparation reads and changes an inode's owner. The live tree uses
/// the inode's own ids; tests give a scratch tree logical owners, so every
/// path runs as any user.
trait Ownership {
    fn of(&self, metadata: &Metadata) -> Owner;
    fn give(&self, file: &File, owner: Owner) -> io::Result<()>;
    fn give_link(&self, path: &Path, owner: Owner) -> io::Result<()>;
}

struct Inodes;

impl Ownership for Inodes {
    fn of(&self, metadata: &Metadata) -> Owner {
        (metadata.uid(), metadata.gid())
    }

    fn give(&self, file: &File, owner: Owner) -> io::Result<()> {
        std::os::unix::fs::fchown(file, Some(owner.0), Some(owner.1))
    }

    fn give_link(&self, path: &Path, owner: Owner) -> io::Result<()> {
        std::os::unix::fs::lchown(path, Some(owner.0), Some(owner.1))
    }
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Where the homes live: below `top`, through `chain`, every directory owned
/// by `root` without other writers. Tests name a scratch tree they own.
struct Place<'a> {
    top: &'a str,
    chain: &'a [&'a str],
    root: Owner,
    ids: &'a dyn Ownership,
    admission: &'a crate::allocation::Alloc,
}

fn live(admission: &crate::allocation::Alloc) -> Place<'_> {
    Place {
        top: "/",
        chain: &["var", "lib", "td"],
        root: (0, 0),
        ids: &Inodes,
        admission,
    }
}

fn root_child(
    ids: &dyn Ownership,
    parent: &File,
    name: &str,
    mode: u32,
    root: Owner,
) -> io::Result<File> {
    staging_child(ids, parent, name, mode, root, root)
}

fn staging_child(
    ids: &dyn Ownership,
    parent: &File,
    name: &str,
    mode: u32,
    root: Owner,
    account: Owner,
) -> io::Result<File> {
    let path = at(parent, name);
    match fs::DirBuilder::new().mode(mode).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let child = directory(&path)?;
    let metadata = child.metadata()?;
    if (!matches_owner(ids, &metadata, root) && !matches_owner(ids, &metadata, account))
        || metadata.mode() & 0o7777 & !mode != 0
    {
        return Err(invalid(
            "application staging directory is not private root-owned state",
        ));
    }
    child.set_permissions(Permissions::from_mode(mode))?;
    child.sync_all()?;
    parent.sync_all()?;
    Ok(child)
}

/// The root-owned mode-0755 directory `homes` below `place`'s chain, made
/// when absent.
fn root_chain(place: &Place, homes: &str) -> io::Result<File> {
    let ids = place.ids;
    let mut current = directory(Path::new(place.top))?;
    for name in place.chain {
        let metadata = current.metadata()?;
        if !matches_owner(ids, &metadata, place.root) || metadata.mode() & 0o022 != 0 {
            return Err(invalid(
                "application state ancestor permits an untrusted writer",
            ));
        }
        current = directory(&at(&current, name))?;
    }
    let metadata = current.metadata()?;
    if !matches_owner(ids, &metadata, place.root) || metadata.mode() & 0o022 != 0 {
        return Err(invalid(
            "application state parent permits an untrusted writer",
        ));
    }
    root_child(ids, &current, homes, 0o755, place.root)
}

fn migration_lock(ids: &dyn Ownership, base: &File, root: Owner) -> io::Result<File> {
    let path = at(base, ".migration.lock");
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(NOFOLLOW | NONBLOCK)
            .open(&path)?,
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || !matches_owner(ids, &metadata, root)
        || metadata.nlink() != 1
        || metadata.len() != 0
        || metadata.mode() & 0o7777 & !0o600 != 0
    {
        return Err(invalid("application migration lock has invalid metadata"));
    }
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.try_lock().map_err(|error| {
        io::Error::other(format!(
            "application migration is busy or unavailable: {error}"
        ))
    })?;
    Ok(file)
}

/// Called by root at sysinit, before either the human or app processes start.
/// The caller has validated the immutable account and durable UID reservation.
pub(crate) fn prepare(
    admission: &crate::allocation::Alloc,
    former: &ApplicationHome,
    application: &str,
    uid: u32,
) -> Result<ApplicationHome, String> {
    if former.gid == 0 || former.gid == u32::MAX {
        return Err(crate::allocation::string_in(
            admission,
            "application migration requires a nonzero, non-sentinel human gid",
        )
        .unwrap_or_default());
    }
    if !(1000..=65533).contains(&former.uid) {
        return Err(
            crate::allocation::string_in(admission, "invalid application state identity")
                .unwrap_or_default(),
        );
    }
    validate(application, uid)
        .map_err(|reason| crate::allocation::string_in(admission, reason).unwrap_or_default())?;
    boot(&live(admission), former, application, uid, (uid, uid))?;
    Ok(ApplicationHome {
        home: crate::principals::application_home(uid),
        uid,
        gid: uid,
    })
}

/// Boot's preparation of `uid`'s home. Only an account of the carried block
/// (`CARRIED_UIDS`: the image's carried rows and the reservations that
/// predate the ledger) can have legacy state of the human's, written when
/// the application ran as the human; boot moves it in. An account an
/// install allocated gets `create`'s home, never the human's state, even
/// over that install's interrupted, root-owned one.
fn boot(
    place: &Place,
    former: &ApplicationHome,
    application: &str,
    uid: u32,
    account: Owner,
) -> Result<(), String> {
    let former = migrates(uid).then_some(former);
    home(
        place,
        Purpose::Application {
            application,
            former,
        },
        account,
        false,
    )
}

fn migrates(uid: u32) -> bool {
    crate::workload_accounts::CARRIED_UIDS.contains(&uid)
}

/// The home of an account allocated at install, while the human's session
/// runs: what boot makes for one, never a migration of the human's. A
/// published home is left as it is, so a reinstall finds its state and the
/// next boot's `prepare` returns at once; root's interrupted creation is
/// completed. For a `fresh` account, whose ledger row this install added,
/// any existing home is refused: allocation avoided every uid with a home,
/// so this is a defence. The caller holds the principal lock.
pub(crate) fn create(
    admission: &crate::allocation::Alloc,
    application: &str,
    uid: u32,
    fresh: bool,
) -> Result<(), String> {
    validate(application, uid)
        .map_err(|reason| crate::allocation::string_in(admission, reason).unwrap_or_default())?;
    home(
        &live(admission),
        Purpose::Application {
            application,
            former: None,
        },
        (uid, uid),
        fresh,
    )
}

/// The home of a sandbox's or workspace's account, `workloads/UID`
/// (WORKLOADS.md, "Accounts"): an empty directory of the account's own at
/// mode 0700, below a root-owned mode-0755 `workloads` made when absent.
/// Nothing of the human's is moved in; a published home is left as it
/// stands, root's interrupted creation, empty, is completed, and a `fresh`
/// account refuses any existing home, as `create` does. The account also gets its
/// scratch directories. The caller holds the principal lock.
pub(crate) fn create_workload(
    admission: &crate::allocation::Alloc,
    kind: crate::workload_accounts::Kind,
    uid: u32,
    fresh: bool,
) -> Result<(), String> {
    if !crate::workload_accounts::WORKLOAD_UIDS.contains(&uid)
        || kind == crate::workload_accounts::Kind::Application
    {
        return Err(
            crate::allocation::string_in(admission, "invalid workload account uid")
                .unwrap_or_default(),
        );
    }
    workload(&live(admission), (uid, uid), fresh)
}

/// `create_workload`'s preparation below `place`.
fn workload(place: &Place, account: Owner, fresh: bool) -> Result<(), String> {
    home(place, Purpose::Workload, account, fresh)?;
    scratch(place, account, fresh)
}

/// The scratch tree of a workload account, `workload-scratch/UID`
/// (td-authd/DESIGN.md, "Workload account ledger"), below a root-owned
/// mode-0755 `workload-scratch` made when absent: root's directory of the
/// account's group at mode 0710, holding four directories at mode 1777.
/// Each belongs to the account. The tree's group keeps every other account out,
/// since no passwd or group entry may hold a ledger gid; the account
/// reaches its four directories by name and can neither list the tree nor
/// add, rename or remove an entry of it, so it cannot replace one. A mode
/// it changed on one of its own is restored and what it holds kept. The tree is made root's at 0700
/// and given to the account's group last, each directory made root's, then given; root's interrupted
/// creation, its directories empty, is completed, and a `fresh` account
/// refuses any existing tree. The caller holds the principal lock.
fn scratch(place: &Place, account: Owner, fresh: bool) -> Result<(), String> {
    let (root, ids) = (place.root, place.ids);
    let shared = (root.0, account.1);
    let result = (|| {
        let base = root_chain(place, crate::workload_accounts::SCRATCH)?;
        let mut storage = [0; 32];
        let name = crate::account_component(&mut storage, account.0)?;
        let tree = match directory(&at(&base, name)) {
            Ok(_) if fresh => {
                return Err(invalid("a new account's scratch tree already exists"));
            }
            Ok(existing) => {
                let metadata = existing.metadata()?;
                if !(matches_owner(ids, &metadata, shared) || matches_owner(ids, &metadata, root))
                    || metadata.mode() & 0o7777 & !0o710 != 0
                {
                    return Err(invalid("scratch tree has invalid ownership or permissions"));
                }
                existing
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                root_child(ids, &base, name, 0o700, root)?
            }
            Err(error) => return Err(error),
        };
        for child in crate::workload_accounts::SCRATCH_NAMES {
            let made = match directory(&at(&tree, child)) {
                Ok(existing) => {
                    let metadata = existing.metadata()?;
                    if !matches_owner(ids, &metadata, account) {
                        // Root's interrupted creation, which nothing else
                        // could reach: complete it only empty.
                        if !matches_owner(ids, &metadata, root)
                            || metadata.mode() & 0o7777 & !0o700 != 0
                        {
                            return Err(invalid(
                                "scratch directory has invalid ownership or permissions",
                            ));
                        }
                        require_empty(&existing)?;
                        ids.give(&existing, account)?;
                    }
                    existing
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let made = root_child(ids, &tree, child, 0o700, root)?;
                    ids.give(&made, account)?;
                    made
                }
                Err(error) => return Err(error),
            };
            if made.metadata()?.mode() & 0o7777 != 0o1777 {
                made.set_permissions(Permissions::from_mode(0o1777))?;
            }
            made.sync_all()?;
        }
        // Every directory is the account's before the tree opens to it.
        ids.give(&tree, shared)?;
        tree.set_permissions(Permissions::from_mode(0o710))?;
        tree.sync_all()?;
        base.sync_all()
    })();
    result.map_err(|error| {
        crate::allocation::format_in(
            place.admission,
            format_args!(
                "prepare workload account {} scratch tree: {error}",
                account.0
            ),
        )
        .unwrap_or_default()
    })
}

/// Whose home `home` prepares.
#[derive(Clone, Copy)]
enum Purpose<'a> {
    /// An application's, `applications/UID`, holding its `.td/app/APP`,
    /// with `former`'s legacy state moved in when there is one.
    Application {
        application: &'a str,
        former: Option<&'a ApplicationHome>,
    },
    /// A sandbox's or workspace's, `workloads/UID`, empty.
    Workload,
}

impl Purpose<'_> {
    fn homes(self) -> &'static str {
        match self {
            Self::Application { .. } => crate::workload_accounts::Kind::Application.homes(),
            Self::Workload => crate::workload_accounts::Kind::Sandbox.homes(),
        }
    }
}

fn validate(application: &str, uid: u32) -> Result<(), &'static str> {
    if !crate::workload_accounts::APPLICATION_UIDS.contains(&uid)
        || application.len() > 64
        || !application
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
        || !application.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
    {
        return Err("invalid application state identity");
    }
    Ok(())
}

/// A root-only receipt for the mail/news return from human-owned state.
/// The old private home may predate the active human tree. Preserve it whole
/// under a root-only archive and prefer the active tree, never merge them.
/// `prepared` is durable before home creation; `done` is durable after it.
/// A crash after the archive rename is recognized by the archive itself.
fn personal_transition(
    place: &Place,
    base: &File,
    name: &str,
    purpose: Purpose,
    account: Owner,
) -> io::Result<Option<File>> {
    let Purpose::Application {
        application: application @ ("mail" | "news"),
        former: Some(former),
    } = purpose
    else {
        return Ok(None);
    };
    let (ids, root) = (place.ids, place.root);
    let transitions = root_child(ids, base, ".mail-news-transition", 0o700, root)?;
    let receipt = root_child(ids, &transitions, application, 0o700, root)?;
    if receipt_exists(ids, &receipt, "done", root)? {
        return Ok(Some(receipt));
    }
    if !receipt_exists(ids, &receipt, "prepared", root)? {
        if !exists(&at(&receipt, "previous-home"))? {
            let source = legacy_parent(ids, former)?;
            if let Some(source) = source {
                match directory(&at(&source, application)) {
                    Ok(old) => {
                        let owner = (former.uid, former.gid);
                        if !matches_owner(ids, &old.metadata()?, owner) {
                            return Err(invalid("legacy application root has another owner"));
                        }
                        walk(
                            ids,
                            &old,
                            owner,
                            account,
                            base.metadata()?.dev(),
                            0,
                            &mut { MAX_ENTRIES },
                            false,
                        )?;
                        match directory(&at(base, name)) {
                            Ok(previous) => {
                                let metadata = previous.metadata()?;
                                if !matches_owner(ids, &metadata, account)
                                    && !matches_owner(ids, &metadata, root)
                                {
                                    return Err(invalid(
                                        "previous application home has another owner",
                                    ));
                                }
                                fs::rename(at(base, name), at(&receipt, "previous-home"))?;
                                receipt.sync_all()?;
                                base.sync_all()?;
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        write_receipt(ids, &receipt, "prepared", root)?;
    }
    Ok(Some(receipt))
}

fn receipt_exists(ids: &dyn Ownership, parent: &File, name: &str, root: Owner) -> io::Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(at(parent, name))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || !matches_owner(ids, &metadata, root)
        || metadata.nlink() != 1
        || metadata.len() != 0
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(invalid("invalid application transition receipt"));
    }
    Ok(true)
}

fn write_receipt(ids: &dyn Ownership, parent: &File, name: &str, root: Owner) -> io::Result<()> {
    if !receipt_exists(ids, parent, name, root)? {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(NOFOLLOW)
            .open(at(parent, name))?;
        file.sync_all()?;
        parent.sync_all()?;
    }
    Ok(())
}

/// Before completing the transition, take pre-cutover private configuration
/// out of the jail's fallback config mount. Missing/revoked human grants must
/// not reveal old settings or plaintext passwords. Preserve the directory
/// whole under the root-only receipt; a crash after rename resumes with no
/// source, and never overwrites an archive.
fn finish_transition(
    place: &Place,
    private: &File,
    purpose: Purpose,
    receipt: &File,
) -> io::Result<()> {
    if receipt_exists(place.ids, receipt, "done", place.root)? {
        return Ok(());
    }
    let Purpose::Application { application, .. } = purpose else {
        return Err(invalid("only an application has a state transition"));
    };
    let mut parent = private.try_clone()?;
    for name in [".td", "app", application] {
        parent = match directory(&at(&parent, name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return write_receipt(place.ids, receipt, "done", place.root);
            }
            Err(error) => return Err(error),
        };
    }
    if exists(&at(&parent, "config"))? {
        // A symlink, file or other malformed config is refused as the jail's
        // state preparation would refuse it. No path below it is followed.
        let _config = directory(&at(&parent, "config"))?;
        if exists(&at(receipt, "previous-config"))? {
            return Err(invalid("both private configuration and its archive exist"));
        }
        fs::rename(at(&parent, "config"), at(receipt, "previous-config"))?;
        receipt.sync_all()?;
        parent.sync_all()?;
    }
    write_receipt(place.ids, receipt, "done", place.root)
}

/// The private home of `place` that `purpose` names, published to `account`
/// once complete: an application's with its `.td/app/APP`, and `former`'s
/// state moved into it when there is one; a workload's empty. Only
/// application homes migrate, so only they take the migration lock; a
/// workload's is made under the principal lock alone.
fn home(place: &Place, purpose: Purpose, account: Owner, fresh: bool) -> Result<(), String> {
    let (root, ids) = (place.root, place.ids);
    let result = (|| {
        let base = root_chain(place, purpose.homes())?;
        let _migration = match purpose {
            Purpose::Application { .. } => Some(migration_lock(ids, &base, root)?),
            Purpose::Workload => None,
        };
        let mut storage = [0; 32];
        let name = crate::account_component(&mut storage, account.0)?;
        let transition = personal_transition(place, &base, name, purpose, account)?;
        let purpose = match (purpose, &transition) {
            (Purpose::Application { application, .. }, Some(receipt))
                if receipt_exists(ids, receipt, "done", root)? =>
            {
                Purpose::Application {
                    application,
                    former: None,
                }
            }
            _ => purpose,
        };
        match directory(&at(&base, name)) {
            Ok(_) if fresh => {
                return Err(invalid("a new account's home already exists"));
            }
            Ok(existing) => {
                let metadata = existing.metadata()?;
                if matches_owner(ids, &metadata, account) {
                    // Published: the account may have changed its own
                    // home's mode, which must not refuse every later
                    // preparation; root restores 0700 through the
                    // unfollowed descriptor and keeps the contents.
                    if metadata.mode() & 0o7777 != 0o700 {
                        existing.set_permissions(Permissions::from_mode(0o700))?;
                        existing.sync_all()?;
                    }
                    if let Some(receipt) = &transition {
                        finish_transition(place, &existing, purpose, receipt)?;
                    }
                    return Ok(());
                }
                if !matches_owner(ids, &metadata, root) || metadata.mode() & 0o7777 & !0o700 != 0 {
                    return Err(invalid("home has invalid ownership or permissions"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let private = root_child(ids, &base, name, 0o700, root)?;
        match purpose {
            Purpose::Application {
                application,
                former,
            } => {
                let state = staging_child(ids, &private, ".td", 0o700, root, account)?;
                let applications = staging_child(ids, &state, "app", 0o700, root, account)?;
                migrate(ids, former, application, account, &applications, root)?;
                for child in [&applications, &state] {
                    ids.give(child, account)?;
                    child.sync_all()?;
                }
            }
            // Nothing is made inside; an unpublished home holding anything
            // was not left by this creation.
            Purpose::Workload => require_empty(&private)?,
        }
        // All child metadata and rename publications precede removal of this
        // root-owned barrier. Interrupted conversion stays inaccessible.
        ids.give(&private, account)?;
        private.sync_all()?;
        base.sync_all()?;
        if let Some(receipt) = &transition {
            finish_transition(place, &private, purpose, receipt)?;
        }
        Ok(())
    })();
    result.map_err(|error| match purpose {
        Purpose::Application { application, .. } => crate::allocation::format_in(
            place.admission,
            format_args!("prepare application {application} state: {error}"),
        )
        .unwrap_or_default(),
        Purpose::Workload => crate::allocation::format_in(
            place.admission,
            format_args!("prepare workload account {} home: {error}", account.0),
        )
        .unwrap_or_default(),
    })
}

fn legacy_parent(ids: &dyn Ownership, former: &ApplicationHome) -> io::Result<Option<File>> {
    let mut current = match directory(&former.home) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for name in [".td", "app"] {
        let metadata = current.metadata()?;
        if !matches_owner(ids, &metadata, (former.uid, former.gid)) || metadata.mode() & 0o022 != 0
        {
            return Err(invalid(
                "legacy application parent has another owner or permits other writers",
            ));
        }
        current = match directory(&at(&current, name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
    }
    let metadata = current.metadata()?;
    if !matches_owner(ids, &metadata, (former.uid, former.gid)) || metadata.mode() & 0o022 != 0 {
        return Err(invalid(
            "legacy application parent has another owner or permits other writers",
        ));
    }
    Ok(Some(current))
}

/// Moves `former`'s legacy tree into `target`, or with no `former` makes an
/// empty one; either way the result belongs to `account`. `root` owns what
/// an interrupted run left unpublished.
fn migrate(
    ids: &dyn Ownership,
    former: Option<&ApplicationHome>,
    application: &str,
    account: Owner,
    target: &File,
    root: Owner,
) -> io::Result<()> {
    // Without a former owner only the application's own inodes are valid.
    let owner = former.map_or(account, |former| (former.uid, former.gid));
    let destination = at(target, application);
    let needs_source = match directory(&destination) {
        Ok(entry) if matches_owner(ids, &entry.metadata()?, root) => {
            require_empty(&entry)?;
            true
        }
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error),
    };
    if needs_source {
        if let Some(source) = former
            .map(|former| legacy_parent(ids, former))
            .transpose()?
            .flatten()
        {
            let path = at(&source, application);
            match directory(&path) {
                Ok(old) => {
                    let metadata = old.metadata()?;
                    if !matches_owner(ids, &metadata, owner) {
                        return Err(invalid("legacy application root has another owner"));
                    }
                    // Refuse malformed legacy state before removing its human
                    // pathname. Startup ordering excludes writers between passes.
                    walk(
                        ids,
                        &old,
                        owner,
                        account,
                        metadata.dev(),
                        0,
                        &mut { MAX_ENTRIES },
                        false,
                    )?;
                    fs::rename(&path, &destination)?;
                    target.sync_all()?;
                    source.sync_all()?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if !exists(&destination)? {
            fs::DirBuilder::new().mode(0o700).create(&destination)?;
            let empty = directory(&destination)?;
            empty.set_permissions(Permissions::from_mode(0o700))?;
            ids.give(&empty, account)?;
            empty.sync_all()?;
            target.sync_all()?;
        }
    }
    let entry = directory(&destination)?;
    if matches_owner(ids, &entry.metadata()?, root) {
        require_empty(&entry)?;
        entry.set_permissions(Permissions::from_mode(0o700))?;
        ids.give(&entry, account)?;
        entry.sync_all()?;
    }
    let device = entry.metadata()?.dev();
    let mut remaining = MAX_ENTRIES;
    walk(ids, &entry, owner, account, device, 0, &mut remaining, true)?;
    target.sync_all()
}

fn require_empty(entry: &File) -> io::Result<()> {
    if fs::read_dir(at(entry, "."))?.next().transpose()?.is_some() {
        return Err(invalid(
            "interrupted empty creation contains unexpected state",
        ));
    }
    Ok(())
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn walk(
    ids: &dyn Ownership,
    directory: &File,
    former: (u32, u32),
    uid: (u32, u32),
    device: u64,
    depth: usize,
    remaining: &mut usize,
    change_owner: bool,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid(
            "application state exceeds the migration depth bound",
        ));
    }
    check_inode(ids, &directory.metadata()?, former, uid, device)?;
    for entry in fs::read_dir(at(directory, "."))? {
        *remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("application state exceeds the migration entry bound"))?;
        let path = at(directory, entry?.file_name());
        let metadata = fs::symlink_metadata(&path)?;
        check_inode(ids, &metadata, former, uid, device)?;
        if metadata.is_dir() {
            walk(
                ids,
                &self::directory(&path)?,
                former,
                uid,
                device,
                depth + 1,
                remaining,
                change_owner,
            )?;
        } else if metadata.is_file() {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(NOFOLLOW | NONBLOCK)
                .open(&path)?;
            check_inode(ids, &file.metadata()?, former, uid, device)?;
            if change_owner {
                ids.give(&file, uid)?;
                file.sync_all()?;
            }
        } else if metadata.file_type().is_symlink() {
            // Preserve the link text without following it. The retained
            // root-owned home excludes writers throughout this migration or
            // install-time creation, until it is published.
            if change_owner {
                ids.give_link(&path, uid)?;
            }
        } else {
            return Err(invalid("application state contains a special file"));
        }
    }
    if change_owner {
        ids.give(directory, uid)?;
        directory.sync_all()?;
    }
    Ok(())
}

fn check_inode(
    ids: &dyn Ownership,
    metadata: &Metadata,
    former: (u32, u32),
    uid: (u32, u32),
    device: u64,
) -> io::Result<()> {
    if (!matches_owner(ids, metadata, former) && !matches_owner(ids, metadata, uid))
        || metadata.dev() != device
        || (!metadata.is_dir() && metadata.nlink() != 1)
        || metadata.mode() & 0o6000 != 0
    {
        return Err(invalid(
            "application state inode has foreign ownership, links, mount, or privilege bits",
        ));
    }
    Ok(())
}

fn matches_owner(ids: &dyn Ownership, metadata: &Metadata, owner: Owner) -> bool {
    ids.of(metadata) == owner
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::workload_accounts::{Kind, SCRATCH_NAMES};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "td-app-state-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn convert(&self, limit: usize, depth: usize) -> io::Result<()> {
            let file = directory(&self.0)?;
            let metadata = file.metadata()?;
            let owner = (metadata.uid(), metadata.gid());
            walk(
                &Inodes,
                &file,
                owner,
                owner,
                metadata.dev(),
                depth,
                &mut { limit },
                true,
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Logical owners for a scratch tree, keyed by inode: an inode nobody
    /// gave an owner is root's, as everything root creates is. Every path
    /// then runs as any user, with no real chown.
    struct Logical {
        root: Owner,
        owners: std::cell::RefCell<std::collections::HashMap<(u64, u64), Owner>>,
    }

    impl Logical {
        fn set(&self, metadata: &Metadata, owner: Owner) {
            self.owners
                .borrow_mut()
                .insert((metadata.dev(), metadata.ino()), owner);
        }
    }

    impl Ownership for Logical {
        fn of(&self, metadata: &Metadata) -> Owner {
            self.owners
                .borrow()
                .get(&(metadata.dev(), metadata.ino()))
                .copied()
                .unwrap_or(self.root)
        }

        fn give(&self, file: &File, owner: Owner) -> io::Result<()> {
            self.set(&file.metadata()?, owner);
            Ok(())
        }

        fn give_link(&self, path: &Path, owner: Owner) -> io::Result<()> {
            self.set(&fs::symlink_metadata(path)?, owner);
            Ok(())
        }
    }

    const ROOT: Owner = (0, 0);
    const ACCOUNT: Owner = (66560, 66560);
    const WORKLOAD: Owner = (98304, 98304);
    const HUMAN: Owner = (1000, 1000);

    /// A scratch `applications` tree owned by root, and a human home.
    struct Homes {
        temp: td_fs::TempDir,
        ids: Logical,
        root: Owner,
        account: Owner,
        human: ApplicationHome,
    }

    #[test]
    fn a_published_workload_can_be_prepared_with_no_remaining_attempts() {
        let homes = Homes::new();
        let empty = crate::allocation::Alloc::new(0);
        let place = Place {
            admission: &empty,
            ..homes.place()
        };
        crate::allocation::with_reservation_limit(0, || {
            workload(&place, WORKLOAD, true).unwrap();
            let marker = homes.scratch_tree().join("tmp/preserved");
            fs::write(&marker, b"keep").unwrap();
            workload(&place, WORKLOAD, false).unwrap();
            assert_eq!(fs::read(&marker).unwrap(), b"keep");
            let refused = workload(&place, WORKLOAD, true).unwrap_err();
            assert!(refused.is_empty());
            assert_eq!(fs::read(&marker).unwrap(), b"keep");
        });
    }

    #[test]
    fn invalid_account_inputs_refuse_before_touching_state() {
        use crate::workload_accounts::Kind;
        let homes = Homes::new();
        let mut former = homes.human.clone();
        crate::allocation::with_reservation_limit(0, || {
            for attempts in [0, 1] {
                let policy = || crate::allocation::Alloc::new(attempts);
                former.gid = 0;
                let gid_error = prepare(&policy(), &former, "photo", ACCOUNT.0).unwrap_err();
                former.gid = HUMAN.1;
                former.uid = 0;
                let owner_error = prepare(&policy(), &former, "photo", ACCOUNT.0).unwrap_err();
                former.uid = HUMAN.0;
                let app_error = create(&policy(), "/", ACCOUNT.0, true).unwrap_err();
                let workload_error =
                    create_workload(&policy(), Kind::Application, WORKLOAD.0, false).unwrap_err();
                for (actual, reason) in [
                    (
                        gid_error,
                        "application migration requires a nonzero, non-sentinel human gid",
                    ),
                    (owner_error, "invalid application state identity"),
                    (app_error, "invalid application state identity"),
                    (workload_error, "invalid workload account uid"),
                ] {
                    assert_eq!(actual, if attempts == 0 { "" } else { reason });
                }
            }
        });
    }

    #[test]
    fn existing_account_errors_come_from_the_caller_allowance() {
        let homes = Homes::new();
        homes.create(true).unwrap();
        homes.workload(true).unwrap();
        crate::allocation::with_reservation_limit(0, || {
            for (phase, prefix) in [
                "prepare workload account 98304 home:",
                "prepare workload account 98304 scratch tree:",
                "prepare application photo state:",
            ]
            .iter()
            .enumerate()
            {
                let mut admitted = false;
                for attempts in 0..32 {
                    let policy = crate::allocation::Alloc::new(attempts);
                    let place = Place {
                        admission: &policy,
                        ..homes.place()
                    };
                    let result = match phase {
                        0 => home(&place, Purpose::Workload, WORKLOAD, true),
                        1 => scratch(&place, WORKLOAD, true),
                        _ => home(
                            &place,
                            Purpose::Application {
                                application: "photo",
                                former: None,
                            },
                            homes.account,
                            true,
                        ),
                    };
                    let error = result.unwrap_err();
                    if !error.is_empty() {
                        assert!(error.starts_with(prefix), "{error}");
                        assert!(attempts > 0);
                        admitted = true;
                        break;
                    }
                }
                assert!(admitted, "{prefix}");
            }
        });
    }

    impl Homes {
        fn new() -> Self {
            let temp = td_fs::TempDir::new("td-app-homes").unwrap();
            let homes = Self {
                human: ApplicationHome {
                    home: temp.path().join("human"),
                    uid: HUMAN.0,
                    gid: HUMAN.1,
                },
                temp,
                ids: Logical {
                    root: ROOT,
                    owners: Default::default(),
                },
                root: ROOT,
                account: ACCOUNT,
            };
            homes.left(&homes.human.home, HUMAN);
            homes
        }

        fn place(&self) -> Place<'_> {
            Place {
                top: self.temp.path().to_str().unwrap(),
                chain: &[],
                root: self.root,
                ids: &self.ids,
                admission: &crate::TEST_ADMISSION,
            }
        }

        fn home(&self) -> PathBuf {
            self.temp
                .path()
                .join("applications")
                .join(self.account.0.to_string())
        }

        fn create(&self, fresh: bool) -> Result<(), String> {
            let purpose = Purpose::Application {
                application: "photo",
                former: None,
            };
            home(&self.place(), purpose, self.account, fresh)
        }

        fn workload(&self, fresh: bool) -> Result<(), String> {
            workload(&self.place(), WORKLOAD, fresh)
        }

        fn scratch_tree(&self) -> PathBuf {
            self.temp
                .path()
                .join("workload-scratch")
                .join(WORKLOAD.0.to_string())
        }

        fn workload_home(&self) -> PathBuf {
            self.temp
                .path()
                .join("workloads")
                .join(WORKLOAD.0.to_string())
        }

        fn boot(&self, application: &str, uid: u32) -> Result<(), String> {
            boot(&self.place(), &self.human, application, uid, self.account)
        }

        fn set(&self, path: &Path, owner: Owner) {
            self.ids.set(&fs::symlink_metadata(path).unwrap(), owner);
        }

        /// A directory at `path` owned by `owner`, as a crashed run left it.
        fn left(&self, path: &Path, owner: Owner) {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            self.set(path, owner);
        }

        /// A file at `path` holding the human's bytes, owned by `owner`.
        fn record(&self, path: &Path, owner: Owner) {
            fs::write(path, b"the human's").unwrap();
            self.set(path, owner);
        }

        /// The human's legacy `.td/app/APP`, holding one record.
        fn legacy(&self, application: &str) -> PathBuf {
            let mut path = self.human.home.clone();
            for name in [".td", "app", application] {
                path = path.join(name);
                self.left(&path, HUMAN);
            }
            let record = path.join("record");
            self.record(&record, HUMAN);
            record
        }

        fn owner(&self, path: &Path) -> Owner {
            self.ids.of(&fs::symlink_metadata(path).unwrap())
        }
    }

    #[test]
    fn mail_and_news_prefer_active_human_state_and_archive_the_old_home_once() {
        for application in ["mail", "news"] {
            let homes = Homes::new();
            homes.create(false).unwrap();
            let old = homes.home().join("old-record");
            homes.record(&old, homes.account);
            let current = homes.legacy(application);
            fs::write(&current, b"current").unwrap();
            homes.boot(application, 65537).unwrap();
            let active = homes
                .home()
                .join(".td/app")
                .join(application)
                .join("record");
            assert_eq!(fs::read(&active).unwrap(), b"current");
            assert_eq!(homes.ids.of(&fs::metadata(&active).unwrap()), homes.account);
            assert!(!current.exists());
            let transition = homes
                .temp
                .path()
                .join("applications/.mail-news-transition")
                .join(application);
            assert_eq!(
                fs::read(transition.join("previous-home/old-record")).unwrap(),
                b"the human's"
            );
            assert_eq!(fs::metadata(&transition).unwrap().mode() & 0o7777, 0o700);
            assert!(transition.join("prepared").is_file());
            assert!(transition.join("done").is_file());
            // A later human recreation cannot replace the application's state.
            homes.left(current.parent().unwrap(), HUMAN);
            homes.record(&current, HUMAN);
            homes.boot(application, 65537).unwrap();
            assert_eq!(fs::read(&active).unwrap(), b"current");
            assert!(current.exists());
            // Even losing the private home after completion does not import it again.
            fs::remove_dir_all(homes.home()).unwrap();
            homes.boot(application, 65537).unwrap();
            assert!(!active.exists());
            assert!(current.exists());
        }
    }

    #[test]
    fn mail_transition_resumes_after_archive_and_after_preparation() {
        for prepared in [false, true] {
            let homes = Homes::new();
            homes.create(false).unwrap();
            let current = homes.legacy("mail");
            let base = root_chain(&homes.place(), "applications").unwrap();
            let transitions =
                root_child(&homes.ids, &base, ".mail-news-transition", 0o700, ROOT).unwrap();
            let receipt = root_child(&homes.ids, &transitions, "mail", 0o700, ROOT).unwrap();
            fs::rename(homes.home(), at(&receipt, "previous-home")).unwrap();
            if prepared {
                write_receipt(&homes.ids, &receipt, "prepared", ROOT).unwrap();
                homes.left(&homes.home(), ROOT);
            }
            homes.boot("mail", 65537).unwrap();
            assert!(!current.exists());
            assert!(homes.home().join(".td/app/mail/record").is_file());
            assert!(at(&receipt, "previous-home/.td/app/photo").is_dir());
            assert!(receipt_exists(&homes.ids, &receipt, "done", ROOT).unwrap());
        }
    }

    #[test]
    fn malformed_active_state_is_refused_before_archiving_the_old_home() {
        let homes = Homes::new();
        homes.create(false).unwrap();
        let current = homes.legacy("mail");
        fs::hard_link(&current, current.with_file_name("linked")).unwrap();
        assert!(homes.boot("mail", 65537).is_err());
        assert!(homes.home().join(".td/app/photo").is_dir());
        assert!(current.exists());
        assert!(!homes
            .temp
            .path()
            .join("applications/.mail-news-transition/mail/previous-home")
            .exists());
    }

    #[test]
    fn old_private_configuration_never_becomes_a_fallback_for_a_missing_grant() {
        for migrated in [false, true] {
            let homes = Homes::new();
            home(
                &homes.place(),
                Purpose::Application {
                    application: "mail",
                    former: None,
                },
                homes.account,
                false,
            )
            .unwrap();
            let (application, owner) = if migrated {
                let record = homes.legacy("mail");
                (record.parent().unwrap().to_path_buf(), HUMAN)
            } else {
                (homes.home().join(".td/app/mail"), homes.account)
            };
            let config = application.join("config");
            homes.left(&config, owner);
            homes.left(&config.join("td-mail"), owner);
            homes.record(&config.join("td-mail/config.toml"), owner);
            homes.record(&config.join("td-mail/mail.password"), owner);
            homes.boot("mail", 65537).unwrap();
            let config = homes.home().join(".td/app/mail/config");
            assert!(
                !config.exists(),
                "private fallback survived, migrated={migrated}"
            );
            let archive = homes
                .temp
                .path()
                .join("applications/.mail-news-transition/mail/previous-config/td-mail");
            assert_eq!(
                fs::read(archive.join("mail.password")).unwrap(),
                b"the human's"
            );
            assert_eq!(
                fs::read(archive.join("config.toml")).unwrap(),
                b"the human's"
            );
            homes.boot("mail", 65537).unwrap();
            assert!(!config.exists());
            // A post-cutover private config belongs to the application: boot
            // must not repeatedly archive or overwrite it.
            homes.left(&config, homes.account);
            homes.record(&config.join("new"), homes.account);
            homes.boot("mail", 65537).unwrap();
            assert!(config.join("new").is_file());
            assert!(archive.join("mail.password").is_file());
        }
    }

    #[test]
    fn configuration_archive_resumes_before_the_completion_receipt() {
        let homes = Homes::new();
        home(
            &homes.place(),
            Purpose::Application {
                application: "news",
                former: None,
            },
            homes.account,
            false,
        )
        .unwrap();
        let config = homes.home().join(".td/app/news/config");
        homes.left(&config, homes.account);
        homes.record(&config.join("old"), homes.account);
        let base = root_chain(&homes.place(), "applications").unwrap();
        let receipt = personal_transition(
            &homes.place(),
            &base,
            &homes.account.0.to_string(),
            Purpose::Application {
                application: "news",
                former: Some(&homes.human),
            },
            homes.account,
        )
        .unwrap()
        .unwrap();
        fs::rename(&config, at(&receipt, "previous-config")).unwrap();
        homes.boot("news", 65538).unwrap();
        assert!(!config.exists());
        assert_eq!(
            fs::read(at(&receipt, "previous-config/old")).unwrap(),
            b"the human's"
        );
        assert!(receipt_exists(&homes.ids, &receipt, "done", ROOT).unwrap());
    }

    /// An install's home is empty and the account's alone; a reinstall finds
    /// it as it stands, and a new row refuses it as another's leftover.
    #[test]
    fn an_install_creates_an_empty_home_of_the_accounts_own() {
        let homes = Homes::new();
        homes.create(true).unwrap();
        let home = homes.home();
        for path in [
            home.clone(),
            home.join(".td"),
            home.join(".td/app"),
            home.join(".td/app/photo"),
        ] {
            assert_eq!(homes.owner(&path), homes.account, "{}", path.display());
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o700);
        }
        assert_eq!(fs::read_dir(home.join(".td/app/photo")).unwrap().count(), 0);
        fs::write(home.join(".td/app/photo/kept"), b"state").unwrap();
        homes.create(false).unwrap();
        assert_eq!(fs::read(home.join(".td/app/photo/kept")).unwrap(), b"state");
        assert!(homes.create(true).is_err());
        assert_eq!(fs::read(home.join(".td/app/photo/kept")).unwrap(), b"state");
    }

    /// A sandbox's home is `workloads/UID`, empty and the account's alone at
    /// 0700, below a root-owned 0755 `workloads` made when absent; nothing
    /// of the human's and no application layout goes in. A repeat finds it
    /// as it stands; a new row refuses it as another's leftover.
    #[test]
    fn a_workload_home_is_empty_and_the_accounts_own() {
        let homes = Homes::new();
        let record = homes.legacy("photo");
        homes.workload(true).unwrap();
        let workloads = homes.temp.path().join("workloads");
        assert_eq!(homes.owner(&workloads), homes.root);
        assert_eq!(fs::metadata(&workloads).unwrap().mode() & 0o7777, 0o755);
        let home = homes.workload_home();
        assert_eq!(homes.owner(&home), WORKLOAD);
        assert_eq!(fs::metadata(&home).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        // No migration lock beside it, no application home, and the
        // human's state where it was.
        assert_eq!(fs::read_dir(&workloads).unwrap().count(), 1);
        assert!(!homes.temp.path().join("applications").exists());
        let scratch = homes.scratch_tree();
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 4);
        for name in SCRATCH_NAMES {
            let directory = scratch.join(name);
            assert_eq!(homes.owner(&directory), WORKLOAD);
            assert_eq!(fs::metadata(directory).unwrap().mode() & 0o7777, 0o1777);
        }
        // Preparing a sandbox from an older deployment creates its missing tree.
        fs::remove_dir_all(&scratch).unwrap();
        homes.workload(false).unwrap();
        fs::write(scratch.join("tmp/kept"), b"temp").unwrap();
        assert_eq!(fs::read(&record).unwrap(), b"the human's");
        fs::write(home.join("kept"), b"state").unwrap();
        homes.workload(false).unwrap();
        assert_eq!(fs::read(scratch.join("tmp/kept")).unwrap(), b"temp");
        assert_eq!(fs::read(home.join("kept")).unwrap(), b"state");
        assert!(homes.workload(true).is_err());
        assert_eq!(fs::read(home.join("kept")).unwrap(), b"state");
    }

    /// A workspace's account also gets its scratch tree: a root-owned 0755
    /// `workload-scratch` made when absent, holding the account's tree,
    /// root's of the account's group at 0710, whose four directories are
    /// the account's at 1777 and empty. A repeat keeps what they hold and
    /// restores the modes the account changed; a new row refuses the tree
    /// as another's leftover.
    #[test]
    fn a_workspace_gets_a_scratch_tree_of_four_directories_of_its_own() {
        let homes = Homes::new();
        homes.workload(true).unwrap();
        assert_eq!(homes.owner(&homes.workload_home()), WORKLOAD);
        let base = homes.temp.path().join("workload-scratch");
        assert_eq!(homes.owner(&base), homes.root);
        assert_eq!(fs::metadata(&base).unwrap().mode() & 0o7777, 0o755);
        let tree = homes.scratch_tree();
        assert_eq!(homes.owner(&tree), (homes.root.0, WORKLOAD.1));
        assert_eq!(fs::metadata(&tree).unwrap().mode() & 0o7777, 0o710);
        let mut names: Vec<String> = fs::read_dir(&tree)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["run", "shm", "tmp", "var-tmp"]);
        for name in SCRATCH_NAMES {
            let path = tree.join(name);
            assert_eq!(homes.owner(&path), WORKLOAD, "{name}");
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o1777);
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        }
        fs::write(tree.join("tmp/kept"), b"state").unwrap();
        for (name, mode) in [("tmp", 0o700), ("run", 0o2755), ("shm", 0o500)] {
            fs::set_permissions(tree.join(name), Permissions::from_mode(mode)).unwrap();
        }
        homes.workload(false).unwrap();
        assert_eq!(fs::read(tree.join("tmp/kept")).unwrap(), b"state");
        for name in SCRATCH_NAMES {
            let path = tree.join(name);
            assert_eq!(homes.owner(&path), WORKLOAD, "{name}");
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o1777);
        }
        assert_eq!(fs::metadata(&tree).unwrap().mode() & 0o7777, 0o710);
        // A new row refuses the tree, whose home it refuses first; the
        // tree's own preparation refuses it too, apart from the home's.
        assert!(homes.workload(true).is_err());
        assert!(scratch(&homes.place(), WORKLOAD, true).is_err());
        assert_eq!(fs::read(tree.join("tmp/kept")).unwrap(), b"state");
    }

    /// A scratch tree root left unpublished is completed when its
    /// directories are empty, and a directory root made but did not give
    /// is given; a planted file, a directory or tree of another owner or
    /// wider mode, and a link in a directory's place refuse.
    #[test]
    fn a_scratch_tree_completes_only_an_empty_interrupted_creation() {
        let interrupted = || {
            let homes = Homes::new();
            let base = homes.temp.path().join("workload-scratch");
            homes.left(&base, homes.root);
            fs::set_permissions(&base, Permissions::from_mode(0o755)).unwrap();
            let tree = homes.scratch_tree();
            homes.left(&tree, homes.root);
            homes.left(&tree.join("tmp"), homes.root);
            homes.left(&tree.join("var-tmp"), WORKLOAD);
            (homes, tree)
        };
        let (homes, tree) = interrupted();
        assert!(scratch(&homes.place(), WORKLOAD, true).is_err());
        assert_eq!(homes.owner(&tree), homes.root);
        scratch(&homes.place(), WORKLOAD, false).unwrap();
        assert_eq!(homes.owner(&tree), (homes.root.0, WORKLOAD.1));
        for name in SCRATCH_NAMES {
            assert_eq!(homes.owner(&tree.join(name)), WORKLOAD, "{name}");
            let mode = fs::metadata(tree.join(name)).unwrap().mode() & 0o7777;
            assert_eq!(mode, 0o1777, "{name}");
        }

        let (homes, tree) = interrupted();
        homes.record(&tree.join("tmp/planted"), HUMAN);
        assert!(scratch(&homes.place(), WORKLOAD, false).is_err());
        assert_eq!(homes.owner(&tree.join("tmp")), homes.root);
        assert_eq!(homes.owner(&tree), homes.root);

        let (homes, tree) = interrupted();
        homes.set(&tree.join("tmp"), HUMAN);
        assert!(scratch(&homes.place(), WORKLOAD, false).is_err());

        let (homes, tree) = interrupted();
        fs::set_permissions(tree.join("tmp"), Permissions::from_mode(0o755)).unwrap();
        assert!(scratch(&homes.place(), WORKLOAD, false).is_err());

        let (homes, tree) = interrupted();
        let elsewhere = homes.temp.path().join("elsewhere");
        homes.left(&elsewhere, WORKLOAD);
        std::os::unix::fs::symlink(&elsewhere, tree.join("shm")).unwrap();
        assert!(scratch(&homes.place(), WORKLOAD, false).is_err());

        for owner in [HUMAN, WORKLOAD, ACCOUNT] {
            let (homes, tree) = interrupted();
            homes.set(&tree, owner);
            assert!(
                scratch(&homes.place(), WORKLOAD, false).is_err(),
                "{owner:?}"
            );
        }
        let (homes, tree) = interrupted();
        fs::set_permissions(&tree, Permissions::from_mode(0o750)).unwrap();
        assert!(scratch(&homes.place(), WORKLOAD, false).is_err());
    }

    /// A workload home root left unpublished is completed when empty and
    /// refused when it holds anything, which no creation put there; a
    /// published home of another owner, a wrong mode or a link refuses.
    #[test]
    fn a_workload_home_completes_only_an_empty_interrupted_creation() {
        let homes = Homes::new();
        let workloads = homes.temp.path().join("workloads");
        homes.left(&workloads, homes.root);
        fs::set_permissions(&workloads, Permissions::from_mode(0o755)).unwrap();
        let home = homes.workload_home();
        homes.left(&home, homes.root);
        assert!(homes.workload(true).is_err());
        assert_eq!(homes.owner(&home), homes.root);
        homes.workload(false).unwrap();
        assert_eq!(homes.owner(&home), WORKLOAD);

        let homes = Homes::new();
        let workloads = homes.temp.path().join("workloads");
        homes.left(&workloads, homes.root);
        fs::set_permissions(&workloads, Permissions::from_mode(0o755)).unwrap();
        let home = homes.workload_home();
        homes.left(&home, homes.root);
        homes.record(&home.join("planted"), HUMAN);
        assert!(homes.workload(false).is_err());
        assert_eq!(homes.owner(&home), homes.root);

        for owner in [HUMAN, ACCOUNT] {
            let homes = Homes::new();
            homes.workload(true).unwrap();
            homes.set(&homes.workload_home(), owner);
            assert!(homes.workload(false).is_err(), "{owner:?}");
        }
        // The account changing its own home's mode costs it that mode, not
        // every later preparation: root restores 0700 and keeps what is in
        // it. A new row still refuses the home.
        for mode in [0o750, 0o755, 0o500, 0o2700] {
            let homes = Homes::new();
            homes.workload(true).unwrap();
            let home = homes.workload_home();
            fs::write(home.join("kept"), b"state").unwrap();
            fs::set_permissions(&home, Permissions::from_mode(mode)).unwrap();
            homes.workload(false).unwrap();
            assert_eq!(
                fs::metadata(&home).unwrap().mode() & 0o7777,
                0o700,
                "{mode:o}"
            );
            assert_eq!(homes.owner(&home), WORKLOAD);
            assert_eq!(fs::read(home.join("kept")).unwrap(), b"state");
            assert!(homes.workload(true).is_err());
        }

        let homes = Homes::new();
        let elsewhere = homes.temp.path().join("elsewhere");
        homes.left(&elsewhere, homes.root);
        std::os::unix::fs::symlink(&elsewhere, homes.temp.path().join("workloads")).unwrap();
        assert!(homes.workload(true).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    /// An application's published home whose mode its account changed is
    /// restored to 0700 by an install and by boot, contents kept, rather
    /// than failing every later preparation.
    #[test]
    fn an_application_home_the_account_rechmodded_is_restored() {
        let homes = Homes::new();
        homes.create(true).unwrap();
        let home = homes.home();
        fs::write(home.join(".td/app/photo/kept"), b"state").unwrap();
        fs::set_permissions(&home, Permissions::from_mode(0o755)).unwrap();
        homes.create(false).unwrap();
        assert_eq!(fs::metadata(&home).unwrap().mode() & 0o7777, 0o700);
        fs::set_permissions(&home, Permissions::from_mode(0o711)).unwrap();
        homes.boot("photo", 66560).unwrap();
        assert_eq!(fs::metadata(&home).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(homes.owner(&home), homes.account);
        assert_eq!(fs::read(home.join(".td/app/photo/kept")).unwrap(), b"state");
    }

    #[test]
    fn a_workload_home_takes_only_a_workload_uid_and_kind() {
        for kind in [Kind::Sandbox, Kind::Workspace] {
            for uid in [0, 1000, 65536, 98303, 131072, u32::MAX] {
                assert_eq!(
                    create_workload(&crate::TEST_ADMISSION, kind, uid, true).unwrap_err(),
                    "invalid workload account uid"
                );
            }
        }
        assert_eq!(
            create_workload(&crate::TEST_ADMISSION, Kind::Application, 98304, true).unwrap_err(),
            "invalid workload account uid"
        );
    }

    /// A run killed before publication leaves root-owned state, which a
    /// retry (the row already published, so not fresh) completes; a new row
    /// refuses even that.
    #[test]
    fn a_retry_completes_root_owned_interrupted_creation() {
        let homes = Homes::new();
        let home = homes.home();
        let applications = homes.temp.path().join("applications");
        homes.left(&applications, homes.root);
        fs::set_permissions(&applications, Permissions::from_mode(0o755)).unwrap();
        for path in [
            home.clone(),
            home.join(".td"),
            home.join(".td/app"),
            home.join(".td/app/photo"),
        ] {
            homes.left(&path, homes.root);
        }
        assert!(homes.create(true).is_err());
        assert_eq!(homes.owner(&home), homes.root);
        homes.create(false).unwrap();
        for path in [home.clone(), home.join(".td/app/photo")] {
            assert_eq!(homes.owner(&path), homes.account);
        }
    }

    /// The human's inodes inside an unpublished home, as an interrupted
    /// migration leaves them, are refused by a creation that migrates
    /// nothing, and stay as they were.
    #[test]
    fn creation_refuses_the_humans_inodes_in_an_unpublished_home() {
        let homes = Homes::new();
        let human = HUMAN;
        let home = homes.home();
        homes.left(&homes.temp.path().join("applications"), homes.root);
        fs::set_permissions(
            homes.temp.path().join("applications"),
            Permissions::from_mode(0o755),
        )
        .unwrap();
        for path in [home.clone(), home.join(".td"), home.join(".td/app")] {
            homes.left(&path, homes.root);
        }
        let moved = home.join(".td/app/photo");
        homes.left(&moved, human);
        let record = moved.join("record");
        homes.record(&record, human);
        assert!(homes.create(false).is_err());
        assert!(homes.boot("photo", 66560).is_err());
        assert_eq!(homes.owner(&home), homes.root);
        assert_eq!(homes.owner(&record), human);
        // Even a root-owned staging entry holding the human's file.
        fs::remove_file(&record).unwrap();
        homes.set(&moved, homes.root);
        homes.record(&record, human);
        assert!(homes.create(false).is_err());
        assert_eq!(homes.owner(&record), human);
    }

    /// Boot never moves the human's legacy state into an allocated account:
    /// not over the install's published home, which it accepts at once, and
    /// not over its interrupted one. Only a carried account's boot does.
    #[test]
    fn boot_migrates_the_humans_state_only_into_a_carried_account() {
        let homes = Homes::new();
        let record = homes.legacy("photo");
        homes.create(true).unwrap();
        homes.boot("photo", 66560).unwrap();
        assert_eq!(fs::read(&record).unwrap(), b"the human's");
        assert_eq!(
            fs::read_dir(homes.home().join(".td/app/photo"))
                .unwrap()
                .count(),
            0
        );

        let homes = Homes::new();
        let record = homes.legacy("photo");
        let home = homes.home();
        homes.left(&homes.temp.path().join("applications"), homes.root);
        fs::set_permissions(
            homes.temp.path().join("applications"),
            Permissions::from_mode(0o755),
        )
        .unwrap();
        homes.left(&home, homes.root);
        homes.boot("photo", 66560).unwrap();
        assert_eq!(fs::read(&record).unwrap(), b"the human's");
        assert_eq!(homes.owner(&home), homes.account);
        assert_eq!(fs::read_dir(home.join(".td/app/photo")).unwrap().count(), 0);

        let homes = Homes::new();
        let record = homes.legacy("firefox");
        homes.boot("firefox", 65536).unwrap();
        assert!(!record.exists());
        let moved = homes.home().join(".td/app/firefox/record");
        assert_eq!(fs::read(&moved).unwrap(), b"the human's");
        assert_eq!(homes.owner(&moved), homes.account);

        assert!(migrates(65536) && migrates(65539) && migrates(66559));
        assert!(!migrates(66560) && !migrates(98303));
    }

    #[test]
    fn conversion_preserves_bytes_modes_and_links_without_following_them() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("profile")).unwrap();
        let record = fixture.0.join("profile/cookies");
        fs::write(&record, b"opaque application state\0\xff").unwrap();
        fs::set_permissions(&record, Permissions::from_mode(0o600)).unwrap();
        let external = Fixture::new();
        let outside = external.0.join("untouched");
        fs::write(&outside, b"outside").unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&outside, fixture.0.join("lock")).unwrap();
        for _ in 0..2 {
            fixture.convert(100, 0).unwrap();
            assert_eq!(
                fs::read(&record).unwrap(),
                b"opaque application state\0\xff"
            );
            assert_eq!(fs::metadata(&record).unwrap().mode() & 0o7777, 0o600);
            assert_eq!(fs::read_link(fixture.0.join("lock")).unwrap(), outside);
            assert_eq!(fs::metadata(&outside).unwrap().mode() & 0o7777, 0o640);
            assert_eq!(fs::read(&outside).unwrap(), b"outside");
        }
    }

    #[test]
    fn preflight_checks_a_tree_without_changing_ownership_or_bytes() {
        let fixture = Fixture::new();
        let record = fixture.0.join("preferences");
        fs::write(&record, b"retained profile").unwrap();
        let directory = directory(&fixture.0).unwrap();
        let metadata = directory.metadata().unwrap();
        let owner = (metadata.uid(), metadata.gid());
        let original = fs::metadata(&record).unwrap();
        walk(
            &Inodes,
            &directory,
            owner,
            (owner.0.wrapping_add(1), owner.1),
            metadata.dev(),
            0,
            &mut 10,
            false,
        )
        .unwrap();
        let after = fs::metadata(&record).unwrap();
        assert_eq!(
            (after.uid(), after.gid(), after.mode()),
            (original.uid(), original.gid(), original.mode())
        );
        assert_eq!(fs::read(&record).unwrap(), b"retained profile");
        fs::hard_link(&record, fixture.0.join("alias")).unwrap();
        assert!(walk(
            &Inodes,
            &directory,
            owner,
            owner,
            metadata.dev(),
            0,
            &mut 10,
            false
        )
        .is_err());
        assert!(record.exists());
    }

    #[test]
    fn aliases_privilege_bits_and_bounds_refuse_conversion() {
        let fixture = Fixture::new();
        let file = fixture.0.join("file");
        fs::write(&file, b"retained").unwrap();
        fs::hard_link(&file, fixture.0.join("alias")).unwrap();
        assert!(fixture.convert(100, 0).is_err());
        fs::remove_file(fixture.0.join("alias")).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o4600)).unwrap();
        assert!(fixture.convert(100, 0).is_err());
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        assert!(fixture.convert(0, 0).is_err());
        assert!(fixture.convert(100, MAX_DEPTH + 1).is_err());
        fixture.convert(100, 0).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"retained");
        let metadata = fs::metadata(&file).unwrap();
        let owner = (metadata.uid(), metadata.gid());
        assert!(check_inode(
            &Inodes,
            &metadata,
            (u32::MAX, 0),
            (0, u32::MAX),
            metadata.dev()
        )
        .is_err());
        assert!(check_inode(
            &Inodes,
            &metadata,
            owner,
            owner,
            metadata.dev().wrapping_add(1)
        )
        .is_err());
    }
}
