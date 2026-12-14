//! Finding vgem's nodes: the one card and the one render minor in the DRM
//! class whose device, or that device's driver, is named `vgem`. vgem
//! registers a faux device of that name and binds no driver of its own;
//! either spelling names it. Its numbers are never assumed: vgem may take
//! `card0` and `renderD128`, or come after another driver.

use std::fs;
use std::path::Path;

/// The name vgem's device registers under.
const VGEM: &str = "vgem";
/// How many class entries are read: every card, render minor and
/// connector. A class with more is refused rather than read in part.
const MAX_ENTRIES: usize = 256;
/// The longest node name kept: `renderD` and a minor.
const NAME_BYTES: usize = 16;

/// A DRM node's name under `/dev/dri`, held without allocating.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NodeName {
    bytes: [u8; NAME_BYTES],
    len: usize,
}

impl NodeName {
    fn new(name: &str) -> Option<NodeName> {
        let mut bytes = [0; NAME_BYTES];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(NodeName {
            bytes,
            len: name.len(),
        })
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }
}

/// vgem's card and render node names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Vgem {
    pub card: NodeName,
    pub render: NodeName,
}

fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|number| {
        !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && (number == "0" || !number.starts_with('0'))
    })
}

/// Whether a sysfs link resolves to something named `name`.
fn links_to(link: &Path, name: &str) -> bool {
    fs::read_link(link).is_ok_and(|target| target.file_name().is_some_and(|last| last == name))
}

fn is_vgem(entry: &Path) -> bool {
    let device = entry.join("device");
    links_to(&device, VGEM) || links_to(&device.join("driver"), VGEM)
}

/// vgem's nodes in the DRM class at `class` (`/sys/class/drm`). Exactly one
/// card and one render node must be vgem's.
pub fn vgem(class: &Path) -> Result<Vgem, &'static str> {
    let (mut card, mut render) = (None, None);
    let entries = fs::read_dir(class).map_err(|_| "the DRM class cannot be read")?;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_ENTRIES {
            return Err("the DRM class lists more entries than are read");
        }
        let entry = entry.map_err(|_| "the DRM class cannot be read")?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let slot = if numbered(name, "card") {
            &mut card
        } else if numbered(name, "renderD") {
            &mut render
        } else {
            continue;
        };
        if !is_vgem(&entry.path()) {
            continue;
        }
        let node = NodeName::new(name).ok_or("a vgem node's name is too long")?;
        if slot.is_some() {
            return Err("two vgem nodes of one kind");
        }
        *slot = Some(node);
    }
    match (card, render) {
        (Some(card), Some(render)) => Ok(Vgem { card, render }),
        _ => Err("vgem has no card or no render node"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use td_fs::TempDir;

    struct Sysfs {
        root: TempDir,
    }

    impl Sysfs {
        fn new() -> Sysfs {
            let root = TempDir::new("td-dmabuf-probe-sysfs").unwrap();
            fs::create_dir_all(root.path().join("class/drm")).unwrap();
            Sysfs { root }
        }

        fn class(&self) -> std::path::PathBuf {
            self.root.path().join("class/drm")
        }

        /// A minor `name` of the device at `devices/<device>`, linked as
        /// the kernel links it, with an optional driver link.
        fn minor(&self, device: &str, name: &str, driver: Option<&str>) {
            let devices = self.root.path().join("devices").join(device);
            fs::create_dir_all(devices.join("drm").join(name)).unwrap();
            if let Some(driver) = driver {
                let drivers = self.root.path().join("bus/any/drivers").join(driver);
                fs::create_dir_all(&drivers).unwrap();
                let link = devices.join("driver");
                if fs::symlink_metadata(&link).is_err() {
                    symlink(&drivers, link).unwrap();
                }
            }
            let entry = devices.join("drm").join(name);
            let device_link = entry.join("device");
            if fs::symlink_metadata(&device_link).is_err() {
                symlink(&devices, device_link).unwrap();
            }
            symlink(&entry, self.class().join(name)).unwrap();
        }
    }

    #[test]
    fn vgem_is_found_by_name_whatever_its_numbers() {
        let sysfs = Sysfs::new();
        sysfs.minor(
            "platform/simple-framebuffer.0",
            "card0",
            Some("simple-framebuffer"),
        );
        sysfs.minor("faux/vgem", "card1", Some("faux_driver"));
        sysfs.minor("faux/vgem", "renderD129", None);
        sysfs.minor("pci0000:00/0000:00:02.0", "renderD128", Some("virtio-pci"));
        let found = vgem(&sysfs.class()).unwrap();
        assert_eq!(found.card.as_str(), "card1");
        assert_eq!(found.render.as_str(), "renderD129");
        // By the driver's name, under any device name.
        let sysfs = Sysfs::new();
        sysfs.minor("platform/vgem.0", "card0", Some("vgem"));
        sysfs.minor("platform/vgem.0", "renderD128", None);
        let found = vgem(&sysfs.class()).unwrap();
        assert_eq!(found.card.as_str(), "card0");
        assert_eq!(found.render.as_str(), "renderD128");
    }

    #[test]
    fn no_vgem_or_two_is_refused() {
        let sysfs = Sysfs::new();
        sysfs.minor("pci0000:00/0000:00:02.0", "card0", Some("virtio-pci"));
        sysfs.minor("pci0000:00/0000:00:02.0", "renderD128", None);
        assert!(vgem(&sysfs.class()).is_err());
        // A card without its render node.
        let sysfs = Sysfs::new();
        sysfs.minor("faux/vgem", "card0", None);
        assert!(vgem(&sysfs.class()).is_err());
        // Two vgem cards.
        let sysfs = Sysfs::new();
        sysfs.minor("faux/vgem", "card0", None);
        sysfs.minor("faux/vgem", "renderD128", None);
        sysfs.minor("platform/vgem.1", "card1", Some("vgem"));
        assert!(vgem(&sysfs.class()).is_err());
        // Connectors and odd names are not nodes.
        let sysfs = Sysfs::new();
        sysfs.minor("faux/vgem", "card0", None);
        sysfs.minor("faux/vgem", "renderD128", None);
        sysfs.minor("faux/vgem", "card0-Virtual-1", None);
        sysfs.minor("faux/vgem", "card007", None);
        assert!(vgem(&sysfs.class()).is_ok());
        // An unreadable class.
        assert!(vgem(&sysfs.root.path().join("absent")).is_err());
    }

    #[test]
    fn an_overlong_class_is_refused() {
        let sysfs = Sysfs::new();
        sysfs.minor("faux/vgem", "card0", None);
        sysfs.minor("faux/vgem", "renderD128", None);
        for index in 0..MAX_ENTRIES {
            fs::create_dir(sysfs.class().join(format!("card0-DP-{index}"))).unwrap();
        }
        assert!(vgem(&sysfs.class()).is_err());
    }
}
