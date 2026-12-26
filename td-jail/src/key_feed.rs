//! Security keys that come and go while a browser runs
//! (applications/jail.md, "Security keys while a browser runs").
//!
//! The jail's /dev and /sys are tmpfs mounts that two mount namespaces
//! share. The jail only receives what stage 1 mounts there. Stage 1 keeps
//! a root of its own with the host's /dev and two directories of its /sys,
//! and shows the jail one FIDO node and its sysfs leaf at a time.

use crate::allocation::Reservations;
use crate::{sys, text_in};
use std::ffi::CString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often stage 1 looks for a key that came or went.
pub(crate) const PERIOD: Duration = Duration::from_millis(500);
/// Stage 2's one byte once it has read its mount plan back. Stage 1 shows
/// no key before it, so the plan stage 2 checks holds none.
pub(crate) const PLAN_CHECKED: u8 = 6;
/// Stage 1's own root, in the scratch tmpfs the jail's root is built in.
const KEEPER: &str = "/tmp/td-jail-keys";
/// An ID the user namespace does not map, as stat reports it.
const UNMAPPED: u32 = 65_534;

const READ_ONLY_NODE: usize = sys::MS_RDONLY | sys::MS_NOSUID | sys::MS_NOEXEC;
const READ_ONLY_TREE: usize = READ_ONLY_NODE | sys::MS_NODEV;

/// What stage 1 keeps of the host, at the same paths in its own root.
pub(crate) struct Host<'a> {
    pub(crate) dev: &'a str,
    pub(crate) devices: &'a str,
    pub(crate) numbers: &'a str,
}

pub(crate) const HOST: Host<'static> = Host {
    dev: "/dev",
    devices: "/sys/devices",
    numbers: "/sys/dev/char",
};

fn mount(
    source: Option<&str>,
    target: &str,
    filesystem: Option<&str>,
    flags: usize,
    data: Option<&str>,
) -> io::Result<()> {
    let word = |value: Option<&str>| value.map(CString::new).transpose();
    sys::mount(
        word(source)?.as_deref(),
        &CString::new(target)?,
        word(filesystem)?.as_deref(),
        flags,
        word(data)?.as_deref(),
    )
}

fn bind(source: &str, target: &str, flags: usize) -> io::Result<()> {
    mount(Some(source), target, None, sys::MS_BIND | flags, None)
}

fn restrict(target: &str, flags: usize) -> io::Result<()> {
    mount(
        None,
        target,
        None,
        sys::MS_REMOUNT | sys::MS_BIND | flags,
        None,
    )
}

fn detach(target: &str) -> io::Result<()> {
    sys::umount_detach(&CString::new(target)?)
}

fn directory(path: &str) -> io::Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

