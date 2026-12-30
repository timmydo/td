//! EXDEV moves publish a complete private copy before removing any originals.
use crate::allocation::{self, Alloc};
use crate::fileops::child;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes, Metadata, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    fchown, symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::path::{Path, PathBuf};

const O_PATH: i32 = 0o10000000;
const O_DIRECTORY: i32 = 0o200000;
const O_NOFOLLOW: i32 = 0o400000;
const O_NONBLOCK: i32 = 0o4000;
const O_NOCTTY: i32 = 0o400;

fn same(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn unchanged(old: &Metadata, now: &Metadata) -> bool {
    same(old, now)
        && old.mode() == now.mode()
        && old.uid() == now.uid()
        && old.gid() == now.gid()
        && old.len() == now.len()
        && old.mtime() == now.mtime()
        && old.mtime_nsec() == now.mtime_nsec()
}

// Populating a directory changes its metadata. Publishing a file can
// change ctime and the link count, but must leave its data intact.
fn matches_copy(expected: &Metadata, actual: &Metadata) -> bool {
    if expected.is_dir() {
        same(expected, actual)
    } else {
        unchanged(expected, actual)
    }
}

fn check(condition: bool) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

fn verify(old: &Metadata, now: &Metadata) -> io::Result<()> {
    check(
        unchanged(old, now)
            && old.nlink() == now.nlink()
            && old.ctime() == now.ctime()
            && old.ctime_nsec() == now.ctime_nsec(),
    )
}

// Every child name is a single literal component under a held directory.
fn anchor<'a>(dir: &File, buf: &'a mut [u8; 48]) -> io::Result<&'a Path> {
    let path = allocation::format_into(buf, format_args!("/proc/self/fd/{}", dir.as_raw_fd()))
        .map_err(|_| ErrorKind::InvalidInput)?;
    Ok(Path::new(path))
}

// A bind mount can share the parent's device. Never empty a mounted
// directory and learn only from the final rmdir that it cannot be moved.
fn mount_id(dir: &File) -> io::Result<u64> {
    let mut path = [0; 48];
    let name = allocation::format_into(
        &mut path,
        format_args!("/proc/self/fdinfo/{}", dir.as_raw_fd()),
    )
    .map_err(|_| ErrorKind::InvalidInput)?;
    let mut file = File::open(name)?;
    let mut buf = [0; 512];
    let mut used = 0;
    loop {
        let n = file.read(buf.get_mut(used..).ok_or(ErrorKind::InvalidData)?)?;
        if n == 0 {
            break;
        }
        used += n;
    }
    std::str::from_utf8(buf.get(..used).ok_or(ErrorKind::InvalidData)?)
        .map_err(|_| ErrorKind::InvalidData)?
        .split_inclusive('\n')
        .find_map(|line| {
            line.strip_prefix("mnt_id:")?
                .strip_suffix('\n')?
                .trim()
                .parse()
                .ok()
        })
        .ok_or(ErrorKind::InvalidData.into())
}

