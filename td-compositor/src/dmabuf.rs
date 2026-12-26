//! What `zwp_linux_dmabuf_v1` says and checks: the render node td names,
//! the formats it advertises and the sealed table listing them, and the
//! import that turns a client's plane into a `DmabufBuffer`
//! (applications/hardware-rendering.md, "Accepting GPU buffers"). The
//! protocol's objects are `server.rs`'s.
//!
//! td names a render node and never opens one: the node is what a client's
//! driver opens, and its `dev_t` is the whole of what the protocol asks
//! for. With no render node to name the global is not advertised.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use crate::buffer::{
    DmabufBuffer, DmabufPlane, DmabufRefusal, DRM_FORMAT_MOD_LINEAR, SHM_BYTES_PER_PIXEL,
};
use crate::limits::HeldDescriptor;
use crate::output::{Fourcc, DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888};
use crate::{sys, MAX_UI_DIMENSION};

/// The `zwp_linux_dmabuf_v1` version td advertises: the first with
/// feedback, which is how Mesa learns the render node.
pub(crate) const VERSION: u32 = 4;

/// Every format and modifier td advertises, in format-table order: exactly
/// what CPU composition reads. Advertising a format and failing to
/// composite it is never acceptable, so this widens only with a path that
/// composites more.
pub(crate) const FORMATS: &[(Fourcc, u64)] = &[
    (DRM_FORMAT_XRGB8888, DRM_FORMAT_MOD_LINEAR),
    (DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR),
];

/// A format-table entry: the format, four bytes of padding and the
/// modifier, in native byte order.
const TABLE_ENTRY_BYTES: usize = 16;
const TABLE_BYTES: usize = FORMATS.len() * TABLE_ENTRY_BYTES;
/// The table's size as `format_table` carries it.
pub(crate) const TABLE_SIZE: u32 = TABLE_BYTES as u32;
/// `tranche_formats`: a `u16` table index per format.
const INDEX_BYTES: usize = FORMATS.len() * 2;

/// The DRM character major every card and render minor has.
const DRM_MAJOR: u64 = 226;
/// How many entries a sysfs DRM directory is read for: a device lists its
/// card and render minors, the class every minor and connector. A
/// directory with more is not read past, and names no render node.
const MAX_DRM_ENTRIES: usize = 256;
/// What a sysfs `dev` file holds, `MAJOR:MINOR` and a newline, is far
/// shorter.
const MAX_DEV_BYTES: u64 = 32;

/// The test mode: a boot carrying both words names vgem's render node,
/// which the compositor never opens. Either word alone is a normal boot.
const AUTOTEST_TOKEN: &str = "td.autotest=1";
const VGEM_TOKEN: &str = "td.vgem-dmabuf=1";
/// The name vgem registers its device under; it binds no driver of its own.
const VGEM: &str = "vgem";
const MAX_CMDLINE_BYTES: u64 = 8192;

/// The format table's bytes, which `sealed_table` seals.
fn table_bytes() -> [u8; TABLE_BYTES] {
    let mut table = [0u8; TABLE_BYTES];
    for (entry, (format, modifier)) in table
        .as_chunks_mut::<TABLE_ENTRY_BYTES>()
        .0
        .iter_mut()
        .zip(FORMATS)
    {
        let fields = format
            .value()
            .to_ne_bytes()
            .into_iter()
            .chain([0; 4])
            .chain(modifier.to_ne_bytes());
        for (slot, byte) in entry.iter_mut().zip(fields) {
            *slot = byte;
        }
    }
    table
}

/// The default tranche's indices: every entry of the table.
pub(crate) fn tranche_indices() -> [u8; INDEX_BYTES] {
    let mut indices = [0u8; INDEX_BYTES];
    for (pair, index) in indices.as_chunks_mut::<2>().0.iter_mut().zip(0u16..) {
        for (slot, byte) in pair.iter_mut().zip(index.to_ne_bytes()) {
            *slot = byte;
        }
    }
    indices
}

