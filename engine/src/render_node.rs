//! Discovery for the render-node grant. Only the published card and its
//! own PCI render minor qualify. This snapshot grants no access by itself.

use std::fs::{self, Metadata};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

const DRM_MAJOR: u64 = 226;
const MAX_MINOR: u32 = (1 << 20) - 1;
const MAX_DRM_ENTRIES: usize = 256;

/// Linux dev_t for a DRM minor. Extended minors have bits above bit 7.
fn device(minor: u32) -> u64 {
    let minor = u64::from(minor);
    (DRM_MAJOR << 8) | (minor & 0xff) | ((minor & !0xff) << 12)
}

fn number(name: &str, prefix: &str) -> Option<u32> {
    let digits = name.strip_prefix(prefix)?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return None;
    }
    digits.parse().ok().filter(|n| *n <= MAX_MINOR)
}

/// The kernel's canonical PCI address, with no path syntax.
pub fn pci_slot(slot: &str) -> bool {
    let hex = |byte: &u8| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase();
    matches!(slot.as_bytes(),
        [a, b, c, d, b':', e, f, b':', b'0'..=b'1', h, b'.', b'0'..=b'7']
        if [a, b, c, d, e, f, h].into_iter().all(hex))
}

/// Only canonical DRM render names in the legacy or extended range.
pub fn render_minor(name: &str) -> Option<u32> {
    number(name, "renderD").filter(|minor| *minor >= 128)
}

/// The caller must check the node again at assignment or bind time.
/// The render GID and mode depend on which side of assignment it is on.
#[derive(Debug, Eq, PartialEq)]
pub struct RenderNode {
    minor: u32,
    pci: PathBuf,
    identity: (u64, u64),
}

impl RenderNode {
    pub fn minor(&self) -> u32 {
        self.minor
    }

    pub fn pci(&self) -> &Path {
        &self.pci
    }

    pub fn path<'a>(&self, storage: &'a mut [u8]) -> Option<&'a str> {
        text(storage, format_args!("/dev/dri/renderD{}", self.minor))
    }

    pub fn matches(&self, metadata: &Metadata) -> bool {
        self.same_node(Node::from(metadata))
    }

    // Host uid 0 need not be mapped in the jail's user namespace.
    fn same_node(&self, node: Node) -> bool {
        node.identity(self.minor) == Some(self.identity)
    }
}

#[derive(Clone, Copy)]
struct Node {
    character: bool,
    uid: u32,
    links: u64,
    rdev: u64,
    dev: u64,
    ino: u64,
}