fn parent_path(operand: &Path) -> &Path {
    operand
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn parent(a: &Alloc, operand: &Path) -> io::Result<(File, PathBuf)> {
    let name = operand
        .as_os_str()
        .as_bytes()
        .rsplit(|b| *b == b'/')
        .find(|s| !s.is_empty())
        .ok_or(ErrorKind::InvalidInput)?;
    if matches!(name, b"." | b"..") {
        return Err(ErrorKind::InvalidInput.into());
    }
    let dir = File::options()
        .read(true)
        .custom_flags(O_DIRECTORY | O_PATH)
        .open(parent_path(operand))?;
    let path = child(a, anchor(&dir, &mut [0; 48])?, OsStr::from_bytes(name))?;
    Ok((dir, path))
}

fn existing(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// FAT can mask permissions and an unprivileged move cannot always
// reproduce the original ownership. Never suppress storage failures.
fn optional_metadata(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

fn requested_mode(owner: io::Result<()>, mode: u32, same_group: bool) -> io::Result<u32> {
    optional_metadata(owner)?;
    let mut mode = mode & 0o777;
    if !same_group {
        // An unrelated group can have at most the permissions held in
        // common by the old group and everyone else.
        let shared = (mode >> 3) & mode & 7;
        mode = (mode & 0o700) | (shared << 3) | shared;
    }
    Ok(mode)
}

fn confirm_mode(chmod: io::Result<()>, requested: u32, actual: u32) -> io::Result<()> {
    optional_metadata(chmod)?;
    if actual & 0o6077 & !requested != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn restore(file: &File, original: &Metadata) -> io::Result<()> {
    let new = file.metadata()?;
    let owner = if new.uid() != original.uid() || new.gid() != original.gid() {
        fchown(file, Some(original.uid()), Some(original.gid()))
    } else {
        Ok(())
    };
    let mode = requested_mode(
        owner,
        original.mode(),
        file.metadata()?.gid() == original.gid(),
    )?;
    let chmod = file.set_permissions(Permissions::from_mode(mode));
    confirm_mode(chmod, mode, file.metadata()?.mode())?;
    file.set_times(
        FileTimes::new()
            .set_accessed(original.accessed()?)
            .set_modified(original.modified()?),
    )?;
    file.sync_all()
}

struct Entry {
    parent: Option<usize>,
    name: OsString,
    original: Metadata,
    copy: Metadata,
    previous_link: Option<usize>,
}

#[derive(Default)]
struct Journal {
    entries: Vec<Entry>,
    // One slot per directory suffices for every ancestor chain, including
    // failure cleanup and removal when no more reservations are possible.
    chain: Vec<usize>,
}

#[derive(Clone, Copy)]
struct Tree<'a> {
    root: &'a Path,
    mount: u64,
    copy: bool,
}

struct Leaf<'a> {
    path: &'a Path,
    _parent: Option<File>,
}

impl Tree<'_> {
    fn path<'a>(
        &'a self,
        parent: Option<&File>,
        entry: &Entry,
        buf: &'a mut [u8; 4096],
    ) -> io::Result<&'a Path> {
        let Some(dir) = parent else {
            return Ok(self.root);
        };
        let mut out = buf.as_mut_slice();
        write!(out, "/proc/self/fd/{}/", dir.as_raw_fd())?;
        out.write_all(entry.name.as_bytes())?;
        let left = out.len();
        let bytes = buf.get(..buf.len() - left).ok_or(ErrorKind::InvalidInput)?;
        Ok(Path::new(OsStr::from_bytes(bytes)))
    }

    fn open(self, path: &Path, entry: &Entry, flags: i32) -> io::Result<File> {
        let dir = File::options()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW | flags)
            .open(path)?;
        let expected = if self.copy {
            &entry.copy
        } else {
            &entry.original
        };
        check(same(expected, &dir.metadata()?))?;
        if mount_id(&dir)? != self.mount {
            return Err(ErrorKind::ResourceBusy.into());
        }
        Ok(dir)
    }

    // Reopen from the pinned root parent, dropping each preceding handle
    // only once the next component's identity and mount have been checked.
    fn locate<'a>(
        &'a self,
        entry: &Entry,
        entries: &[Entry],
        chain: &mut [usize],
        buf: &'a mut [u8; 4096],
    ) -> io::Result<Leaf<'a>> {
        let mut depth = 0;
        let mut next = entry.parent;
        while let Some(index) = next {
            *chain.get_mut(depth).ok_or(ErrorKind::InvalidData)? = index;
            depth += 1;
            next = entries.get(index).ok_or(ErrorKind::InvalidData)?.parent;
        }
        let mut parent = None;
        for &index in chain
            .get(..depth)
            .ok_or(ErrorKind::InvalidData)?
            .iter()
            .rev()
        {
            let dir = entries.get(index).ok_or(ErrorKind::InvalidData)?;
            let mut temp = [0; 4096];
            let path = self.path(parent.as_ref(), dir, &mut temp)?;
            parent = Some(self.open(path, dir, O_PATH)?);
        }
        Ok(Leaf {
            path: self.path(parent.as_ref(), entry, buf)?,
            _parent: parent,
        })
    }
}

fn directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(path)
}