/// The advertised format a client's pair names, if it names one.
fn advertised(format: u32, modifier: u64) -> Option<Fourcc> {
    FORMATS
        .iter()
        .find(|(fourcc, linear)| fourcc.value() == format && *linear == modifier)
        .map(|(fourcc, _)| *fourcc)
}

/// The default feedback every client is sent: the render node's `dev_t`
/// and the format table, made once at startup.
pub(crate) struct Feedback {
    main_device: u64,
    table: File,
}

impl Feedback {
    /// The table is sealed against every change, then reopened read-only,
    /// so each client is sent a descriptor it cannot even ask to write
    /// through and that no other client can have changed.
    pub(crate) fn new(main_device: u64) -> Result<Feedback, String> {
        let sealed = sys::sealed_table(&table_bytes())?;
        let table = File::open(format!("/proc/self/fd/{}", sealed.as_raw_fd()))
            .map_err(|error| format!("reopen the dmabuf format table read-only: {error}"))?;
        Ok(Feedback { main_device, table })
    }

    /// `main_device` and `tranche_target_device`: a `dev_t`, as the
    /// protocol's array of its native bytes.
    pub(crate) fn device(&self) -> [u8; 8] {
        self.main_device.to_ne_bytes()
    }

    pub(crate) fn table(&self) -> &File {
        &self.table
    }
}

/// glibc's `makedev`, `major` and `minor`: the `dev_t` a client's
/// `drmGetDeviceFromDevId` reads back.
fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xffff_f000) << 32)
        | ((major & 0xfff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0xff)
}

pub(crate) use crate::device::device_numbers as major_minor;