fn missing_is_done(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Stage 1: the jail's /sys as a tmpfs with the directories discovery reads.
pub(crate) fn prepare_sysfs(admission: &impl Reservations, new_root: &str) -> io::Result<()> {
    let path = text_in(admission, format_args!("{new_root}/sys"))?;
    directory(&path)?;
    mount(
        Some("tmpfs"),
        &path,
        Some("tmpfs"),
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        Some("mode=0755,size=1048576"),
    )?;
    for name in ["bus", "class", "class/hidraw", "devices"] {
        directory(&text_in(admission, format_args!("{path}/{name}"))?)?;
    }
    Ok(())
}

/// Stage 1, once both trees are complete and before stage 2 exists.
pub(crate) fn share(admission: &impl Reservations, new_root: &str) -> io::Result<()> {
    for tree in ["dev", "sys"] {
        let path = text_in(admission, format_args!("{new_root}/{tree}"))?;
        mount(None, &path, None, sys::MS_SHARED, None)?;
    }
    Ok(())
}

/// Stage 2, once stage 1 has its own namespace: mounts arrive from there and
/// none go back. Only the jail's own mounts of the two trees are read-only,
/// since stage 1 still has to add names to them.
pub(crate) fn receive(admission: &impl Reservations, new_root: &str) -> io::Result<()> {
    mount(None, "/", None, sys::MS_REC | sys::MS_SLAVE, None)?;
    for (tree, flags) in [("dev", READ_ONLY_NODE), ("sys", READ_ONLY_TREE)] {
        restrict(
            &text_in(admission, format_args!("{new_root}/{tree}"))?,
            flags,
        )?;
    }
    Ok(())
}

/// Stage 1, while stage 2 waits for its token: a mount namespace of its own
/// whose root holds `host`, the jail's two trees and nothing else. It keeps
/// `CAP_SYS_ADMIN` in the jail's user namespace and no other capability.
pub(crate) fn enter(
    admission: &impl Reservations,
    host: &Host<'_>,
    new_root: &str,
) -> io::Result<()> {
    sys::unshare_mounts()?;
    directory(KEEPER)?;
    mount(
        Some("tmpfs"),
        KEEPER,
        Some("tmpfs"),
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        Some("mode=0755,size=65536"),
    )?;
    let at = |path: &str| text_in(admission, format_args!("{KEEPER}{path}"));
    for path in [
        "/dev",
        "/sys",
        "/sys/devices",
        "/sys/dev",
        "/sys/dev/char",
        "/jail",
        "/jail/dev",
        "/jail/sys",
        "/stage",
        "/stage/leaf",
        "/old",
    ] {
        directory(&at(path)?)?;
    }
    File::create_new(at("/stage/node")?)?;
    // The host's /dev holds mounts a user namespace may not leave out.
    bind(host.dev, &at("/dev")?, sys::MS_REC)?;
    restrict(&at("/dev")?, READ_ONLY_NODE)?;
    for (source, path) in [
        (host.devices, "/sys/devices"),
        (host.numbers, "/sys/dev/char"),
    ] {
        bind(source, &at(path)?, 0)?;
        restrict(&at(path)?, READ_ONLY_TREE)?;
    }
    for tree in ["dev", "sys"] {
        bind(
            &text_in(admission, format_args!("{new_root}/{tree}"))?,
            &at(&text_in(admission, format_args!("/jail/{tree}"))?)?,
            0,
        )?;
    }
    sys::pivot_root(&CString::new(KEEPER)?, &CString::new(at("/old")?)?)?;
    std::env::set_current_dir("/")?;
    // Unmounting a shared tree unmounts it in the jail too, so this copy
    // stops sharing first.
    mount(None, "/old", None, sys::MS_REC | sys::MS_PRIVATE, None)?;
    detach("/old")?;
    fs::remove_dir("/old")?;
    let only = sys::CapabilitySets {
        effective: 1 << sys::CAP_SYS_ADMIN,
        permitted: 1 << sys::CAP_SYS_ADMIN,
        inheritable: 0,
    };
    sys::set_capabilities(only)?;
    if sys::capabilities()? != only || sys::ambient_capability(sys::CAP_SYS_ADMIN)? {
        return Err(io::Error::other("stage 1 kept more than CAP_SYS_ADMIN"));
    }
    for (path, expected) in [
        ("/", &["dev", "jail", "stage", "sys"][..]),
        ("/sys", &["dev", "devices"]),
        ("/sys/dev", &["char"]),
        ("/jail", &["dev", "sys"]),
    ] {
        let mut names = 0;
        for entry in fs::read_dir(path)? {
            let name = entry?.file_name();
            if !expected.iter().any(|allowed| name == *allowed) {
                return Err(io::Error::other("stage 1 kept more of the host than keys"));
            }
            names += 1;
        }
        if names != expected.len() {
            return Err(io::Error::other("stage 1 lacks part of its key view"));
        }
    }
    Ok(())
}

/// One FIDO device. The open node keeps the kernel from giving its number to
/// another device, so it must outlive the mounts that name it.
pub(crate) struct SecurityKey {
    index: u8,
    node: File,
    sysfs: File,
    syspath: PathBuf,
}

fn is_pinned(pinned: &File, path: &Path) -> bool {
    let identity = |of: Metadata| (of.dev(), of.ino());
    match (pinned.metadata(), fs::symlink_metadata(path)) {
        (Ok(pinned), Ok(found)) => identity(pinned) == identity(found),
        _ => false,
    }
}

/// Mounts `source` at `target` in the jail's tree. It is made read-only on
/// the way: a later change of the flags would not reach the jail's copy.
fn place(source: &str, stage: &str, target: &str, pinned: &File, flags: usize) -> io::Result<()> {
    bind(source, stage, 0)?;
    let placed = (|| {
        restrict(stage, flags)?;
        if !is_pinned(pinned, Path::new(stage)) {
            return Err(io::Error::other("security key changed identity"));
        }
        bind(stage, target, 0)?;
        if !is_pinned(pinned, Path::new(target)) {
            return Err(io::Error::other("security key bind changed identity"));
        }
        Ok(())
    })();
    detach(stage)?;
    placed
}

/// Takes the mount at `target` out of both trees, also while the browser
/// holds it open. Success means the pinned file is not there.
fn uncover(target: &str, pinned: &File) -> io::Result<()> {
    if is_pinned(pinned, Path::new(target)) {
        detach(target)?;
        if is_pinned(pinned, Path::new(target)) {
            return Err(io::Error::other("security key is still mounted"));
        }
    }
    Ok(())
}

impl SecurityKey {
    pub(crate) fn new(index: u8, node: File, sysfs: File, syspath: PathBuf) -> Self {
        Self {
            index,
            node,
            sysfs,
            syspath,
        }
    }

    fn attached(&self) -> bool {
        self.node.metadata().is_ok_and(|node| node.nlink() == 1)
            && is_pinned(&self.sysfs, &self.syspath)
    }

    fn syspath(&self) -> io::Result<&str> {
        self.syspath
            .to_str()
            .ok_or_else(|| io::Error::other("invalid HID sysfs path"))
    }

    /// The link discovery follows comes last, and `hide` takes it first.
    fn show(&self, admission: &impl Reservations) -> io::Result<()> {
        let index = self.index;
        let syspath = self.syspath()?;
        let node = text_in(admission, format_args!("/jail/dev/hidraw{index}"))?;
        File::create_new(&node)?;
        place(
            &text_in(admission, format_args!("/dev/hidraw{index}"))?,
            "/stage/node",
            &node,
            &self.node,
            READ_ONLY_NODE,
        )?;
        let leaf = text_in(admission, format_args!("/jail{syspath}"))?;
        fs::create_dir_all(&leaf)?;
        place(syspath, "/stage/leaf", &leaf, &self.sysfs, READ_ONLY_TREE)?;
        symlink(syspath, self.link(admission)?)
    }

    fn link(&self, admission: &impl Reservations) -> io::Result<String> {
        text_in(
            admission,
            format_args!("/jail/sys/class/hidraw/hidraw{}", self.index),
        )
    }

    /// Undoes `show`, however far it got, and may be repeated.
    fn hide(&self, admission: &impl Reservations) -> io::Result<()> {
        let node = text_in(admission, format_args!("/jail/dev/hidraw{}", self.index))?;
        let leaf = text_in(admission, format_args!("/jail{}", self.syspath()?))?;
        let unlinked = missing_is_done(fs::remove_file(self.link(admission)?));
        let node = uncover(&node, &self.node).and_then(|()| missing_is_done(fs::remove_file(node)));
        uncover(&leaf, &self.sysfs)?;
        // Up to the first directory another device needs.
        let mut path = Path::new(&leaf);
        while path != Path::new("/jail/sys/devices")
            && missing_is_done(fs::remove_dir(path)).is_ok()
        {
            let Some(parent) = path.parent() else { break };
            path = parent;
        }
        unlinked.and(node)
    }
}

/// What a `Feed` does with keys, apart from which it holds.
pub(crate) trait Keys {
    type Key;
    fn index(key: &Self::Key) -> u8;
    fn open(&mut self, index: u8) -> io::Result<Option<Self::Key>>;
    fn attached(&mut self, key: &Self::Key) -> bool;
    fn show(&mut self, key: &Self::Key) -> io::Result<()>;
    fn hide(&mut self, key: &Self::Key) -> io::Result<()>;
}

/// The real keys. `open` answers which device at a number is one.
pub(crate) struct Mounted<'a, A, F> {
    pub(crate) admission: &'a A,
    pub(crate) open: F,
}