fn regular(source: &Path, staged: &Path, original: &Metadata) -> io::Result<Metadata> {
    let input = File::options()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)
        .open(source)?;
    verify(original, &input.metadata()?)?;
    let mut output = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(staged)?;
    let saved = output.metadata()?;
    let result = (|| {
        let mut limited = (&input).take(original.len().saturating_add(1));
        let count = io::copy(&mut limited, &mut output)?;
        check(count == original.len())?;
        verify(original, &input.metadata()?)?;
        restore(&output, original)?;
        output.metadata()
    })();
    if result.is_err() {
        discard(staged, &saved);
    }
    result
}

// Reserve the journal slot before creating its entry.
impl Journal {
    fn copy_one(
        &mut self,
        a: &Alloc,
        trees: (Tree<'_>, Tree<'_>),
        target_parent: &Metadata,
        source: &Path,
        staged: &Path,
        child_name: Option<(usize, OsString)>,
    ) -> io::Result<()> {
        let original = fs::symlink_metadata(source)?;
        if let Some(root) = self.entries.first() {
            check(original.dev() == root.original.dev())?;
        }
        allocation::reserve_vec(a, &mut self.entries, 1).map_err(|_| ErrorKind::OutOfMemory)?;
        let mut previous_link = None;
        let copy = if original.is_dir() {
            check(!same(target_parent, &original))?;
            let input = directory(source)?;
            if mount_id(&input)? != trees.0.mount {
                return Err(ErrorKind::ResourceBusy.into());
            }
            verify(&original, &input.metadata()?)?;
            allocation::push_in(a, &mut self.chain, 0).map_err(|_| ErrorKind::OutOfMemory)?;
            fs::DirBuilder::new().mode(0o700).create(staged)?;
            fs::symlink_metadata(staged)?
        } else if original.is_file() || original.is_symlink() {
            let leaf = File::options()
                .read(true)
                .custom_flags(O_PATH | O_NOFOLLOW)
                .open(source)?;
            if mount_id(&leaf)? != trees.0.mount {
                return Err(ErrorKind::ResourceBusy.into());
            }
            verify(&original, &leaf.metadata()?)?;
            let prior = (original.nlink() > 1)
                .then(|| {
                    self.entries
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, e)| same(&e.original, &original))
                })
                .flatten();
            if let Some((index, e)) = prior {
                verify(&e.original, &original)?;
                let mut buf = [0; 4096];
                let held = trees
                    .1
                    .locate(e, &self.entries, &mut self.chain, &mut buf)?;
                check(matches_copy(&e.copy, &fs::symlink_metadata(held.path)?))?;
                fs::hard_link(held.path, staged)?;
                previous_link = Some(index);
                fs::symlink_metadata(staged)?
            } else if original.is_symlink() {
                symlink(fs::read_link(source)?, staged)?;
                fs::symlink_metadata(staged)?
            } else {
                regular(source, staged, &original)?
            }
        } else {
            return Err(ErrorKind::Unsupported.into());
        };
        let (parent, name) = match child_name {
            Some((index, name)) => (Some(index), name),
            None => (None, OsString::new()),
        };
        allocation::push_in(
            a,
            &mut self.entries,
            Entry {
                parent,
                name,
                original,
                copy,
                previous_link,
            },
        )
        .map_err(|_| ErrorKind::OutOfMemory.into())
    }

    fn populate(
        &mut self,
        a: &Alloc,
        src: Tree<'_>,
        dst: Tree<'_>,
        target_parent: &Metadata,
    ) -> io::Result<()> {
        self.copy_one(a, (src, dst), target_parent, src.root, dst.root, None)?;
        let mut cursor = 0;
        while let Some(entry) = self.entries.get(cursor) {
            let index = cursor;
            cursor += 1;
            if !entry.original.is_dir() {
                continue;
            }
            let mut buf = [0; 4096];
            let input = {
                let held = src.locate(entry, &self.entries, &mut self.chain, &mut buf)?;
                src.open(held.path, entry, 0)?
            };
            let output = {
                let held = dst.locate(entry, &self.entries, &mut self.chain, &mut buf)?;
                dst.open(held.path, entry, 0)?
            };
            let (mut from, mut to) = ([0; 48], [0; 48]);
            let source = anchor(&input, &mut from)?;
            let target = anchor(&output, &mut to)?;
            for item in fs::read_dir(source)? {
                let name = item?.file_name();
                self.copy_one(
                    a,
                    (src, dst),
                    target_parent,
                    &child(a, source, &name)?,
                    &child(a, target, &name)?,
                    Some((index, name)),
                )?;
            }
        }
        // Finish children before applying their parent's mode and dates.
        for entry in self.entries.iter().rev() {
            if entry.original.is_dir() {
                let mut buf = [0; 4096];
                let held = dst.locate(entry, &self.entries, &mut self.chain, &mut buf)?;
                restore(&dst.open(held.path, entry, 0)?, &entry.original)?;
            }
        }
        for entry in &self.entries {
            let mut buf = [0; 4096];
            let held = src.locate(entry, &self.entries, &mut self.chain, &mut buf)?;
            verify(&entry.original, &fs::symlink_metadata(held.path)?)?;
            let held = dst.locate(entry, &self.entries, &mut self.chain, &mut buf)?;
            check(matches_copy(&entry.copy, &fs::symlink_metadata(held.path)?))?;
        }
        Ok(())
    }
}