fn is_render_name(name: &str) -> bool {
    name.strip_prefix("renderD")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// A render minor's `dev_t`, from its sysfs `dev` file.
fn render_device(node: &Path) -> Option<u64> {
    let mut text = String::new();
    File::open(node.join("dev"))
        .and_then(|file| file.take(MAX_DEV_BYTES).read_to_string(&mut text))
        .ok()?;
    let (major_text, minor_text) = text.trim_end().split_once(':')?;
    let device = makedev(major_text.parse().ok()?, minor_text.parse().ok()?);
    (major_minor(device).0 == DRM_MAJOR).then_some(device)
}

/// The render node of the card td drives: the one render minor listed
/// beside the card under its device in sysfs. None for a card with no
/// render node (simpledrm), and for a device listing more than one.
pub(crate) fn card_render_node(sys: &Path, card: &Path) -> Option<u64> {
    let card = fs::metadata(card).ok()?;
    // Only a character device's `rdev` names a device.
    if !card.file_type().is_char_device() {
        return None;
    }
    render_node_beside(sys, card.rdev())
}

/// The render minor beside the card minor `card` (a `dev_t`).
fn render_node_beside(sys: &Path, card: u64) -> Option<u64> {
    let (major, minor) = major_minor(card);
    if major != DRM_MAJOR {
        return None;
    }
    let drm = sys
        .join("dev/char")
        .join(format!("{major}:{minor}"))
        .join("device/drm");
    let mut found = None;
    for (index, entry) in fs::read_dir(drm).ok()?.enumerate() {
        if index >= MAX_DRM_ENTRIES {
            return None;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_name().to_str().is_some_and(is_render_name) {
            continue;
        }
        if found.replace(render_device(&entry.path())?).is_some() {
            return None;
        }
    }
    found
}

/// Whether a sysfs link resolves to something named `name`.
fn links_to(link: &Path, name: &str) -> bool {
    fs::read_link(link).is_ok_and(|target| target.file_name().is_some_and(|last| last == name))
}

/// vgem's render node, in the test mode: the one render minor in the DRM
/// class whose device, or that device's driver, is named vgem.
pub(crate) fn vgem_render_node(sys: &Path) -> Option<u64> {
    let mut found = None;
    for (index, entry) in fs::read_dir(sys.join("class/drm")).ok()?.enumerate() {
        if index >= MAX_DRM_ENTRIES {
            return None;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_name().to_str().is_some_and(is_render_name) {
            continue;
        }
        let node = entry.path();
        if !links_to(&node.join("device"), VGEM) && !links_to(&node.join("device/driver"), VGEM) {
            continue;
        }
        if found.replace(render_device(&node)?).is_some() {
            return None;
        }
    }
    found
}

#[derive(Default)]
pub(crate) struct BootTests {
    pub autotest: bool,
    pub vgem: bool,
}

fn boot_tests(cmdline: &str) -> BootTests {
    let has = |token| cmdline.split_ascii_whitespace().any(|word| word == token);
    let autotest = has(AUTOTEST_TOKEN);
    BootTests {
        autotest,
        vgem: autotest && has(VGEM_TOKEN),
    }
}

/// The boot's command line, read once at start; one that cannot be read
/// whole is an ordinary boot's.
pub(crate) fn read_boot_tests(cmdline: &Path) -> BootTests {
    let mut text = String::new();
    let read = File::open(cmdline)
        .and_then(|file| file.take(MAX_CMDLINE_BYTES + 1).read_to_string(&mut text));
    if read.is_ok_and(|count| count as u64 <= MAX_CMDLINE_BYTES) {
        boot_tests(&text)
    } else {
        BootTests::default()
    }
}

/// The render node the compositor names, if it names one: in the test
/// mode vgem's, otherwise the driven card's. A compositor driving no card
/// (fbdev with no card, headless) names none outside the test mode.
pub(crate) fn render_node(sys: &Path, card: Option<&Path>, test_mode: bool) -> Option<u64> {
    if test_mode {
        vgem_render_node(sys)
    } else {
        card_render_node(sys, card?)
    }
}

/// One `zwp_linux_buffer_params_v1.add`: the descriptor, owned from the
/// moment it arrived, and how its plane is laid out.
pub(crate) struct ParamsPlane {
    fd: OwnedFd,
    offset: u32,
    stride: u32,
    modifier: u64,
    held: HeldDescriptor,
}

impl ParamsPlane {
    pub(crate) fn new(
        fd: OwnedFd,
        offset: u32,
        stride: u32,
        modifier: u64,
        held: HeldDescriptor,
    ) -> ParamsPlane {
        ParamsPlane {
            fd,
            offset,
            stride,
            modifier,
            held,
        }
    }
}

/// Why an import was refused: a protocol error the client could have
/// avoided, or `Failed`, which `create` answers with `failed` and
/// `create_immed` with `invalid_wl_buffer`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImportRefusal {
    Incomplete,
    InvalidFormat,
    InvalidDimensions,
    OutOfBounds,
    /// Not a dma-buf, flags td cannot honour, dimensions past td's limit,
    /// a stride narrower than a row (a layout td cannot read),
    /// or a size that could not be measured.
    Failed,
}

/// A client's buffer, checked before it exists: a plane, positive
/// dimensions within td's limit, an advertised format and modifier, no
/// flags, a descriptor that is a dma-buf (not merely a mappable file: a
/// truncatable memfd would let a client fault its reader), and rows inside
/// the dmabuf's size as `lseek` measures it. Nothing is mapped.
/// `require_dma_buf` is false only where a host test stands a regular file
/// in for a dma-buf.
pub(crate) fn import(
    plane: Option<ParamsPlane>,
    width: i32,
    height: i32,
    format: u32,
    flags: u32,
    require_dma_buf: bool,
) -> Result<DmabufBuffer, ImportRefusal> {
    let plane = plane.ok_or(ImportRefusal::Incomplete)?;
    let (Ok(width), Ok(height)) = (usize::try_from(width), usize::try_from(height)) else {
        return Err(ImportRefusal::InvalidDimensions);
    };
    if width == 0 || height == 0 {
        return Err(ImportRefusal::InvalidDimensions);
    }
    let fourcc = advertised(format, plane.modifier).ok_or(ImportRefusal::InvalidFormat)?;
    if flags != 0 || width > MAX_UI_DIMENSION || height > MAX_UI_DIMENSION {
        return Err(ImportRefusal::Failed);
    }
    // A stride narrower than a row is a layout td cannot read, not a
    // plane reaching past its dmabuf.
    if !usize::try_from(plane.stride)
        .is_ok_and(|stride| stride >= width.saturating_mul(SHM_BYTES_PER_PIXEL))
    {
        return Err(ImportRefusal::Failed);
    }
    if require_dma_buf && !sys::is_dma_buf(&plane.fd) {
        return Err(ImportRefusal::Failed);
    }
    let ParamsPlane {
        fd,
        offset,
        stride,
        modifier,
        held,
    } = plane;
    // The size is measured on the dma-buf's own description, whose offset
    // the client shares; td reads nothing through it.
    let mut file = File::from(fd);
    let size = file
        .seek(SeekFrom::End(0))
        .map_err(|_| ImportRefusal::Failed)?;
    let plane = DmabufPlane::new(OwnedFd::from(file), offset, stride, size).counted(held);
    DmabufBuffer::new(
        width,
        height,
        fourcc,
        modifier,
        [Some(plane), None, None, None],
    )
    .map_err(|refusal| match refusal {
        DmabufRefusal::ZeroDimension => ImportRefusal::InvalidDimensions,
        DmabufRefusal::Format | DmabufRefusal::Modifier => ImportRefusal::InvalidFormat,
        DmabufRefusal::PlaneCount => ImportRefusal::Incomplete,
        DmabufRefusal::PlaneBounds => ImportRefusal::OutOfBounds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_dir::TempDir;
    use std::os::unix::fs::{symlink, FileExt};
    use std::path::PathBuf;

    /// A sysfs tree as the kernel lays it out: a minor's directory under its
    /// device, `dev/char` and `class/drm` links to it, and its `device`
    /// link back to the device.
    struct Sysfs {
        _root: TempDir,
        sys: PathBuf,
    }

    impl Sysfs {
        fn new() -> Sysfs {
            let root = TempDir::new("td-dmabuf-sysfs").unwrap();
            let sys = root.path().join("sys");
            for dir in ["dev/char", "class/drm"] {
                fs::create_dir_all(sys.join(dir)).unwrap();
            }
            Sysfs { _root: root, sys }
        }

        /// The minor `name` (`226:minor`) of the device at `device`, a path
        /// under `devices`.
        fn minor(&self, device: &str, name: &str, minor: u32) {
            let directory = self.sys.join("devices").join(device).join("drm").join(name);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("dev"), format!("226:{minor}\n")).unwrap();
            symlink(
                self.sys.join("devices").join(device),
                directory.join("device"),
            )
            .unwrap();
            symlink(&directory, self.sys.join(format!("dev/char/226:{minor}"))).unwrap();
            symlink(&directory, self.sys.join("class/drm").join(name)).unwrap();
        }

        /// A driver link on the device at `device`.
        fn driver(&self, device: &str, driver: &str) {
            let drivers = self.sys.join("bus/any/drivers").join(driver);
            fs::create_dir_all(&drivers).unwrap();
            symlink(
                &drivers,
                self.sys.join("devices").join(device).join("driver"),
            )
            .unwrap();
        }
    }

    fn device(minor: u64) -> u64 {
        makedev(DRM_MAJOR, minor)
    }

    #[test]
    fn a_dev_t_is_encoded_as_glibc_encodes_it() {
        assert_eq!(makedev(226, 128), 0xe280);
        assert_eq!(major_minor(makedev(226, 128)), (226, 128));
        for (major, minor) in [(226, 0), (226, 300), (4095, 0xff_ffff), (0xffff_f000, 1)] {
            assert_eq!(major_minor(makedev(major, minor)), (major, minor));
        }
    }

    /// The driven card's render node is the one listed beside it, at
    /// whatever minor: never assumed to be renderD128. A card with no
    /// render node (simpledrm), or a device listing two, names none, and
    /// another card's render node is never named.
    #[test]
    fn the_cards_render_node_is_found_beside_it_in_sysfs() {
        let sysfs = Sysfs::new();
        sysfs.minor("platform/simple-framebuffer.0", "card0", 0);
        sysfs.minor("pci0000:00/0000:03:00.0", "card1", 1);
        sysfs.minor("pci0000:00/0000:03:00.0", "renderD129", 129);
        sysfs.minor("pci0000:00/0000:04:00.0", "card2", 2);
        sysfs.minor("pci0000:00/0000:04:00.0", "renderD128", 128);
        sysfs.minor("pci0000:00/0000:05:00.0", "card3", 3);
        sysfs.minor("pci0000:00/0000:05:00.0", "renderD130", 130);
        sysfs.minor("pci0000:00/0000:05:00.0", "renderD131", 131);
        let sys = &sysfs.sys;
        assert_eq!(render_node_beside(sys, device(1)), Some(device(129)));
        assert_eq!(render_node_beside(sys, device(2)), Some(device(128)));
        assert_eq!(render_node_beside(sys, device(0)), None);
        assert_eq!(render_node_beside(sys, device(3)), None);
        assert_eq!(render_node_beside(sys, device(9)), None);
        // Not a DRM minor at all.
        assert_eq!(render_node_beside(sys, makedev(1, 1)), None);
        // What the backend opens is a path whose node is read; neither a
        // regular file nor another character device is a card.
        let file = sys.join("dev/char/226:1/dev");
        assert_eq!(card_render_node(sys, &file), None);
        assert_eq!(card_render_node(sys, Path::new("/dev/null")), None);
        assert_eq!(card_render_node(sys, &sys.join("absent")), None);
        // Only a character device's rdev is read: a directory or a fifo
        // names nothing whatever its rdev field holds.
        assert_eq!(card_render_node(sys, &sys.join("dev/char")), None);

        // A device directory longer than the bound is not read past and
        // names nothing, rather than whatever came first.
        let drm = sys.join("devices/pci0000:00/0000:03:00.0/drm");
        assert_eq!(render_node_beside(sys, device(1)), Some(device(129)));
        for index in 0..MAX_DRM_ENTRIES {
            fs::write(drm.join(format!("card1-DP-{index}")), "").unwrap();
        }
        assert_eq!(render_node_beside(sys, device(1)), None);
    }

    /// The DRM class is bounded the same way.
    #[test]
    fn an_overlong_drm_class_names_no_vgem() {
        let sysfs = Sysfs::new();
        sysfs.minor("faux/vgem", "renderD128", 128);
        assert_eq!(vgem_render_node(&sysfs.sys), Some(device(128)));
        for index in 0..MAX_DRM_ENTRIES {
            fs::write(sysfs.sys.join(format!("class/drm/card0-DP-{index}")), "").unwrap();
        }
        assert_eq!(vgem_render_node(&sysfs.sys), None);
    }

    /// Only the test mode names vgem's render node, found by name in the
    /// DRM class whatever its minor; outside it the card's is named, and a
    /// compositor driving no card names none.
    #[test]
    fn the_test_mode_names_vgems_render_node_and_nothing_else_does() {
        let sysfs = Sysfs::new();
        sysfs.minor("pci0000:00/0000:03:00.0", "card1", 1);
        sysfs.minor("pci0000:00/0000:03:00.0", "renderD129", 129);
        let sys = &sysfs.sys;
        // No vgem: the test mode names nothing rather than the card.
        assert_eq!(vgem_render_node(sys), None);
        sysfs.minor("faux/vgem", "card0", 0);
        sysfs.minor("faux/vgem", "renderD128", 128);
        sysfs.driver("faux/vgem", "faux_driver");
        assert_eq!(vgem_render_node(sys), Some(device(128)));
        assert_eq!(render_node(sys, None, true), Some(device(128)));
        assert_eq!(render_node(sys, None, false), None);
        // A card node path cannot be made here; the card branch is the
        // function above, reached only outside the test mode.
        let card = sys.join("dev/char/226:1/dev");
        assert_eq!(render_node(sys, Some(&card), false), None);

        // Found by its driver's name as well as its device's.
        let sysfs = Sysfs::new();
        sysfs.minor("platform/vgem.0", "renderD200", 200);
        sysfs.driver("platform/vgem.0", "vgem");
        sysfs.minor("pci0000:00/0000:03:00.0", "renderD129", 129);
        assert_eq!(vgem_render_node(&sysfs.sys), Some(device(200)));
        // Two vgem render nodes name neither.
        sysfs.minor("vgem", "renderD201", 201);
        assert_eq!(vgem_render_node(&sysfs.sys), None);
    }

    /// The test mode needs both words, whole; either alone, or a longer
    /// word that starts with one, is an ordinary boot, as is a command line
    /// that cannot be read whole.
    #[test]
    fn the_test_mode_takes_the_autotest_word_and_its_own() {
        assert!(boot_tests("ro td.autotest=1 quiet td.vgem-dmabuf=1").vgem);
        assert!(boot_tests("td.vgem-dmabuf=1 td.autotest=1\n").vgem);
        assert!(boot_tests("ro td.autotest=1 quiet").autotest);
        assert!(!boot_tests("td.autotest=10 xtd.autotest=1").autotest);
        for ordinary in [
            "",
            "ro quiet",
            "td.vgem-dmabuf=1",
            "td.autotest=1",
            "td.autotest=1 td.vgem-dmabuf=10",
            "td.autotest=10 td.vgem-dmabuf=1",
            "td.autotest=1 xtd.vgem-dmabuf=1",
            "td.autotest=1 td.vgem-dmabuf=0",
        ] {
            assert!(!boot_tests(ordinary).vgem, "{ordinary}");
        }
        let root = TempDir::new("td-dmabuf-cmdline").unwrap();
        let cmdline = root.path().join("cmdline");
        fs::write(
            &cmdline,
            "BOOT_IMAGE=/vmlinuz td.autotest=1 td.vgem-dmabuf=1\n",
        )
        .unwrap();
        assert!(read_boot_tests(&cmdline).vgem);
        fs::write(&cmdline, "BOOT_IMAGE=/vmlinuz td.vgem-dmabuf=1\n").unwrap();
        assert!(!read_boot_tests(&cmdline).vgem);
        let mut long = "td.autotest=1 td.vgem-dmabuf=1 ".to_string();
        long.push_str(&"x".repeat(MAX_CMDLINE_BYTES as usize));
        fs::write(&cmdline, long).unwrap();
        let long = read_boot_tests(&cmdline);
        assert!(!long.vgem && !long.autotest);
        let absent = read_boot_tests(&root.path().join("absent"));
        assert!(!absent.vgem && !absent.autotest);
    }

    /// The table: XRGB8888 then ARGB8888, each with four bytes of padding
    /// and the LINEAR modifier; the tranche lists both indices.
    #[test]
    fn the_format_table_lists_exactly_the_composited_pairs() {
        let mut expected = Vec::new();
        for format in [0x3432_5258u32, 0x3432_5241] {
            expected.extend_from_slice(&format.to_ne_bytes());
            expected.extend_from_slice(&[0; 4]);
            expected.extend_from_slice(&0u64.to_ne_bytes());
        }
        assert_eq!(table_bytes().to_vec(), expected);
        assert_eq!(TABLE_SIZE, 32);
        let mut indices = Vec::new();
        indices.extend_from_slice(&0u16.to_ne_bytes());
        indices.extend_from_slice(&1u16.to_ne_bytes());
        assert_eq!(tranche_indices().to_vec(), indices);
        let feedback = Feedback::new(device(129)).unwrap();
        assert_eq!(feedback.device(), device(129).to_ne_bytes());
        let mut back = [0u8; 32];
        feedback.table().read_exact_at(&mut back, 0).unwrap();
        assert_eq!(back.to_vec(), expected);
        // Opened read-only (`O_ACCMODE` zero in the kernel's flags), so a
        // client is never sent a descriptor that may ask to write.
        let info = fs::read_to_string(format!(
            "/proc/self/fdinfo/{}",
            feedback.table().as_raw_fd()
        ))
        .unwrap();
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .map(|flags| u32::from_str_radix(flags.trim(), 8).unwrap())
            .unwrap();
        assert_eq!(flags & 0o3, 0, "{info}");
        assert!(feedback.table().write_all_at(&[1], 0).is_err());
        assert!(advertised(0x3432_5258, DRM_FORMAT_MOD_LINEAR).is_some());
        assert!(advertised(0x3432_5241, DRM_FORMAT_MOD_LINEAR).is_some());
        assert!(advertised(0x3432_5258, 1).is_none());
        assert!(advertised(0x3231_4752, DRM_FORMAT_MOD_LINEAR).is_none());
    }

    fn plane(bytes: usize, offset: u32, stride: u32, modifier: u64) -> Option<ParamsPlane> {
        let root = TempDir::new("td-dmabuf-plane").unwrap();
        let path = root.path().join("plane");
        fs::write(&path, vec![0u8; bytes]).unwrap();
        let fd = OwnedFd::from(File::open(&path).unwrap());
        Some(ParamsPlane::new(
            fd,
            offset,
            stride,
            modifier,
            HeldDescriptor::for_test(),
        ))
    }

    /// Each check refuses on its own, before a buffer exists; a regular
    /// file passes only where a test stands it in for a dma-buf.
    #[test]
    fn an_import_checks_everything_before_a_buffer_exists() {
        let linear = DRM_FORMAT_MOD_LINEAR;
        let xrgb = 0x3432_5258;
        let import = |plane, size: (i32, i32), format, flags, files: bool| {
            super::import(plane, size.0, size.1, format, flags, !files)
                .map(|buffer| (buffer.width(), buffer.height(), buffer.charge()))
        };
        let ok = import(plane(64, 8, 12, linear), (3, 4), xrgb, 0, true).unwrap();
        assert_eq!((ok.0, ok.1), (3, 4));
        assert_eq!(ok.2, crate::buffer::BufferCharge::dmabuf(64));
        for (case, refusal) in [
            (
                import(None, (2, 2), xrgb, 0, true),
                ImportRefusal::Incomplete,
            ),
            (
                import(plane(16, 0, 8, linear), (0, 2), xrgb, 0, true),
                ImportRefusal::InvalidDimensions,
            ),
            (
                import(plane(16, 0, 8, linear), (2, -2), xrgb, 0, true),
                ImportRefusal::InvalidDimensions,
            ),
            (
                import(plane(16, 0, 8, linear), (2, 2), 0x3231_4752, 0, true),
                ImportRefusal::InvalidFormat,
            ),
            (
                import(plane(16, 0, 8, 1 << 56), (2, 2), xrgb, 0, true),
                ImportRefusal::InvalidFormat,
            ),
            (
                import(plane(16, 0, 8, linear), (2, 2), xrgb, 1, true),
                ImportRefusal::Failed,
            ),
            (
                import(plane(16, 0, 8, linear), (16_385, 1), xrgb, 0, true),
                ImportRefusal::Failed,
            ),
            (
                import(plane(16, 0, 8, linear), (2, 2), xrgb, 0, false),
                ImportRefusal::Failed,
            ),
            (
                import(plane(16, 4, 8, linear), (2, 2), xrgb, 0, true),
                ImportRefusal::OutOfBounds,
            ),
            (
                import(plane(16, 0, 4, linear), (2, 2), xrgb, 0, true),
                ImportRefusal::Failed,
            ),
            (
                import(plane(16, 0, 8, linear), (2, 3), xrgb, 0, true),
                ImportRefusal::OutOfBounds,
            ),
            (
                import(plane(16, u32::MAX, 8, linear), (2, 2), xrgb, 0, true),
                ImportRefusal::OutOfBounds,
            ),
        ] {
            assert_eq!(case.unwrap_err(), refusal);
        }
        // A memfd is no dma-buf either.
        let memfd = OwnedFd::from(crate::copier::destination(2, 2).unwrap());
        let plane = Some(ParamsPlane::new(
            memfd,
            0,
            8,
            linear,
            HeldDescriptor::for_test(),
        ));
        assert_eq!(
            super::import(plane, 2, 2, xrgb, 0, true).err(),
            Some(ImportRefusal::Failed)
        );
    }
}