impl From<&Metadata> for Node {
    fn from(metadata: &Metadata) -> Self {
        Self {
            character: metadata.file_type().is_char_device(),
            uid: metadata.uid(),
            links: metadata.nlink(),
            rdev: metadata.rdev(),
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

impl Node {
    fn identity(self, minor: u32) -> Option<(u64, u64)> {
        (self.character && self.links == 1 && self.rdev == device(minor))
            .then_some((self.dev, self.ino))
    }

    fn host_identity(self, minor: u32, owner: u32) -> Option<(u64, u64)> {
        self.identity(minor).filter(|_| self.uid == owner)
    }
}

fn text<'a>(storage: &'a mut [u8], args: std::fmt::Arguments<'_>) -> Option<&'a str> {
    crate::allocation::format_into(storage, args).ok()
}

/// Read the seat's choice after it assigns the primary to the compositor.
/// Neither the primary nor the root-owned render node is opened here.
pub fn selected(compositor_uid: u32) -> Option<RenderNode> {
    selected_in(
        "/sys",
        compositor_uid,
        || published(Path::new("/run/td-seat-card"), 0),
        |path, minor, owner| {
            Node::from(&fs::symlink_metadata(path).ok()?).host_identity(minor, owner)
        },
    )
}

fn published(link: &Path, owner: u32) -> Option<PathBuf> {
    let metadata = fs::symlink_metadata(link).ok()?;
    if !metadata.is_symlink() || metadata.uid() != owner {
        return None;
    }
    fs::read_link(link).ok()
}

fn selected_in(
    sys: &str,
    compositor_uid: u32,
    published_card: impl Fn() -> Option<PathBuf>,
    node: impl Fn(&str, u32, u32) -> Option<(u64, u64)>,
) -> Option<RenderNode> {
    let card = published_card()?;
    let render = discover(sys, card.to_str()?, compositor_uid, node)?;
    (published_card()?.as_os_str() == card.as_os_str()).then_some(render)
}

fn canonical(args: std::fmt::Arguments<'_>) -> Option<PathBuf> {
    fs::canonicalize(text(&mut [0; 4096], args)?).ok()
}

fn discover(
    sys: &str,
    card: &str,
    compositor_uid: u32,
    node: impl Fn(&str, u32, u32) -> Option<(u64, u64)>,
) -> Option<RenderNode> {
    let name = card.strip_prefix("/dev/dri/")?;
    let primary = number(name, "card")?;
    // Linux drm_drv.c allocates extended minors to either type from 192.
    if compositor_uid == 0 || (64..192).contains(&primary) {
        return None;
    }
    let original = node(card, primary, compositor_uid)?;
    let mut path = [0; 4096];
    let pci = canonical(format_args!("{sys}/dev/char/{DRM_MAJOR}:{primary}/device"))?;
    let slot = pci.file_name()?.to_str()?;
    if !pci_slot(slot) || !pci.starts_with(text(&mut path, format_args!("{sys}/devices"))?) {
        return None;
    }
    let base = pci.to_str()?;
    if canonical(format_args!("{base}/driver"))?
        != Path::new(text(
            &mut path,
            format_args!("{sys}/bus/pci/drivers/amdgpu"),
        )?)
        || canonical(format_args!("{base}/subsystem"))?
            != Path::new(text(&mut path, format_args!("{sys}/bus/pci"))?)
        || canonical(format_args!("{sys}/bus/pci/devices/{slot}"))? != pci
    {
        return None;
    }
    require_minor(sys, base, name, primary)?;

    let mut found = None;
    let entries = fs::read_dir(text(&mut path, format_args!("{base}/drm"))?).ok()?;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DRM_ENTRIES {
            return None;
        }
        let entry = entry.ok()?;
        let leaf = entry.file_name();
        let name = leaf.to_str()?;
        if !name.starts_with("renderD") {
            continue;
        }
        let minor = render_minor(name)?;
        if found.is_some() || !entry.file_type().ok()?.is_dir() {
            return None;
        }
        require_minor(sys, base, name, minor)?;
        found = Some(minor);
    }
    let minor = found?;
    let identity = node(
        text(&mut path, format_args!("/dev/dri/renderD{minor}"))?,
        minor,
        0,
    )?;
    (node(card, primary, compositor_uid)? == original).then_some(RenderNode {
        minor,
        pci,
        identity,
    })
}

/// The char-device link and the PCI child must name the same minor in
/// both directions. Never infer a render number from the primary.
fn require_minor(sys: &str, base: &str, name: &str, minor: u32) -> Option<()> {
    let mut path = [0; 4096];
    let physical = canonical(format_args!("{sys}/dev/char/{DRM_MAJOR}:{minor}"))?;
    if physical != Path::new(text(&mut path, format_args!("{base}/drm/{name}"))?)
        || canonical(format_args!("{base}/drm/{name}/device"))? != Path::new(base)
    {
        return None;
    }
    let mut bytes = [0; 32];
    let mut file = fs::File::open(text(&mut path, format_args!("{base}/drm/{name}/dev"))?).ok()?;
    let expected = text(&mut path, format_args!("{DRM_MAJOR}:{minor}\n"))?;
    let data = bytes.get_mut(..expected.len())?;
    file.read_exact(data).ok()?;
    (data == expected.as_bytes() && file.read(&mut [0]).ok()? == 0).then_some(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_temp::TempDir;
    use std::os::unix::fs::symlink;

    const COMPOSITOR: u32 = 993;
    const SLOT: &str = "0000:07:00.0";
    const OTHER: &str = "0000:04:00.1";

    fn add(sys: &Path, slot: &str, name: &str, minor: u32) {
        let pci = sys.join("devices/pci0000:00").join(slot);
        let node = pci.join("drm").join(name);
        fs::create_dir_all(&node).unwrap();
        fs::write(node.join("dev"), format!("226:{minor}\n")).unwrap();
        symlink(&pci, node.join("device")).unwrap();
        symlink(&node, sys.join(format!("dev/char/226:{minor}"))).unwrap();
    }

    fn fixture() -> TempDir {
        let dir = TempDir::new("render-node").unwrap();
        let sys = dir.path().canonicalize().unwrap();
        for name in [
            "dev/char",
            "bus/pci/devices",
            "bus/pci/drivers/amdgpu",
            "bus/pci/drivers/i915",
        ] {
            fs::create_dir_all(sys.join(name)).unwrap();
        }
        add(&sys, SLOT, "card1", 1);
        add(&sys, SLOT, "renderD130", 130);
        add(&sys, OTHER, "card0", 0);
        add(&sys, OTHER, "renderD128", 128);
        for slot in [SLOT, OTHER] {
            let pci = sys.join("devices/pci0000:00").join(slot);
            symlink(sys.join("bus/pci"), pci.join("subsystem")).unwrap();
            symlink(sys.join("bus/pci/drivers/amdgpu"), pci.join("driver")).unwrap();
            symlink(&pci, sys.join("bus/pci/devices").join(slot)).unwrap();
        }
        dir
    }

    fn lookup(sys: &Path) -> Option<RenderNode> {
        discover(
            sys.to_str()?,
            "/dev/dri/card1",
            COMPOSITOR,
            |_, minor, owner| {
                let expected = if minor == 1 { COMPOSITOR } else { 0 };
                (owner == expected).then_some((7, minor.into()))
            },
        )
    }

    #[test]
    fn the_published_primary_belongs_to_the_compositor_and_only_the_render_node_to_root() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        let link = sys.join("td-seat-card");
        let publisher = fs::metadata(&sys).unwrap().uid();
        let sys = sys.to_str().unwrap();
        let read = || published(&link, publisher);
        let seat = |compositor, primary_owner, render_owner| {
            selected_in(sys, compositor, read, |path, minor, owner| {
                let uid = match (path, minor) {
                    ("/dev/dri/card0", 0) => primary_owner,
                    ("/dev/dri/renderD128", 128) => render_owner,
                    _ => return None,
                };
                sample(minor, uid).host_identity(minor, owner)
            })
        };
        assert!(seat(COMPOSITOR, COMPOSITOR, 0).is_none());
        fs::write(&link, "/dev/dri/card0").unwrap();
        assert!(seat(COMPOSITOR, COMPOSITOR, 0).is_none());
        fs::remove_file(&link).unwrap();
        symlink("/dev/dri/card0", &link).unwrap();
        assert!(published(&link, publisher ^ 1).is_none());
        let node = seat(COMPOSITOR, COMPOSITOR, 0).unwrap();
        assert_eq!(node.minor(), 128);
        assert!(seat(COMPOSITOR, 0, 0).is_none());
        assert!(seat(0, 0, 0).is_none());
        assert!(seat(COMPOSITOR, COMPOSITOR, COMPOSITOR).is_none());
        assert!(selected_in(sys, COMPOSITOR, read, |_, minor, owner| {
            if minor == 128 {
                fs::remove_file(&link).unwrap();
                symlink("/dev/dri/card1", &link).unwrap();
            }
            sample(minor, owner).host_identity(minor, owner)
        })
        .is_none());

        let mapped = sample(128, 65534);
        assert!(node.same_node(mapped));
        assert!(mapped.host_identity(128, 0).is_none());
        for other in [
            Node {
                character: false,
                ..mapped
            },
            Node { links: 2, ..mapped },
            Node {
                rdev: device(129),
                ..mapped
            },
            Node { dev: 2, ..mapped },
            Node { ino: 3, ..mapped },
        ] {
            assert!(!node.same_node(other));
        }
    }

    fn sample(minor: u32, uid: u32) -> Node {
        Node {
            character: true,
            uid,
            links: 1,
            rdev: device(minor),
            dev: 1,
            ino: u64::from(minor),
        }
    }

    #[test]
    fn only_the_selected_cards_own_render_minor_is_eligible() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        let node = lookup(&sys).unwrap();
        assert_eq!(node.pci(), sys.join("devices/pci0000:00").join(SLOT));
        assert_eq!(node.minor(), 130);
        assert_eq!(node.path(&mut [0; 32]), Some("/dev/dri/renderD130"));
        assert_eq!(node.path(&mut [0; 8]), None);
        assert!(!node.matches(&fs::metadata("/dev/null").unwrap()));
        assert!(!node.matches(&fs::metadata(&sys).unwrap()));
        for bad in [
            "card1",
            "/dev/dri/card01",
            "/dev/dri/card+1",
            "/dev/dri/card1/",
            "/dev/dri/renderD130",
            "/dev/dri/../dri/card1",
        ] {
            assert!(
                discover(sys.to_str().unwrap(), bad, COMPOSITOR, |_, _, _| Some((
                    0, 0
                )))
                .is_none()
            );
        }
        for missing in ["/dev/dri/card1", "/dev/dri/renderD130"] {
            let present = |path: &str, _, _| (path != missing).then_some((1, 2));
            assert!(
                discover(sys.to_str().unwrap(), "/dev/dri/card1", COMPOSITOR, present).is_none()
            );
        }
        add(&sys, SLOT, "renderD129", 129);
        assert!(lookup(&sys).is_none());
        let drm = node.pci().join("drm");
        fs::remove_dir_all(drm.join("renderD130")).unwrap();
        fs::remove_dir_all(drm.join("renderD129")).unwrap();
        assert!(lookup(&sys).is_none());
        add(&sys, SLOT, "renderD257", 257);
        assert_eq!(lookup(&sys).unwrap().minor(), 257);
        assert_eq!(device(257), 0x10e201);
    }

    #[test]
    fn changed_card_or_incomplete_enumeration_refuses_the_grant() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        let replaced = std::cell::Cell::new(false);
        let changing = |_: &str, minor, _| {
            if minor == 130 {
                replaced.set(true);
            }
            Some((1, u64::from(replaced.get())))
        };
        assert!(discover(
            sys.to_str().unwrap(),
            "/dev/dri/card1",
            COMPOSITOR,
            changing
        )
        .is_none());
        assert!(replaced.get());
        let drm = lookup(&sys).unwrap().pci.join("drm");
        for index in 0..MAX_DRM_ENTRIES {
            fs::create_dir(drm.join(format!("other{index}"))).unwrap();
        }
        assert!(lookup(&sys).is_none());
    }