impl<A: Reservations, F: FnMut(u8) -> io::Result<Option<SecurityKey>>> Keys for Mounted<'_, A, F> {
    type Key = SecurityKey;
    fn index(key: &SecurityKey) -> u8 {
        key.index
    }
    fn open(&mut self, index: u8) -> io::Result<Option<SecurityKey>> {
        (self.open)(index)
    }
    fn attached(&mut self, key: &SecurityKey) -> bool {
        key.attached()
    }
    fn show(&mut self, key: &SecurityKey) -> io::Result<()> {
        key.show(self.admission)
    }
    fn hide(&mut self, key: &SecurityKey) -> io::Result<()> {
        key.hide(self.admission)
    }
}

/// The FIDO device at `index` that root gave to the browsers. In the user
/// namespace stat cannot name its owner or group. The mode leaves others
/// nothing, so a successful open proves this account is in the group.
pub(crate) fn open_granted(index: u8) -> io::Result<Option<SecurityKey>> {
    let granted = |node: &Metadata| {
        (node.uid(), node.gid(), node.mode() & 0o7777) == (UNMAPPED, UNMAPPED, 0o660)
    };
    Ok(crate::security_key::open(index, granted)?
        .map(|(node, sysfs, syspath)| SecurityKey::new(index, node, sysfs, syspath)))
}