fn discard(path: &Path, expected: &Metadata) {
    if fs::symlink_metadata(path).is_ok_and(|m| same(expected, &m)) {
        if expected.is_dir() {
            let _ = fs::remove_dir(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

struct Stage {
    path: PathBuf,
    dir: File,
    root: PathBuf,
    mount: u64,
    journal: Journal,
    published: bool,
}

impl Stage {
    fn new(a: &Alloc, parent: &File) -> io::Result<Self> {
        let mut bytes = [0; 16];
        td_primitives::random::fill(&mut bytes).map_err(|_| ErrorKind::Other)?;
        let mut buf = [0; 48];
        let name = allocation::format_into(
            &mut buf,
            format_args!(".td-mv-{:032x}", u128::from_le_bytes(bytes)),
        )
        .map_err(|_| ErrorKind::InvalidInput)?;
        let path = child(a, anchor(parent, &mut [0; 48])?, OsStr::new(name))?;
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let saved = fs::symlink_metadata(&path)?;
        let (dir, root, mount) = directory(&path)
            .and_then(|f| {
                check(same(&saved, &f.metadata()?) && saved.mode() & 0o077 == 0)?;
                let root = child(a, anchor(&f, &mut [0; 48])?, OsStr::new("item"))?;
                let mount = mount_id(&f)?;
                Ok((f, root, mount))
            })
            .inspect_err(|_| discard(&path, &saved))?;
        Ok(Self {
            path,
            dir,
            root,
            mount,
            journal: Journal::default(),
            published: false,
        })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published {
            let tree = Tree {
                root: &self.root,
                mount: self.mount,
                copy: true,
            };
            let Journal { entries, chain } = &mut self.journal;
            let mut buf = [0; 4096];
            for entry in entries.iter().filter(|e| e.copy.is_dir()) {
                if let Ok(held) = tree.locate(entry, entries, chain, &mut buf) {
                    if let Ok(dir) = tree.open(held.path, entry, O_PATH) {
                        if let Ok(path) = anchor(&dir, &mut [0; 48]) {
                            let _ = fs::set_permissions(path, Permissions::from_mode(0o700));
                        }
                    }
                }
            }
            for entry in entries.iter().rev() {
                if let Ok(held) = tree.locate(entry, entries, chain, &mut buf) {
                    discard(held.path, &entry.copy);
                }
            }
        }
        if let Ok(meta) = self.dir.metadata() {
            discard(&self.path, &meta);
        }
    }
}

// Directories change as we remove their children. rmdir refuses additions.
// After unlinking one hard link, carry its new ctime to the preceding name.
fn remove_originals(journal: &mut Journal, src: Tree<'_>, dst: Tree<'_>) -> io::Result<()> {
    let Journal { entries, chain } = journal;
    let mut buf = [0; 4096];
    while let Some(entry) = entries.pop() {
        let target = dst.locate(&entry, entries, chain, &mut buf)?;
        check(matches_copy(
            &entry.copy,
            &fs::symlink_metadata(target.path)?,
        ))?;
        let source = src.locate(&entry, entries, chain, &mut buf)?;
        let current = fs::symlink_metadata(source.path)?;
        if entry.original.is_dir() {
            check(same(&entry.original, &current))?;
            fs::remove_dir(source.path)?;
        } else {
            verify(&entry.original, &current)?;
            fs::remove_file(source.path)?;
            if let Some(index) = entry.previous_link {
                let prior = entries.get(index).ok_or(ErrorKind::InvalidData)?;
                let held = src.locate(prior, entries, chain, &mut buf)?;
                let now = fs::symlink_metadata(held.path)?;
                check(
                    unchanged(&prior.original, &now)
                        && now.nlink().checked_add(1) == Some(current.nlink()),
                )?;
                entries
                    .get_mut(index)
                    .ok_or(ErrorKind::InvalidData)?
                    .original = now;
            }
        }
    }
    Ok(())
}

fn source_root(parent: &File, path: &Path) -> io::Result<Metadata> {
    let original = fs::symlink_metadata(path)?;
    // A Btrfs subvolume can share its parent's mount ID.
    if original.dev() != parent.metadata()?.dev() {
        return Err(ErrorKind::ResourceBusy.into());
    }
    Ok(original)
}

pub(super) fn across(a: &Alloc, source: &Path, dest: &Path) -> io::Result<()> {
    let (from, input) = parent(a, source)?;
    let (target, output) = parent(a, dest)?;
    let original = source_root(&from, &input)?;
    let prior = existing(&output)?;
    if !original.is_dir()
        && (source.as_os_str().as_bytes().ends_with(b"/")
            || dest.as_os_str().as_bytes().ends_with(b"/"))
    {
        return Err(ErrorKind::NotADirectory.into());
    }
    if let Some(prev) = &prior {
        check(!same(&original, prev) && prev.is_dir() == original.is_dir())?;
    }
    // The held O_PATH parent pins lookup but cannot be synced directly.
    let publication_dir = File::open(anchor(&target, &mut [0; 48])?)?;
    let mut stage = Stage::new(a, &target)?;
    let src = Tree {
        root: &input,
        mount: mount_id(&from)?,
        copy: false,
    };
    let dst = Tree {
        root: &stage.root,
        mount: stage.mount,
        copy: true,
    };
    let target_parent = target.metadata()?;
    stage.journal.populate(a, src, dst, &target_parent)?;
    let root = stage
        .journal
        .entries
        .first()
        .ok_or(ErrorKind::InvalidData)?;
    verify(&original, &root.original)?;
    verify(&original, &fs::symlink_metadata(source)?)?;
    check(same(&target_parent, &fs::metadata(parent_path(dest))?))?;
    match (prior.as_ref(), existing(dest)?, existing(&output)?) {
        (Some(old), Some(name), Some(pinned)) => {
            verify(old, &name)?;
            verify(old, &pinned)?;
        }
        (None, None, None) => {}
        _ => return Err(ErrorKind::InvalidData.into()),
    }
    fs::rename(dst.root, &output)?;
    stage.published = true;
    publication_dir.sync_all()?;
    check(matches_copy(&root.copy, &fs::symlink_metadata(dest)?))?;
    verify(&original, &fs::symlink_metadata(source)?)?;
    remove_originals(
        &mut stage.journal,
        src,
        Tree {
            root: &output,
            ..dst
        },
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_different_device_at_the_source_root_is_busy_before_copy() {
        let d = td_fs::TempDir::new("mv-subvolume").unwrap();
        let root = d.join("root");
        fs::create_dir(&root).unwrap();
        let parent = File::open(&d).unwrap();
        assert!(source_root(&parent, &root).is_ok());
        // Supply the device split of a subvolume without a privileged mount.
        let other = File::open("/proc/self").unwrap();
        assert_ne!(
            other.metadata().unwrap().dev(),
            parent.metadata().unwrap().dev()
        );
        assert_eq!(
            source_root(&other, &root).unwrap_err().kind(),
            ErrorKind::ResourceBusy
        );
    }

    #[test]
    fn denied_ownership_does_not_give_another_group_private_access() {
        let denied = || Err(ErrorKind::PermissionDenied.into());
        assert_eq!(requested_mode(denied(), 0o6750, false).unwrap(), 0o700);
        assert_eq!(requested_mode(denied(), 0o644, false).unwrap(), 0o644);
        assert_eq!(requested_mode(denied(), 0o640, true).unwrap(), 0o640);
        assert!(requested_mode(Err(ErrorKind::ReadOnlyFilesystem.into()), 0o644, true).is_err());
    }

    #[test]
    fn masked_modes_require_safe_readback_even_when_chmod_succeeds() {
        let denied = || Err(ErrorKind::PermissionDenied.into());
        assert!(confirm_mode(denied(), 0o644, 0o700).is_ok());
        assert!(confirm_mode(denied(), 0o755, 0o700).is_ok());
        assert!(confirm_mode(Err(ErrorKind::Unsupported.into()), 0o644, 0o600).is_ok());
        for widened in [0o620, 0o604, 0o4600, 0o2600] {
            assert!(confirm_mode(denied(), 0o600, widened).is_err());
            assert!(confirm_mode(Ok(()), 0o600, widened).is_err());
        }
        assert!(confirm_mode(Err(ErrorKind::ReadOnlyFilesystem.into()), 0o755, 0o700).is_err());
    }

    #[test]
    fn another_mount_on_the_same_device_is_refused_before_copying_a_file() {
        let d = td_fs::TempDir::new("mv-file-mount").unwrap();
        let parent = File::open(&d).unwrap();
        let mount = mount_id(&parent).unwrap();
        let source = d.join("input");
        fs::write(&source, b"keep").unwrap();
        let src = Tree {
            root: &source,
            mount: mount.wrapping_add(1),
            copy: false,
        };
        let dst = Tree {
            root: &d.join("output"),
            mount,
            copy: true,
        };
        let allocation = Alloc::UNLIMITED;
        let error = Journal::default()
            .populate(&allocation, src, dst, &parent.metadata().unwrap())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ResourceBusy);
        assert!(!dst.root.exists());
        assert_eq!(fs::read(source).unwrap(), b"keep");
    }

    #[test]
    fn substituted_ancestor_cannot_redirect_removal_even_to_the_same_inode() {
        let d = td_fs::TempDir::new("mv-ancestor").unwrap();
        let mount = mount_id(&File::open(&d).unwrap()).unwrap();
        let src = Tree {
            root: &d.join("source"),
            mount,
            copy: false,
        };
        let dst = Tree {
            root: &d.join("staged"),
            mount,
            copy: true,
        };
        let inner = src.root.join("inner");
        let outside = d.join("outside");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("file"), b"keep").unwrap();
        let mut journal = Journal::default();
        let allocation = Alloc::UNLIMITED;
        journal
            .populate(&allocation, src, dst, &fs::metadata(&d).unwrap())
            .unwrap();
        fs::rename(&inner, &outside).unwrap();
        symlink(&outside, &inner).unwrap();
        assert!(remove_originals(&mut journal, src, dst).is_err());
        assert_eq!(fs::read(outside.join("file")).unwrap(), b"keep");
        assert_eq!(fs::read(dst.root.join("inner/file")).unwrap(), b"keep");
    }

    #[test]
    fn rewritten_destination_blocks_source_removal() {
        let d = td_fs::TempDir::new("mv-rewrite").unwrap();
        let source = d.join("source");
        let staged = d.join("staged");
        let dest = d.join("dest");
        fs::write(&source, b"original").unwrap();
        let original = fs::metadata(&source).unwrap();
        let copy = regular(&source, &staged, &original).unwrap();
        fs::rename(&staged, &dest).unwrap();
        fs::write(&dest, b"short").unwrap();
        let mut journal = Journal {
            entries: vec![Entry {
                name: OsString::new(),
                parent: None,
                original,
                copy,
                previous_link: None,
            }],
            chain: Vec::new(),
        };
        let src = Tree {
            root: &source,
            mount: 0,
            copy: false,
        };
        let dst = Tree {
            root: &dest,
            mount: 0,
            copy: true,
        };
        assert!(remove_originals(&mut journal, src, dst).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"original");
    }
}