    #[test]
    fn reserved_and_out_of_range_minors_and_symlinked_render_entries_are_refused() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        let drm = lookup(&sys).unwrap().pci.join("drm");
        for primary in [64, 191, MAX_MINOR + 1] {
            let name = format!("card{primary}");
            add(&sys, SLOT, &name, primary);
            let path = format!("/dev/dri/{name}");
            assert!(
                discover(sys.to_str().unwrap(), &path, COMPOSITOR, |_, _, _| Some((
                    1, 2
                )))
                .is_none()
            );
        }
        fs::remove_dir_all(drm.join("renderD130")).unwrap();
        for minor in [127, MAX_MINOR + 2] {
            let name = format!("renderD{minor}");
            add(&sys, SLOT, &name, minor);
            assert!(lookup(&sys).is_none());
            fs::remove_dir_all(drm.join(name)).unwrap();
        }
        symlink(sys.join("dev/char/226:128"), drm.join("renderD128")).unwrap();
        assert!(lookup(&sys).is_none());
    }

    #[test]
    fn extended_minors_start_at_192_for_both_types() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        let drm = lookup(&sys).unwrap().pci.join("drm");
        fs::remove_dir_all(drm.join("renderD130")).unwrap();
        add(&sys, SLOT, "renderD192", 192);
        add(&sys, SLOT, "card193", 193);
        let node = discover(
            sys.to_str().unwrap(),
            "/dev/dri/card193",
            COMPOSITOR,
            |_, _, _| Some((1, 2)),
        );
        assert_eq!(node.map(|node| node.minor()), Some(192));
    }

    #[test]
    fn an_unlisted_driver_or_misdirected_link_cannot_authorize_another_gpu() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        let pci = lookup(&sys).unwrap().pci;
        let other = sys.join("devices/pci0000:00").join(OTHER);
        for (link, target) in [
            (pci.join("driver"), sys.join("bus/pci/drivers/i915")),
            (pci.join("subsystem"), sys.join("bus")),
            (sys.join("bus/pci/devices").join(SLOT), other.clone()),
            (sys.join("dev/char/226:1"), other.join("drm/card0")),
            (sys.join("dev/char/226:130"), other.join("drm/renderD128")),
            (pci.join("drm/renderD130/device"), other),
        ] {
            let saved = fs::read_link(&link).unwrap();
            fs::remove_file(&link).unwrap();
            assert!(lookup(&sys).is_none(), "{link:?}");
            symlink(target, &link).unwrap();
            assert!(lookup(&sys).is_none(), "{link:?}");
            fs::remove_file(&link).unwrap();
            symlink(saved, &link).unwrap();
            assert!(lookup(&sys).is_some());
        }
    }

    #[test]
    fn the_kernel_numbers_and_pci_slot_must_be_exact() {
        let dir = fixture();
        let sys = dir.path().canonicalize().unwrap();
        for name in ["card1", "renderD130"] {
            let dev = lookup(&sys).unwrap().pci.join("drm").join(name).join("dev");
            let saved = fs::read(&dev).unwrap();
            for bad in [
                "226:128\n",
                "1:130\n",
                "226:0130\n",
                "226:130\nextra",
                "226:1\nextra",
                "",
            ] {
                fs::write(&dev, bad).unwrap();
                assert!(lookup(&sys).is_none(), "{bad:?}");
            }
            fs::write(dev, saved).unwrap();
        }
        assert!(pci_slot("ffff:ff:1f.7"));
        for bad in [
            "0000:01:20.0",
            "0000:00:00.8",
            "00:00.0",
            "0000:GG:00.1",
            "0000:00:00.1/..",
        ] {
            assert!(!pci_slot(bad));
        }
    }
}