struct Held<K> {
    key: K,
    shown: bool,
}

/// The keys stage 1 holds open: those the jail sees and any it could not
/// take out yet.
pub(crate) struct Feed<K> {
    held: Vec<Held<K>>,
}

impl<K> Feed<K> {
    pub(crate) fn new() -> Self {
        Self { held: Vec::new() }
    }

    /// Takes out what was unplugged, then adds what was plugged in. A key is
    /// let go only once the jail cannot reach it, because its number may name
    /// a keyboard from then on. What fails is tried again at the next call.
    pub(crate) fn tick<S: Keys<Key = K>>(&mut self, admission: &impl Reservations, keys: &mut S) {
        self.held.retain_mut(|held| {
            if held.shown && keys.attached(&held.key) {
                return true;
            }
            held.shown = false;
            keys.hide(&held.key).is_err()
        });
        for index in 0..=u8::MAX {
            if self.held.iter().any(|held| S::index(&held.key) == index) {
                continue;
            }
            let Ok(Some(key)) = keys.open(index) else {
                continue;
            };
            // Held before it is shown, so what cannot be hidden is not let go.
            let held = Held { key, shown: false };
            if crate::allocation::push_in(admission, &mut self.held, held).is_err() {
                return;
            }
            let Some(held) = self.held.last_mut() else {
                return;
            };
            held.shown = keys.show(&held.key).is_ok();
            if !held.shown && keys.hide(&held.key).is_ok() {
                self.held.pop();
            }
        }
    }
}

/// Reads `stream`, running `idle` each time it was silent for its timeout.
pub(crate) struct IdleReader<'a, F> {
    pub(crate) stream: &'a UnixStream,
    pub(crate) idle: F,
}

impl<F: FnMut()> Read for IdleReader<'_, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut stream = self.stream;
        loop {
            match stream.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    (self.idle)();
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::allocation::Alloc;
    use std::collections::BTreeMap;

    /// The host's numbers, what the jail sees, and which calls fail. A key
    /// is its number and a serial no other device has.
    #[derive(Default)]
    struct Fake {
        plugged: BTreeMap<u8, (u32, bool)>,
        jail: BTreeMap<u8, u32>,
        log: Vec<String>,
        refuse_show: bool,
        refuse_hide: bool,
    }

    impl Fake {
        fn plug(&mut self, index: u8, serial: u32) {
            self.plugged.insert(index, (serial, true));
        }
        fn plug_keyboard(&mut self, index: u8, serial: u32) {
            self.plugged.insert(index, (serial, false));
        }
    }

    impl Keys for Fake {
        type Key = (u8, u32);
        fn index(key: &Self::Key) -> u8 {
            key.0
        }
        fn open(&mut self, index: u8) -> io::Result<Option<Self::Key>> {
            Ok(self
                .plugged
                .get(&index)
                .and_then(|(serial, fido)| fido.then_some((index, *serial))))
        }
        fn attached(&mut self, key: &Self::Key) -> bool {
            self.plugged.get(&key.0).is_some_and(|now| now.0 == key.1)
        }
        fn show(&mut self, key: &Self::Key) -> io::Result<()> {
            self.log.push(format!("show {}", key.1));
            self.jail.insert(key.0, key.1);
            if self.refuse_show {
                return Err(io::Error::other("refused"));
            }
            Ok(())
        }
        fn hide(&mut self, key: &Self::Key) -> io::Result<()> {
            self.log.push(format!("hide {}", key.1));
            if self.refuse_hide {
                return Err(io::Error::other("refused"));
            }
            self.jail.remove(&key.0);
            Ok(())
        }
    }

    fn tick(feed: &mut Feed<(u8, u32)>, host: &mut Fake) -> Vec<String> {
        feed.tick(&Alloc::UNLIMITED, host);
        std::mem::take(&mut host.log)
    }

    #[test]
    fn keys_follow_the_plug() {
        let (mut feed, mut host) = (Feed::new(), Fake::default());
        assert!(tick(&mut feed, &mut host).is_empty());
        host.plug(3, 1);
        assert_eq!(tick(&mut feed, &mut host), ["show 1"]);
        assert!(tick(&mut feed, &mut host).is_empty());
        host.plugged.clear();
        host.plug(4, 2);
        host.plug(255, 3);
        assert_eq!(tick(&mut feed, &mut host), ["hide 1", "show 2", "show 3"]);
        assert_eq!(host.jail, BTreeMap::from([(4, 2), (255, 3)]));
        host.plugged.clear();
        assert_eq!(tick(&mut feed, &mut host), ["hide 2", "hide 3"]);
        assert!(host.jail.is_empty() && feed.held.is_empty());
    }

    #[test]
    fn a_freed_number_never_shows_another_device() {
        let (mut feed, mut host) = (Feed::new(), Fake::default());
        host.plug_keyboard(1, 1);
        host.plug(3, 2);
        assert_eq!(tick(&mut feed, &mut host), ["show 2"]);
        host.plug_keyboard(3, 4);
        assert_eq!(tick(&mut feed, &mut host), ["hide 2"]);
        assert!(tick(&mut feed, &mut host).is_empty());
        // Another key at the number of one that is still shown.
        host.plug(3, 5);
        tick(&mut feed, &mut host);
        host.plug(3, 6);
        assert_eq!(tick(&mut feed, &mut host), ["hide 5", "show 6"]);
    }

    #[test]
    fn a_key_the_jail_may_still_reach_is_kept_open() {
        let (mut feed, mut host) = (Feed::new(), Fake::default());
        host.plug(3, 1);
        tick(&mut feed, &mut host);
        host.plug(3, 2);
        host.refuse_hide = true;
        for _ in 0..2 {
            assert_eq!(tick(&mut feed, &mut host), ["hide 1"]);
            assert_eq!(feed.held.len(), 1);
        }
        host.refuse_hide = false;
        assert_eq!(tick(&mut feed, &mut host), ["hide 1", "show 2"]);
    }

    #[test]
    fn a_key_shown_in_part_is_taken_out_and_tried_again() {
        let (mut feed, mut host) = (Feed::new(), Fake::default());
        host.plug(3, 1);
        host.refuse_show = true;
        assert_eq!(tick(&mut feed, &mut host), ["show 1", "hide 1"]);
        assert!(feed.held.is_empty() && host.jail.is_empty());
        host.refuse_hide = true;
        assert_eq!(tick(&mut feed, &mut host), ["show 1", "hide 1"]);
        assert_eq!(feed.held.len(), 1);
        (host.refuse_show, host.refuse_hide) = (false, false);
        assert_eq!(tick(&mut feed, &mut host), ["hide 1", "show 1"]);
        assert_eq!(host.jail, BTreeMap::from([(3, 1)]));
    }

    #[test]
    fn a_key_there_is_no_room_to_hold_is_not_shown() {
        let (mut feed, mut host) = (Feed::new(), Fake::default());
        host.plug(3, 1);
        feed.tick(&Alloc::new(0), &mut host);
        assert!(host.log.is_empty() && host.jail.is_empty());
        assert_eq!(tick(&mut feed, &mut host), ["show 1"]);
    }

    #[test]
    fn a_silent_stream_runs_the_feed_and_its_end_stops_it() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let mut silences = 0;
        let mut writer = Some(&mut writer);
        let mut output = String::new();
        IdleReader {
            stream: &reader,
            idle: || {
                silences += 1;
                if let Some(writer) = writer.take() {
                    std::io::Write::write_all(writer, b"late").unwrap();
                    writer.shutdown(std::net::Shutdown::Write).unwrap();
                }
            },
        }
        .read_to_string(&mut output)
        .unwrap();
        assert_eq!((output.as_str(), silences), ("late", 1));
    }
}
