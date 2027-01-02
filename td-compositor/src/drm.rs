//! The DRM/KMS output backend: discovery, and the swap chain `run --card`
//! drives.
//!
//! Discovery decides which connector to believe, which of its modes to want,
//! and which CRTC can drive it. It is kept apart from the chain so the
//! selection is testable against recorded connector shapes instead of against
//! a card. `open_kms` then takes DRM mastership for the compositor's life,
//! modesets, and hands back a `SwapChain` of two dumb buffers, with the
//! cursor plane's two images when the CRTC has one, and the reader for its
//! page-flip completions.
//!
//! The kernel ABI lives in `sys.rs` with the rest of it. What is here is
//! policy.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::buffer::{DamageRect, DamageRegion};
use crate::output::{
    CursorFault, CursorImage, CursorPlaneSize, CursorUpdate, Damage, Fourcc, FrameId, FrameTarget,
    FrameView, OutputBackend, OutputDimensions, ResetState, StagedCursor, Submission,
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888,
};
use crate::sys;
use td_gpu::frames::{Job as ComputeJob, Slot as ComputeSlot};

/// `O_CLOEXEC`. The x86-64 value, as `sys.rs` says of its own flag words: a
/// card descriptor must not survive into a client or a jailed application,
/// which is the one thing an inherited DRM fd would hand them.
const O_CLOEXEC: i32 = 0o2_000_000;

/// `ENOENT`: an object id that no longer names one, as a connector unplugged
/// between being listed and being read answers.
const ENOENT: i32 = 2;

/// `EBUSY`, `ENOMEM`, `EINTR` and `EAGAIN`: the answers that say a commit
/// could not be made now, not that the driver will not take it.
const EBUSY: i32 = 16;
const ENOMEM: i32 = 12;
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;

/// `DRM_MODE_CONNECTOR_*`, for reporting only. A connector's type does not
/// change what td does with it — a virtual sink and an HDMI one are scanned out
/// the same way — but an unreadable proof line is a proof nobody checks, and
/// "Virtual-1" is what makes the virtio-gpu case recognisable at a glance.
const CONNECTOR_TYPES: [(u32, &str); 21] = [
    (0, "Unknown"),
    (1, "VGA"),
    (2, "DVI-I"),
    (3, "DVI-D"),
    (4, "DVI-A"),
    (5, "Composite"),
    (6, "SVIDEO"),
    (7, "LVDS"),
    (8, "Component"),
    (9, "DIN"),
    (10, "DisplayPort"),
    (11, "HDMI-A"),
    (12, "HDMI-B"),
    (13, "TV"),
    (14, "eDP"),
    (15, "Virtual"),
    (16, "DSI"),
    (17, "DPI"),
    (18, "Writeback"),
    (19, "SPI"),
    (20, "USB"),
];

/// How much the kernel is willing to say about a connector's sink.
///
/// Ordered deliberately, and the declaration order IS the preference: the
/// kernel's own advice in `enum drm_connector_status` is to light an `unknown`
/// connector only when nothing reports `connected`. `Unknown` does not mean
/// absent — probing would have flickered, or a resource was busy — so it is a
/// fallback rather than a rejection.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Confidence {
    Unknown,
    Connected,
}

/// A connector that can be scanned out, and everything needed to do it.
#[derive(Clone, Copy)]
pub struct Scanout {
    pub connector_id: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: u32,
    pub encoder_id: u32,
    pub crtc_id: u32,
    pub mode: sys::DrmModeInfo,
    pub mm_width: u32,
    pub mm_height: u32,
}

impl Scanout {
    /// The connector's name as the kernel's own tools spell it: type and the
    /// per-type number, e.g. `Virtual-1`.
    pub fn connector_name(&self) -> String {
        let kind = CONNECTOR_TYPES
            .iter()
            .find(|(number, _)| *number == self.connector_type)
            .map(|(_, name)| *name)
            .unwrap_or("Unknown");
        format!("{kind}-{}", self.connector_type_id)
    }

    /// The mode's size. The connector's rotation property and physical size
    /// are not read: td draws every output upright at scale 1.
    pub fn dimensions(&self) -> Result<OutputDimensions, String> {
        let width = usize::from(self.mode.hdisplay);
        let height = usize::from(self.mode.vdisplay);
        if width == 0 || height == 0 {
            return Err(format!(
                "connector {} offers mode '{}' with a zero {} — nothing can be scanned out at that size",
                self.connector_name(),
                self.mode.name(),
                if width == 0 { "width" } else { "height" }
            ));
        }
        Ok(OutputDimensions { width, height })
    }
}

/// What one card answered.
pub struct Discovery {
    pub driver: String,
    pub scanout: Scanout,
    pub planes: Planes,
}

impl Discovery {
    /// One line, for a proof to match and a person to read.
    pub fn describe(&self) -> String {
        let mode = self.scanout.mode;
        format!(
            "driver={} connector={}#{} status={} crtc={} encoder={} mode={}x{}@{} name={} \
             preferred={} mm={}x{} planes={}",
            self.driver,
            self.scanout.connector_name(),
            self.scanout.connector_id,
            match self.scanout.connection {
                sys::DRM_MODE_CONNECTED => "connected",
                sys::DRM_MODE_UNKNOWNCONNECTION => "unknown",
                _ => "other",
            },
            self.scanout.crtc_id,
            self.scanout.encoder_id,
            mode.hdisplay,
            mode.vdisplay,
            mode.vrefresh,
            mode.name(),
            mode.is_preferred(),
            self.scanout.mm_width,
            self.scanout.mm_height,
            self.planes,
        )
    }
}

/// What a plane is, by its immutable `type` property.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaneKind {
    Overlay,
    Primary,
    Cursor,
    /// No `type` property, or a value this ABI does not define.
    Unknown,
}

impl PlaneKind {
    fn from_type(value: u64) -> PlaneKind {
        match value {
            sys::DRM_PLANE_TYPE_OVERLAY => PlaneKind::Overlay,
            sys::DRM_PLANE_TYPE_PRIMARY => PlaneKind::Primary,
            sys::DRM_PLANE_TYPE_CURSOR => PlaneKind::Cursor,
            _ => PlaneKind::Unknown,
        }
    }

    fn name(self) -> &'static str {
        match self {
            PlaneKind::Overlay => "overlay",
            PlaneKind::Primary => "primary",
            PlaneKind::Cursor => "cursor",
            PlaneKind::Unknown => "unknown",
        }
    }
}

/// One plane the selected CRTC can use, as discovery read it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaneShape {
    pub id: u32,
    pub kind: PlaneKind,
    /// Formats `GETPLANE` lists.
    pub formats: usize,
    /// What its `IN_FORMATS` blob says.
    pub modifier_pairs: ModifierPairs,
    /// Its `zpos` bounds, or `None` when it has no range-typed `zpos`.
    pub zpos: Option<(u64, u64)>,
    /// The property id only for a writable range.
    writable_zpos: Option<u32>,
    /// The CRTC it is on now, or zero for none.
    pub crtc_id: u32,
    /// The ids of the properties an atomic commit sets on it.
    pub properties: PlaneProperties,
}

/// A plane's `IN_FORMATS`, kept apart from its absence so a hardware log
/// is not misread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModifierPairs {
    /// The plane has no `IN_FORMATS` property.
    Absent,
    /// The blob could not be read or did not parse.
    Unreadable,
    /// The format-and-modifier pairs the blob admits.
    Known(PlaneFormats),
}

/// The pair count and the two linear layouts td can currently composite.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlaneFormats {
    count: usize,
    linear_xrgb: bool,
    linear_argb: bool,
}

const NO_PLANE: PlaneShape = PlaneShape {
    id: 0,
    kind: PlaneKind::Unknown,
    formats: 0,
    modifier_pairs: ModifierPairs::Absent,
    zpos: None,
    writable_zpos: None,
    crtc_id: 0,
    properties: PlaneProperties::NONE,
};

/// A plane property an atomic commit sets, by the name the kernel gives it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaneProperty {
    FbId,
    CrtcId,
    SrcX,
    SrcY,
    SrcW,
    SrcH,
    CrtcX,
    CrtcY,
    CrtcW,
    CrtcH,
    /// A virtual driver's cursor plane: where in its image the pointer is.
    HotspotX,
    HotspotY,
}

/// Each `PlaneProperty` and its name; its index is the property's place
/// in `PlaneProperties`.
const PLANE_PROPERTY_NAMES: [(PlaneProperty, &str); PLANE_PROPERTY_COUNT] = [
    (PlaneProperty::FbId, "FB_ID"),
    (PlaneProperty::CrtcId, "CRTC_ID"),
    (PlaneProperty::SrcX, "SRC_X"),
    (PlaneProperty::SrcY, "SRC_Y"),
    (PlaneProperty::SrcW, "SRC_W"),
    (PlaneProperty::SrcH, "SRC_H"),
    (PlaneProperty::CrtcX, "CRTC_X"),
    (PlaneProperty::CrtcY, "CRTC_Y"),
    (PlaneProperty::CrtcW, "CRTC_W"),
    (PlaneProperty::CrtcH, "CRTC_H"),
    (PlaneProperty::HotspotX, "HOTSPOT_X"),
    (PlaneProperty::HotspotY, "HOTSPOT_Y"),
];
const PLANE_PROPERTY_COUNT: usize = 12;

/// The property ids a plane answered for each `PlaneProperty`, zero for one
/// it does not have.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaneProperties {
    ids: [u32; PLANE_PROPERTY_COUNT],
}

impl PlaneProperties {
    const NONE: PlaneProperties = PlaneProperties {
        ids: [0; PLANE_PROPERTY_COUNT],
    };

    fn index(property: PlaneProperty) -> Option<usize> {
        PLANE_PROPERTY_NAMES
            .iter()
            .position(|(named, _)| *named == property)
    }

    fn record(&mut self, property: PlaneProperty, id: u32) {
        if let Some(slot) = Self::index(property).and_then(|at| self.ids.get_mut(at)) {
            *slot = id;
        }
    }

    /// The property's id, if the plane has it.
    pub fn get(&self, property: PlaneProperty) -> Option<u32> {
        Self::index(property)
            .and_then(|at| self.ids.get(at))
            .copied()
            .filter(|id| *id != 0)
    }

    /// The property's id, or which one is missing.
    fn require(&self, property: PlaneProperty) -> Result<u32, sys::DrmFailure> {
        self.get(property).ok_or(sys::DrmFailure::Missing {
            property: PLANE_PROPERTY_NAMES
                .iter()
                .find(|(named, _)| *named == property)
                .map_or("PLANE_PROPERTY", |(_, name)| *name),
        })
    }
}

/// Ceilings on discovery's fixed storage. A plane or property list past one
/// is reported, not truncated; a property's value list past
/// `MAX_PROPERTY_VALUES` is reported with its full count and not read.
/// None is a hardware limit: DCN has four pipes of at most five planes, and
/// its planes list a few dozen formats.
const MAX_CARD_PLANES: usize = 64;
const MAX_CRTC_PLANES: usize = 16;
const MAX_PLANE_FORMATS: usize = 128;
const MAX_PLANE_PROPERTIES: usize = 64;
const MAX_PROPERTY_VALUES: usize = 16;
const MAX_IN_FORMATS_BYTES: usize = 16 * 1024;

/// The planes the selected CRTC can use, or why they could not be read.
/// Fixed storage, so discovery allocates nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Planes {
    shapes: [PlaneShape; MAX_CRTC_PLANES],
    len: usize,
    failure: Option<sys::DrmFailure>,
}

impl Planes {
    fn empty() -> Planes {
        Planes {
            shapes: [NO_PLANE; MAX_CRTC_PLANES],
            len: 0,
            failure: None,
        }
    }

    /// Append a plane, or refuse one past the fixed storage.
    fn add(&mut self, shape: PlaneShape) -> Result<(), sys::DrmFailure> {
        let Some(slot) = self.shapes.get_mut(self.len) else {
            return Err(sys::DrmFailure::Exceeds {
                operation: "CRTC_PLANES",
                reported: u64::try_from(self.len)
                    .unwrap_or(u64::MAX)
                    .saturating_add(1),
                capacity: u64::try_from(MAX_CRTC_PLANES).unwrap_or(u64::MAX),
            });
        };
        *slot = shape;
        self.len += 1;
        Ok(())
    }

    fn failed(failure: sys::DrmFailure) -> Planes {
        Planes {
            shapes: [NO_PLANE; MAX_CRTC_PLANES],
            len: 0,
            failure: Some(failure),
        }
    }

    /// The planes read, in the card's order.
    pub fn shapes(&self) -> &[PlaneShape] {
        self.shapes.get(..self.len).unwrap_or_default()
    }
}

/// `id/kind/fFORMATS/pPAIRS/zMIN-MAX`, comma-separated, with `-` for an
/// absent property and `p?` for an unreadable `IN_FORMATS`; or
/// `unavailable/REASON`. No whitespace, so the boot marker stays one field.
impl std::fmt::Display for Planes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(failure) = self.failure {
            return write!(f, "unavailable/{failure}");
        }
        if self.len == 0 {
            return f.write_str("none");
        }
        for (index, shape) in self.shapes().iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            write!(f, "{}/{}/f{}", shape.id, shape.kind.name(), shape.formats)?;
            match shape.modifier_pairs {
                ModifierPairs::Known(pairs) => {
                    write!(f, "/p{}", pairs.count)?;
                    if pairs.linear_xrgb {
                        f.write_str("+XR24")?;
                    }
                    if pairs.linear_argb {
                        f.write_str("+AR24")?;
                    }
                }
                ModifierPairs::Absent => f.write_str("/p-")?,
                ModifierPairs::Unreadable => f.write_str("/p?")?,
            }
            match shape.zpos {
                Some((low, high)) => write!(f, "/z{low}-{high}")?,
                None => f.write_str("/z-")?,
            }
        }
        Ok(())
    }
}

/// The pairs an `IN_FORMATS` blob admits, or `None` when malformed.
///
/// The blob is `struct drm_format_modifier_blob` (24 bytes: version, flags,
/// format count and offset, modifier count and offset), an array of `u32`
/// formats, and an array of 24-byte `struct drm_format_modifier`: a `u64`
/// bitmask over the 64 formats starting at its `offset`, the offset, padding,
/// and the `u64` modifier.
fn in_formats_pairs(blob: &[u8]) -> Option<PlaneFormats> {
    const HEADER: usize = 24;
    const RECORD: usize = 24;
    let word = |at: usize| -> Option<u32> {
        let bytes = blob.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let quad = |at: usize| -> Option<u64> {
        let bytes = blob.get(at..at.checked_add(8)?)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    };
    if blob.len() < HEADER || word(0)? != 1 || word(4)? != 0 {
        return None;
    }
    let count_formats = usize::try_from(word(8)?).ok()?;
    let formats_offset = usize::try_from(word(12)?).ok()?;
    let count_modifiers = usize::try_from(word(16)?).ok()?;
    let modifiers_offset = usize::try_from(word(20)?).ok()?;
    let formats_end = formats_offset.checked_add(count_formats.checked_mul(4)?)?;
    let modifiers_end = modifiers_offset.checked_add(count_modifiers.checked_mul(RECORD)?)?;
    if formats_offset < HEADER
        || modifiers_offset < HEADER
        || formats_end > blob.len()
        || modifiers_end > blob.len()
        || (formats_offset < modifiers_end && modifiers_offset < formats_end)
    {
        return None;
    }
    let mut pairs = PlaneFormats::default();
    for index in 0..count_modifiers {
        let record = modifiers_offset.checked_add(index.checked_mul(RECORD)?)?;
        let mask = quad(record)?;
        let base = usize::try_from(word(record.checked_add(8)?)?).ok()?;
        // Only bits naming a format the blob lists count.
        let listed = count_formats.saturating_sub(base).min(64);
        let in_range = if listed >= 64 {
            mask
        } else {
            mask & ((1u64 << listed) - 1)
        };
        pairs.count = pairs
            .count
            .checked_add(usize::try_from(in_range.count_ones()).ok()?)?;
        if quad(record.checked_add(16)?)? != crate::buffer::DRM_FORMAT_MOD_LINEAR {
            continue;
        }
        let mut bits = in_range;
        while bits != 0 {
            let index = base.checked_add(usize::try_from(bits.trailing_zeros()).ok()?)?;
            let format = word(formats_offset.checked_add(index.checked_mul(4)?)?)?;
            pairs.linear_xrgb |= format == DRM_FORMAT_XRGB8888.value();
            pairs.linear_argb |= format == DRM_FORMAT_ARGB8888.value();
            bits &= bits - 1;
        }
    }
    Some(pairs)
}

/// Read the planes `crtc_index` can use, or report why not.
///
/// Not fatal here: the report says why, and `open_kms` refuses a card whose
/// CRTC has no primary plane it can drive.
fn discover_planes(card: &File, crtc_index: Option<usize>) -> Planes {
    let Some(crtc_index) = crtc_index else {
        return Planes::failed(sys::DrmFailure::Refused {
            operation: "CRTC_NOT_LISTED",
        });
    };
    match read_planes(card, crtc_index) {
        Ok(planes) => planes,
        Err(failure) => Planes::failed(failure),
    }
}

/// Whether a plane whose `possible_crtcs` is this mask can be used on the
/// CRTC at `crtc_index`. The mask is over INDEXES, and an index past its 32
/// bits is unreachable rather than an undefined shift.
fn usable_on(possible_crtcs: u32, crtc_index: usize) -> bool {
    u32::try_from(crtc_index)
        .ok()
        .filter(|bit| *bit < u32::BITS)
        .is_some_and(|bit| possible_crtcs & (1u32 << bit) != 0)
}

/// What one plane property contributes to its shape.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PropertyUse {
    Kind(PlaneKind),
    Zpos(u64, u64),
    InFormats(u32),
    Control(PlaneProperty),
    Ignored,
}

/// Decide what a property means, from its metadata, its current value and
/// its values when they were read whole.
fn classify(property: &sys::DrmProperty, value: u64, values: Option<&[u64]>) -> PropertyUse {
    if property.is_named("type") {
        PropertyUse::Kind(PlaneKind::from_type(value))
    } else if property.is_named("zpos") && property.flags & sys::DRM_MODE_PROP_RANGE != 0 {
        match values {
            Some(&[low, high]) => PropertyUse::Zpos(low, high),
            _ => PropertyUse::Ignored,
        }
    } else if property.is_named("IN_FORMATS") {
        u32::try_from(value).map_or(PropertyUse::Ignored, PropertyUse::InFormats)
    } else if let Some((control, _)) = PLANE_PROPERTY_NAMES
        .iter()
        .find(|(_, name)| property.is_named(name))
    {
        PropertyUse::Control(*control)
    } else {
        PropertyUse::Ignored
    }
}

/// Read every plane the card lists for this descriptor. Run after
/// `ClientCap::Atomic`, so primary and cursor planes are listed too.
fn read_planes(card: &File, crtc_index: usize) -> Result<Planes, sys::DrmFailure> {
    let mut ids = [0u32; MAX_CARD_PLANES];
    let ids = sys::drm_plane_ids(card, &mut ids)?;
    let mut planes = Planes::empty();
    let mut formats = [0u32; MAX_PLANE_FORMATS];
    for &id in ids {
        let plane = sys::drm_plane(card, id, &mut formats)?;
        if !usable_on(plane.possible_crtcs, crtc_index) {
            continue;
        }
        let mut shape = read_plane_properties(card, id)?;
        shape.formats = plane.format_count;
        shape.crtc_id = plane.crtc_id;
        planes.add(shape)?;
    }
    Ok(planes)
}

fn read_plane_properties(card: &File, plane_id: u32) -> Result<PlaneShape, sys::DrmFailure> {
    let mut ids = [0u32; MAX_PLANE_PROPERTIES];
    let mut values = [0u64; MAX_PLANE_PROPERTIES];
    let count =
        sys::drm_object_properties(card, sys::DrmObject::Plane(plane_id), &mut ids, &mut values)?;
    let mut shape = PlaneShape {
        id: plane_id,
        ..NO_PLANE
    };
    let mut bounds = [0u64; MAX_PROPERTY_VALUES];
    for (property_id, value) in ids.iter().zip(values.iter()).take(count) {
        let property = sys::drm_property(card, *property_id, &mut bounds)?;
        match classify(&property, *value, property.values(&bounds)) {
            PropertyUse::Kind(kind) => shape.kind = kind,
            PropertyUse::Zpos(low, high) => {
                shape.zpos = Some((low, high));
                shape.writable_zpos =
                    (property.flags & sys::DRM_MODE_PROP_IMMUTABLE == 0).then_some(*property_id);
            }
            PropertyUse::InFormats(blob_id) => {
                // An unreadable blob leaves this plane's pairs unknown rather
                // than costing every plane its description.
                let mut blob = [0u8; MAX_IN_FORMATS_BYTES];
                shape.modifier_pairs = sys::drm_property_blob(card, blob_id, &mut blob)
                    .ok()
                    .and_then(in_formats_pairs)
                    .map_or(ModifierPairs::Unreadable, ModifierPairs::Known);
            }
            PropertyUse::Control(control) => shape.properties.record(control, *property_id),
            PropertyUse::Ignored => {}
        }
    }
    Ok(shape)
}

/// The plane of `kind` a commit on `crtc_id` drives: one already on that
/// CRTC, else the first on none. A plane another CRTC shows is never taken,
/// which would change that CRTC's picture and add its completion event to
/// ours.
fn select_plane(planes: &Planes, kind: PlaneKind, crtc_id: u32) -> Option<PlaneShape> {
    let of_kind = || {
        planes
            .shapes()
            .iter()
            .filter(move |plane| plane.kind == kind)
    };
    of_kind()
        .find(|plane| plane.crtc_id == crtc_id)
        .or_else(|| of_kind().find(|plane| plane.crtc_id == 0))
        .copied()
}

/// The ids of the properties named in `names` on `object`, in that order,
/// zero for each it does not have.
fn property_ids<const N: usize>(
    card: &File,
    object: sys::DrmObject,
    names: [&str; N],
) -> Result<[u32; N], sys::DrmFailure> {
    let mut ids = [0u32; MAX_PLANE_PROPERTIES];
    let mut values = [0u64; MAX_PLANE_PROPERTIES];
    let count = sys::drm_object_properties(card, object, &mut ids, &mut values)?;
    let mut bounds = [0u64; MAX_PROPERTY_VALUES];
    let mut found = [0u32; N];
    for property_id in ids.iter().take(count) {
        // A property that will not describe itself is not one of the named
        // ones this asks for; the caller refuses one it needs by name.
        let Ok(property) = sys::drm_property(card, *property_id, &mut bounds) else {
            continue;
        };
        for (slot, name) in found.iter_mut().zip(names) {
            if property.is_named(name) {
                *slot = *property_id;
            }
        }
    }
    Ok(found)
}

/// A property id read as present, or the property named missing.
fn present(id: u32, property: &'static str) -> Result<u32, sys::DrmFailure> {
    (id != 0)
        .then_some(id)
        .ok_or(sys::DrmFailure::Missing { property })
}

/// The CRTC an atomic commit drives, and its two properties.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CrtcControl {
    id: u32,
    active: u32,
    mode_id: u32,
}

impl CrtcControl {
    fn read(card: &File, id: u32) -> Result<CrtcControl, sys::DrmFailure> {
        let [active, mode_id] =
            property_ids(card, sys::DrmObject::Crtc(id), ["ACTIVE", "MODE_ID"])?;
        Ok(CrtcControl {
            id,
            active: present(active, "ACTIVE")?,
            mode_id: present(mode_id, "MODE_ID")?,
        })
    }
}

/// A connector and its `CRTC_ID` property, which routes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ConnectorControl {
    id: u32,
    crtc_id: u32,
}

impl ConnectorControl {
    fn read(card: &File, id: u32) -> Result<ConnectorControl, sys::DrmFailure> {
        let [crtc_id] = property_ids(card, sys::DrmObject::Connector(id), ["CRTC_ID"])?;
        Ok(ConnectorControl {
            id,
            crtc_id: present(crtc_id, "CRTC_ID")?,
        })
    }
}

/// A plane an atomic commit puts a framebuffer on: every property a whole
/// placement sets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PlaneControl {
    id: u32,
    fb_id: u32,
    crtc_id: u32,
    /// `SRC_X`, `SRC_Y`, `SRC_W`, `SRC_H`: the framebuffer's rectangle in
    /// 16.16 fixed point.
    src: [u32; 4],
    /// `CRTC_X`, `CRTC_Y`, `CRTC_W`, `CRTC_H`: where on the CRTC it goes.
    dst: [u32; 4],
}

impl PlaneControl {
    fn from_shape(shape: &PlaneShape) -> Result<PlaneControl, sys::DrmFailure> {
        let properties = &shape.properties;
        Ok(PlaneControl {
            id: shape.id,
            fb_id: properties.require(PlaneProperty::FbId)?,
            crtc_id: properties.require(PlaneProperty::CrtcId)?,
            src: [
                properties.require(PlaneProperty::SrcX)?,
                properties.require(PlaneProperty::SrcY)?,
                properties.require(PlaneProperty::SrcW)?,
                properties.require(PlaneProperty::SrcH)?,
            ],
            dst: [
                properties.require(PlaneProperty::CrtcX)?,
                properties.require(PlaneProperty::CrtcY)?,
                properties.require(PlaneProperty::CrtcW)?,
                properties.require(PlaneProperty::CrtcH)?,
            ],
        })
    }

    /// Show `fb_id` on `crtc`: the framebuffer's `src` rectangle (pixels,
    /// at `x`, `y`, `width` by `height`) at `dst` on the CRTC.
    fn place(
        &self,
        request: &mut sys::AtomicRequest,
        crtc: u32,
        fb_id: u32,
        src: (u32, u32, u32, u32),
        dst: (i32, i32, u32, u32),
    ) -> Result<(), sys::DrmFailure> {
        let fixed = |pixels: u32| u64::from(pixels) << 16;
        // `CRTC_X` and `CRTC_Y` are signed ranges, read as the `i64` the
        // `u64` holds.
        let signed = |at: i32| i64::from(at).cast_unsigned();
        let [src_x, src_y, src_w, src_h] = self.src;
        let [dst_x, dst_y, dst_w, dst_h] = self.dst;
        for (property, value) in [
            (self.fb_id, u64::from(fb_id)),
            (self.crtc_id, u64::from(crtc)),
            (src_x, fixed(src.0)),
            (src_y, fixed(src.1)),
            (src_w, fixed(src.2)),
            (src_h, fixed(src.3)),
            (dst_x, signed(dst.0)),
            (dst_y, signed(dst.1)),
            (dst_w, u64::from(dst.2)),
            (dst_h, u64::from(dst.3)),
        ] {
            request.set(self.id, property, value)?;
        }
        Ok(())
    }

    /// Take the plane off every CRTC: no framebuffer, no CRTC.
    fn clear(&self, request: &mut sys::AtomicRequest) -> Result<(), sys::DrmFailure> {
        request.set(self.id, self.fb_id, 0)?;
        request.set(self.id, self.crtc_id, 0)
    }
}

/// What the driver would accept above the current primary, without a modeset.
#[derive(Debug, Eq, PartialEq)]
enum OverlayProbe {
    None,
    Accepted(u32, u64),
    Refused(u32, sys::DrmFailure),
}

impl std::fmt::Display for OverlayProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::Accepted(id, z) => write!(f, "{id}/z{z}/ok"),
            Self::Refused(id, failure) => write!(f, "{id}/{failure}"),
        }
    }
}

/// An overlay plane the backend keeps off: the two properties that do it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OverlayControl {
    id: u32,
    fb_id: u32,
    crtc_id: u32,
}

const NO_OVERLAY: OverlayControl = OverlayControl {
    id: 0,
    fb_id: 0,
    crtc_id: 0,
};

const NO_CONNECTOR: ConnectorControl = ConnectorControl { id: 0, crtc_id: 0 };

/// How many connectors the saved state may route to the driven CRTC. A
/// CRTC cloned to more sinks than this is refused rather than restored to
/// some of them.
const MAX_ROUTED_CONNECTORS: usize = 8;

/// The cursor plane an atomic commit puts the pointer on: a placement, and
/// the hotspot properties a virtual driver's cursor plane has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CursorControl {
    plane: PlaneControl,
    hotspot: Option<(u32, u32)>,
}

impl CursorControl {
    fn from_shape(shape: &PlaneShape) -> Result<CursorControl, sys::DrmFailure> {
        let hotspot = shape
            .properties
            .get(PlaneProperty::HotspotX)
            .zip(shape.properties.get(PlaneProperty::HotspotY));
        Ok(CursorControl {
            plane: PlaneControl::from_shape(shape)?,
            hotspot,
        })
    }
}

/// Everything an atomic commit on the driven CRTC names, read once at open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KmsControls {
    crtc: CrtcControl,
    connector: ConnectorControl,
    /// The connectors the saved state routed to the CRTC, the driven one
    /// among them or not. The modeset detaches the others and the restore
    /// routes them back.
    routed: [ConnectorControl; MAX_ROUTED_CONNECTORS],
    routed_len: usize,
    primary: PlaneControl,
    /// The cursor plane the pointer is shown on, when the backend drives
    /// one. Every commit that names the whole state names it.
    cursor: Option<CursorControl>,
    /// The overlay planes on the CRTC or on none, which every modeset turns
    /// off: nothing is placed on them yet.
    overlays: [OverlayControl; MAX_CRTC_PLANES],
    overlays_len: usize,
}

impl KmsControls {
    fn routed(&self) -> &[ConnectorControl] {
        self.routed.get(..self.routed_len).unwrap_or_default()
    }

    fn overlays(&self) -> &[OverlayControl] {
        self.overlays.get(..self.overlays_len).unwrap_or_default()
    }

    /// Try each cleared linear RGB plane between the primary and the
    /// cursor. The primary stays lit. Only the back buffer and a cursor
    /// image are named, and only in test commits.
    fn probe_overlay(
        &self,
        planes: &Planes,
        (width, height): (u32, u32),
        back: u32,
        cursor: CursorState,
        mut test: impl FnMut(sys::AtomicRequest) -> Result<(), sys::DrmFailure>,
    ) -> OverlayProbe {
        let shape = |id| planes.shapes().iter().find(|shape| shape.id == id);
        let Some((_, primary_top)) = shape(self.primary.id).and_then(|p| p.zpos) else {
            return OverlayProbe::None;
        };
        let Some((cursor_bottom, _)) = self.cursor.and_then(|c| shape(c.plane.id)?.zpos) else {
            return OverlayProbe::None;
        };
        let (Ok(bar), Ok(top)) = (
            u32::try_from(crate::bar::BAR_HEIGHT),
            i32::try_from(crate::bar::BAR_HEIGHT),
        ) else {
            return OverlayProbe::None;
        };
        let Some(rows) = height.checked_sub(bar).filter(|rows| *rows > 0) else {
            return OverlayProbe::None;
        };
        let mut result = OverlayProbe::None;
        for cleared in self.overlays() {
            let Some(overlay) = shape(cleared.id) else {
                continue;
            };
            let (ModifierPairs::Known(formats), Some((low, high))) =
                (overlay.modifier_pairs, overlay.zpos)
            else {
                continue;
            };
            let z = low.max(primary_top.saturating_add(1));
            if !formats.linear_xrgb
                || z > high
                || z >= cursor_bottom
                || (overlay.writable_zpos.is_none() && low != high)
            {
                continue;
            }
            let Ok(control) = PlaneControl::from_shape(overlay) else {
                continue;
            };
            let build = || {
                let mut request = sys::AtomicRequest::new();
                control.place(
                    &mut request,
                    self.crtc.id,
                    back,
                    (0, 0, width, rows),
                    (0, top, width, rows),
                )?;
                if let Some(property) = overlay.writable_zpos {
                    request.set(overlay.id, property, z)?;
                }
                self.cursor(&mut request, cursor)?;
                Ok(request)
            };
            match build().and_then(&mut test) {
                Ok(()) => return OverlayProbe::Accepted(overlay.id, z),
                Err(failure) => result = OverlayProbe::Refused(overlay.id, failure),
            }
        }
        result
    }

    /// The whole lit state: `mode_blob` on the CRTC, the driven connector
    /// routed to it and every other one the saved state routed there
    /// detached, `fb_id` filling the primary plane at `width` by `height`,
    /// `cursor` on the cursor plane, and every overlay off.
    fn lit(
        &self,
        request: &mut sys::AtomicRequest,
        mode_blob: u32,
        (width, height): (u32, u32),
        fb_id: u32,
        cursor: CursorState,
    ) -> Result<(), sys::DrmFailure> {
        let crtc = self.crtc.id;
        request.set(crtc, self.crtc.mode_id, u64::from(mode_blob))?;
        request.set(crtc, self.crtc.active, 1)?;
        request.set(self.connector.id, self.connector.crtc_id, u64::from(crtc))?;
        for other in self.routed() {
            if other.id != self.connector.id {
                request.set(other.id, other.crtc_id, 0)?;
            }
        }
        self.primary.place(
            request,
            crtc,
            fb_id,
            (0, 0, width, height),
            (0, 0, width, height),
        )?;
        self.cursor(request, cursor)?;
        for overlay in self.overlays() {
            request.set(overlay.id, overlay.fb_id, 0)?;
            request.set(overlay.id, overlay.crtc_id, 0)?;
        }
        Ok(())
    }

    /// One frame: `fb_id` on the primary plane when there is a new one, and
    /// `cursor` on the cursor plane when it changes; nothing else. A cursor
    /// change alone names no primary framebuffer, so a driver that uploads
    /// on every `FB_ID` (virtio-gpu) uploads nothing for it; the cursor
    /// plane brings its CRTC into the commit, and with it the event.
    fn flip(
        &self,
        request: &mut sys::AtomicRequest,
        fb_id: Option<u32>,
        cursor: Option<CursorState>,
    ) -> Result<(), sys::DrmFailure> {
        if let Some(fb_id) = fb_id {
            request.set(self.primary.id, self.primary.fb_id, u64::from(fb_id))?;
        }
        match cursor {
            Some(cursor) => self.cursor(request, cursor),
            None => Ok(()),
        }
    }

    /// `cursor` on the cursor plane: its image unscaled at its corner, with
    /// the hotspot where the plane has one; or the plane on nothing. A
    /// backend without a cursor plane names nothing, and shows nothing.
    fn cursor(
        &self,
        request: &mut sys::AtomicRequest,
        cursor: CursorState,
    ) -> Result<(), sys::DrmFailure> {
        let Some(control) = self.cursor else {
            return match cursor {
                CursorState::Hidden => Ok(()),
                CursorState::Shown { .. } => Err(sys::DrmFailure::Missing {
                    property: "CURSOR_PLANE",
                }),
            };
        };
        let CursorState::Shown {
            fb_id,
            x,
            y,
            width,
            height,
            hot_x,
            hot_y,
        } = cursor
        else {
            return control.plane.clear(request);
        };
        control.plane.place(
            request,
            self.crtc.id,
            fb_id,
            (0, 0, width, height),
            (x, y, width, height),
        )?;
        if let Some((hotspot_x, hotspot_y)) = control.hotspot {
            let signed = |at: i32| i64::from(at).cast_unsigned();
            request.set(control.plane.id, hotspot_x, signed(hot_x))?;
            request.set(control.plane.id, hotspot_y, signed(hot_y))?;
        }
        Ok(())
    }

    /// The CRTC off: no mode, not active, no connector, no primary
    /// framebuffer and nothing on the cursor plane, so the sink loses its
    /// signal.
    fn dark(&self, request: &mut sys::AtomicRequest) -> Result<(), sys::DrmFailure> {
        request.set(self.crtc.id, self.crtc.active, 0)?;
        request.set(self.crtc.id, self.crtc.mode_id, 0)?;
        request.set(self.connector.id, self.connector.crtc_id, 0)?;
        self.primary.clear(request)?;
        self.cursor(request, CursorState::Hidden)
    }

    /// Put back what `saved` read, with `saved_blob` holding its mode, or
    /// turn the CRTC off when there is no blob, because the saved state is
    /// not one a commit can replay (`is_restorable`). Either way the cursor
    /// plane is cleared, so the restored picture carries no image this
    /// process put there.
    fn restore(
        &self,
        request: &mut sys::AtomicRequest,
        saved: &sys::DrmModeCrtc,
        saved_blob: Option<u32>,
    ) -> Result<(), sys::DrmFailure> {
        let crtc = self.crtc.id;
        let Some(blob) = saved_blob else {
            // Off, with every connector the saved state routed detached and
            // every overlay off, which a CRTC switched off may not keep.
            self.dark(request)?;
            for other in self.routed() {
                if other.id != self.connector.id {
                    request.set(other.id, other.crtc_id, 0)?;
                }
            }
            for overlay in self.overlays() {
                request.set(overlay.id, overlay.fb_id, 0)?;
                request.set(overlay.id, overlay.crtc_id, 0)?;
            }
            return Ok(());
        };
        request.set(crtc, self.crtc.mode_id, u64::from(blob))?;
        request.set(crtc, self.crtc.active, 1)?;
        if !self
            .routed()
            .iter()
            .any(|routed| routed.id == self.connector.id)
        {
            request.set(self.connector.id, self.connector.crtc_id, 0)?;
        }
        for routed in self.routed() {
            request.set(routed.id, routed.crtc_id, u64::from(crtc))?;
        }
        let width = u32::from(saved.mode.hdisplay);
        let height = u32::from(saved.mode.vdisplay);
        self.primary.place(
            request,
            crtc,
            saved.fb_id,
            (saved.x, saved.y, width, height),
            (0, 0, width, height),
        )?;
        self.cursor(request, CursorState::Hidden)
    }
}

/// Is this CRTC actually showing what was asked for?
///
/// Split out of `CardCrtc::set` so the three refusals are testable against
/// recorded CRTC states rather than against a card. Each is a different failure with a
/// different cause, which is why they are three checks and not one equality:
/// a dark CRTC means the modeset did not take, a different framebuffer means
/// the driver kept the old picture and answered success anyway, and a
/// different size means the kernel validated the request into some other mode.
fn crtc_shows(
    live: &sys::DrmModeCrtc,
    crtc_id: u32,
    fb_id: u32,
    wanted: &sys::DrmModeInfo,
) -> Result<(), String> {
    if live.mode_valid == 0 {
        return Err(format!(
            "CRTC {crtc_id} reports no valid mode after the modeset was accepted"
        ));
    }
    if live.fb_id != fb_id {
        return Err(format!(
            "CRTC {crtc_id} is scanning out framebuffer {} rather than the {fb_id} just set",
            live.fb_id
        ));
    }
    if live.mode.hdisplay != wanted.hdisplay || live.mode.vdisplay != wanted.vdisplay {
        return Err(format!(
            "CRTC {crtc_id} settled on {}x{} rather than the {}x{} asked for",
            live.mode.hdisplay, live.mode.vdisplay, wanted.hdisplay, wanted.vdisplay
        ));
    }
    Ok(())
}

/// Does a driver's reported size actually cover the scanout it is for?
///
/// The kernel picks the PITCH, so the size that matters is `pitch * height`,
/// not `width * 4 * height` — which is what a caller would have assumed and
/// what would be too small on any driver that pads a scanline. Two separate
/// failures are named apart because they are different bugs: a pitch too narrow
/// for the width means the driver and this code disagree about the format,
/// while a size below `pitch * height` means the buffer is short of its own
/// stride. Either one, trusted, is a write past the end of the mapping.
fn buffer_covers_scanout(pitch: u32, width: u32, height: u32, size: u64) -> Result<(), String> {
    let row = u64::from(width).saturating_mul(4);
    if u64::from(pitch) < row {
        return Err(format!(
            "dumb buffer: the driver reported pitch {pitch} for a {width}-pixel row, which \
             needs {row} bytes at four bytes per pixel"
        ));
    }
    // `u32 * u32` always fits a `u64`, so this is exact at every input and the
    // saturation is unreachable. Said rather than guarded: an earlier revision
    // used `checked_mul` and returned an "overflows" error, which no test could
    // reach and which therefore claimed a check that was not one.
    let needed = u64::from(pitch).saturating_mul(u64::from(height));
    if size < needed {
        return Err(format!(
            "dumb buffer: the driver reported {size} bytes for {width}x{height} at pitch \
             {pitch}, which needs {needed}"
        ));
    }
    Ok(())
}

/// Can this saved state be replayed, or must the restore switch the CRTC
/// off?
///
/// Split out so the shapes a replay cannot express are testable against
/// recorded CRTC states rather than against a card, for the reason
/// `crtc_shows` is split out. All three have to hold at once: a mode to set,
/// a framebuffer to put on the primary plane, and at least one connector to
/// send it to. The gap is reachable: `drm_mode_getcrtc` fills `mode_valid`
/// from `crtc->state->enable` and `fb_id` from the primary plane
/// INDEPENDENTLY (`drm_crtc.c:577`, `:562`), so an enabled CRTC with no
/// primary framebuffer reads back as `mode_valid = 1, fb_id = 0`, and a mode
/// with no connector is one the atomic check refuses as an enabled CRTC
/// with none. Switching off is a worse restore than the real one and a
/// better one than a commit sent and silently failed.
fn is_restorable(saved: &sys::DrmModeCrtc, connectors: &[ConnectorControl]) -> bool {
    saved.mode_valid != 0 && saved.fb_id != 0 && !connectors.is_empty()
}

/// Which connectors the kernel is currently routing to `crtc_id`.
///
/// The long way round, because there is no short one: no ioctl reports a
/// CRTC's connector set. What exists is the reverse mapping — each connector
/// names the encoder it is bound to, and each encoder names its CRTC — so this
/// walks every connector and keeps the ones that lead back here.
///
/// Read UNDER mastership and immediately before the modeset, which is the only
/// time the answer is the one that will need restoring. Individual failures
/// are skipped rather than propagated, for `select_scanout`'s reason: a
/// connector can vanish between being listed and being read, and one that did
/// is one this CRTC is certainly not scanning out.
fn connectors_on_crtc(card: &File, crtc_id: u32) -> Result<Vec<u32>, String> {
    let listed = sys::drm_resources(card)?;
    let mut routed = Vec::with_capacity(listed.connectors.len());
    for id in &listed.connectors {
        let Ok(connector) = sys::drm_connector(card, *id) else {
            continue;
        };
        if connector.encoder_id == 0 {
            continue;
        }
        let Ok(encoder) = sys::drm_encoder(card, connector.encoder_id) else {
            continue;
        };
        if encoder.crtc_id == crtc_id {
            routed.push(connector.id);
        }
    }
    Ok(routed)
}

/// Open a card node and immediately give back the authority opening it took.
///
/// Read-write because a DRM node is: the mode-setting requests are writes to
/// the device, and opening read-only would defer the failure to the modeset
/// rather than report it at the door.
///
/// `drm_master_open` makes the first opener of a primary node the DRM master
/// whenever `dev->master` is NULL, and fbcon — an in-kernel client — never
/// sets it. So the plain `open` IS an acquisition, one nobody asked for.
/// Giving it back here keeps the one place this module TAKES mastership the
/// explicit `SET_MASTER` in `open_kms`, two syscalls later; re-taking it is
/// permitted to a non-root opener because its descriptor was master at open.
fn open_card(path: &Path) -> Result<File, String> {
    let card = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("open DRM device {}: {error}", path.display()))?;
    sys::drm_drop_master(&card)
        .map_err(|error| format!("release DRM mastership on {}: {error}", path.display()))?;
    Ok(card)
}

/// Ask a card what it is and what it can scan out.
/// Every failure after the first question carries the driver's answer to it.
/// "no connector can be scanned out" and "no connector can be scanned out ON
/// `virtio_gpu`" are different reports, and the second is the one that says
/// whether the right node was even opened — a render node answers its name
/// happily and then refuses every modeset request with `EACCES`, which is the
/// most likely way this is pointed at the wrong file.
fn discover(card: &File, most: usize) -> Result<Discovery, String> {
    let driver = sys::drm_driver_name(card)?;
    let resources =
        sys::drm_resources(card).map_err(|error| format!("{error} (driver {driver})"))?;
    let scanout = select_scanout(card, &resources, most)
        .map_err(|error| format!("{error} (driver {driver})"))?;
    let crtc_index = resources
        .crtcs
        .iter()
        .position(|crtc| *crtc == scanout.crtc_id);
    let planes = discover_planes(card, crtc_index);
    Ok(Discovery {
        driver,
        scanout,
        planes,
    })
}

/// Pick the connector to drive.
///
/// One pass, keeping the best candidate rather than the first: a card with a
/// disconnected HDMI listed before a connected Virtual would otherwise be
/// driven by whichever the kernel happened to enumerate first. Ties go to the
/// earlier connector, which is the only stable answer available — connector
/// order is the kernel's, and nothing here should invent a preference between
/// two equally connected sinks.
fn select_scanout(
    card: &File,
    resources: &sys::DrmResources,
    most: usize,
) -> Result<Scanout, String> {
    if resources.crtcs.is_empty() {
        return Err(
            "the DRM device reports no CRTCs, so it has nothing that could scan a frame out"
                .to_string(),
        );
    }
    let mut best: Option<(Confidence, Scanout, sys::DrmModeInfo)> = None;
    let mut disconnected = 0usize;
    let mut without_modes = 0usize;
    let mut without_crtc = 0usize;
    let mut unrecognised: Vec<u32> = Vec::new();
    let mut vanished = 0usize;

    for connector_id in &resources.connectors {
        // An id from GETRESOURCES is not durable: the two ioctls are not one
        // atomic view, so a connector can be unplugged, or not yet fully
        // registered, between them, and `drm_connector_lookup` then answers
        // ENOENT. Tallied and skipped rather than propagated -- an earlier
        // revision used `?` here, so one connector vanishing mid-scan failed
        // the whole boot even when a second was sitting there driveable.
        let Ok(connector) = sys::drm_connector(card, *connector_id) else {
            vanished += 1;
            continue;
        };
        let confidence = match connector.connection {
            sys::DRM_MODE_CONNECTED => Confidence::Connected,
            sys::DRM_MODE_UNKNOWNCONNECTION => Confidence::Unknown,
            sys::DRM_MODE_DISCONNECTED => {
                disconnected += 1;
                continue;
            }
            // Not one of the three the kernel defines. Counted apart from the
            // disconnected ones rather than folded in with them: it means this
            // build's idea of `enum drm_connector_status` and the running
            // kernel's have diverged, which is a different problem from a dark
            // screen and would be invisible inside that tally.
            other => {
                unrecognised.push(other);
                continue;
            }
        };
        let Some((mode, preferred)) = fitting_mode(&connector.modes, most) else {
            without_modes += 1;
            continue;
        };
        let Some((encoder_id, crtc_id)) = crtc_for(card, &connector, resources) else {
            without_crtc += 1;
            continue;
        };
        let candidate = Scanout {
            connector_id: connector.id,
            connector_type: connector.connector_type,
            connector_type_id: connector.connector_type_id,
            connection: connector.connection,
            encoder_id,
            crtc_id,
            mode,
            mm_width: connector.mm_width,
            mm_height: connector.mm_height,
        };
        if best.as_ref().is_none_or(|(seen, ..)| confidence > *seen) {
            best = Some((confidence, candidate, preferred));
        }
    }

    // Said of the screen that is lit alone.
    if let Some((_, scanout, preferred)) = &best {
        let bytes = mode_bytes(preferred);
        if bytes > most {
            eprintln!(
                "td-compositor: a picture of mode {} takes {bytes} bytes and this machine's memory \
                 allows {most}: showing {}, {}",
                preferred.name(),
                scanout.mode.name(),
                why_shown(&scanout.mode, most)
            );
        }
    }
    best.map(|(_, scanout, _)| scanout).ok_or_else(|| {
        format!(
            "no connector on this DRM device can be scanned out: {} connector(s) examined, \
             {disconnected} disconnected, {without_modes} with no mode, {without_crtc} with no \
             reachable CRTC, {vanished} that disappeared between being listed and being \
             read, and status values this build does not know: {unrecognised:?}",
            resources.connectors.len()
        )
    })
}

/// The mode to ask for: the one the driver marked preferred, else the first.
///
/// The fallback is not arbitrary. The kernel returns a connector's modes
/// already sorted best-first, so `first` is its own recommendation for a
/// connector that marked nothing — which is what a virtual sink does when the
/// host window has never been resized.
fn preferred_mode(modes: &[sys::DrmModeInfo]) -> Option<sys::DrmModeInfo> {
    modes
        .iter()
        .find(|mode| mode.is_preferred())
        .or_else(|| modes.first())
        .copied()
}

fn mode_bytes(mode: &sys::DrmModeInfo) -> usize {
    usize::from(mode.hdisplay)
        .saturating_mul(usize::from(mode.vdisplay))
        .saturating_mul(4)
}

/// The mode to light, and the preferred one: the same, or where a picture of
/// that takes more than `most` bytes the largest mode that does not, the
/// earliest of its size, a smaller picture rather than no desktop. Where
/// every mode takes more the preferred one is lit all the same: memory runs
/// short later, if at all, and `validate_geometry` bounds what td can draw.
fn fitting_mode(
    modes: &[sys::DrmModeInfo],
    most: usize,
) -> Option<(sys::DrmModeInfo, sys::DrmModeInfo)> {
    let preferred = preferred_mode(modes)?;
    if mode_bytes(&preferred) <= most {
        return Some((preferred, preferred));
    }
    let smaller = modes
        .iter()
        .rev()
        .filter(|mode| (1..=most).contains(&mode_bytes(mode)))
        .max_by_key(|mode| mode_bytes(mode))
        .copied();
    Some((smaller.unwrap_or(preferred), preferred))
}

/// Why `mode` is lit where the preferred one takes more than `most` bytes.
fn why_shown(mode: &sys::DrmModeInfo, most: usize) -> &'static str {
    if mode_bytes(mode) > most {
        "as the screen has no smaller one"
    } else {
        "the largest that fits"
    }
}

/// The encoder and CRTC that can drive this connector, if any can.
///
/// The connector's CURRENT encoder and its current CRTC are tried first, and
/// that ordering is the whole of how this stays polite to what is already on
/// screen: on a td image `fbcon` has already lit this connector through some
/// CRTC, and choosing the same one means the backend that follows reuses that
/// configuration instead of moving the picture to a different pipe.
fn crtc_for(
    card: &File,
    connector: &sys::DrmConnector,
    resources: &sys::DrmResources,
) -> Option<(u32, u32)> {
    // An encoder id races the same way a connector id does, so an unreadable
    // one means "not this encoder" rather than "give up on this connector".
    // The answer is an Option and not a Result for that reason: there is no
    // error here that is not simply the absence of a reachable CRTC.
    if connector.encoder_id != 0 {
        if let Ok(encoder) = sys::drm_encoder(card, connector.encoder_id) {
            if encoder.crtc_id != 0 && resources.crtcs.contains(&encoder.crtc_id) {
                return Some((encoder.id, encoder.crtc_id));
            }
            if let Some(crtc) = first_possible_crtc(&encoder, resources) {
                return Some((encoder.id, crtc));
            }
        }
    }
    for encoder_id in &connector.encoders {
        // The connector's current encoder is tried above and may appear in this
        // list too; re-reading it is one ioctl and keeps the fallback a plain
        // walk of what the connector says can drive it.
        let Ok(encoder) = sys::drm_encoder(card, *encoder_id) else {
            continue;
        };
        if let Some(crtc) = first_possible_crtc(&encoder, resources) {
            return Some((encoder.id, crtc));
        }
    }
    None
}

/// The first CRTC this encoder can reach.
///
/// `possible_crtcs` is a bitmask over INDEXES INTO the resources' CRTC list,
/// not over CRTC ids. Reading it as ids is the classic way to modeset onto a
/// pipe the encoder cannot drive, and it is silent: ids are small integers
/// too, so the wrong answer is a plausible one.
fn first_possible_crtc(encoder: &sys::DrmEncoder, resources: &sys::DrmResources) -> Option<u32> {
    resources
        .crtcs
        .iter()
        .enumerate()
        .find_map(|(index, crtc)| {
            let bit = u32::try_from(index).ok()?;
            // A card may list more CRTCs than the mask has bits. Those are not
            // addressable through this encoder by construction, and shifting
            // by 32 is undefined rather than merely false.
            if bit >= u32::BITS {
                return None;
            }
            (encoder.possible_crtcs & (1u32 << bit) != 0).then_some(*crtc)
        })
}

/// The card, shared by the CRTC the backend drives and every buffer it
/// registers.
///
/// Owned rather than borrowed: `Runtime` holds its output for the
/// compositor's life, so nothing it holds can borrow a descriptor from a
/// caller's stack frame.
/// `Arc` rather than `Rc` because the runtime crosses threads behind its lock.
type Card = Arc<File>;

/// The one format the backend registers its buffers in: `drm_add_fb` names
/// XRGB8888 and nothing else.
const KMS_FORMATS: [Fourcc; 1] = [DRM_FORMAT_XRGB8888];

enum Release {
    Dumb,
    Gem,
}

/// One GEM handle and, once registered, its framebuffer id,
/// released framebuffer first and handle second.
///
/// One guard rather than two because the two ids are only ever released as a
/// pair, and a framebuffer registered on a handle that was already destroyed
/// is the order worth never writing.
struct Registration {
    card: Card,
    handle: u32,
    release: Release,
    /// Zero until `ADDFB2` answers. Zero is never a registered id --
    /// `drm_add_fb` refuses one -- so it doubles as "not registered yet".
    fb_id: u32,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if self.fb_id != 0 {
            let _ = sys::drm_rm_fb(&*self.card, self.fb_id);
        }
        match self.release {
            Release::Dumb => {
                let _ = sys::drm_destroy_dumb(&*self.card, self.handle);
            }
            Release::Gem => sys::drm_gem_close(&*self.card, self.handle),
        }
    }
}

impl Registration {
    fn register(
        &mut self,
        format: sys::FbFormat,
        width: u32,
        height: u32,
        pitch: u32,
    ) -> Result<(), String> {
        self.fb_id = sys::drm_add_fb(&*self.card, format, (width, height), pitch, self.handle)?;
        Ok(())
    }
}

/// An owned dumb or amdgpu object, its mapping,
/// and any framebuffer registration, XRGB for a frame and ARGB for a cursor
/// image.
///
/// Released in the reverse of acquisition, by field order: `region` is
/// declared first, so it unmaps before the registration unregisters and
/// frees. There is deliberately no `Drop` of this type's own, because a
/// type's destructor runs BEFORE its fields drop and would invert that. The
/// kernel tolerates either order -- a GEM mapping holds its own reference --
/// so this is hygiene rather than a requirement.
pub struct ScanoutBuffer {
    region: sys::MappedRegion,
    registration: Registration,
}

impl ScanoutBuffer {
    /// Allocate, map and register one buffer in `format`, answering the
    /// kernel's pitch beside it.
    ///
    /// The registration guard exists before anything after the allocation
    /// can fail, so every `?` below releases what was taken: the locals drop
    /// in reverse, the mapping first, and a refused registration drops the
    /// mapped buffer, which releases it.
    fn allocate(
        card: &Card,
        format: sys::FbFormat,
        width: u32,
        height: u32,
    ) -> Result<(ScanoutBuffer, u32), String> {
        let buffer = sys::drm_create_dumb(&**card, width, height)?;
        let mut registration = Registration {
            card: Arc::clone(card),
            handle: buffer.handle,
            release: Release::Dumb,
            fb_id: 0,
        };
        buffer_covers_scanout(buffer.pitch, width, height, buffer.size)?;
        let region = sys::drm_map_dumb(&**card, &buffer)?;
        let pitch = buffer.pitch;
        registration.register(format, width, height, pitch)?;
        Ok((
            ScanoutBuffer {
                region,
                registration,
            },
            pitch,
        ))
    }
}

/// A framebuffer ID held for the lifetime of the registration.
pub trait Registered {
    fn fb_id(&self) -> u32;
}

impl Registered for Registration {
    fn fb_id(&self) -> u32 {
        self.fb_id
    }
}

/// Private display storage. Only the live renderer uses the staging
/// object's submission methods, always with a distinct output object.
pub trait ScanoutMemory: Registered {
    fn card(&self) -> Option<&Card> {
        None
    }
    fn bytes_mut(&mut self) -> &mut [u8];
    fn completed_bytes(&self) -> &[u8];
    fn submit_to(
        &self,
        ctx: u32,
        output: &Self,
        bytes: u32,
        sources: [u32; 4],
    ) -> Result<u64, td_gpu::frames::Failure>;
    fn poll_job(&self, ctx: u32, job: ComputeJob) -> td_gpu::frames::Poll;
}

impl ScanoutMemory for ScanoutBuffer {
    fn card(&self) -> Option<&Card> {
        Some(&self.registration.card)
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        self.region.bytes_mut()
    }

    fn completed_bytes(&self) -> &[u8] {
        self.region.bytes()
    }

    fn submit_to(
        &self,
        ctx: u32,
        output: &Self,
        bytes: u32,
        sources: [u32; 4],
    ) -> Result<u64, td_gpu::frames::Failure> {
        use td_gpu::frames::Failure;
        let input = &self.registration;
        let card = &*input.card;
        if sys::drm_amdgpu_ctx(card, sys::AmdgpuCtx::Query2(ctx)) != Ok(0) {
            return Err(Failure::Uncertain);
        }
        sys::drm_compute_submit(
            card,
            ctx,
            input.handle,
            output.registration.handle,
            bytes,
            sources,
        )
        .map_err(|_| Failure::Uncertain)
    }

    fn poll_job(&self, ctx: u32, job: ComputeJob) -> td_gpu::frames::Poll {
        use td_gpu::frames::Poll;
        let card = &*self.registration.card;
        let done = sys::drm_compute_done(card, ctx, job.fence());
        if sys::drm_amdgpu_ctx(card, sys::AmdgpuCtx::Query2(ctx)) != Ok(0) {
            return Poll::Failed;
        }
        match done {
            Ok(false) => Poll::Busy,
            Ok(true) => Poll::Signalled,
            Err(_) => Poll::Failed,
        }
    }
}

impl Registered for ScanoutBuffer {
    fn fb_id(&self) -> u32 {
        self.registration.fb_id
    }
}

/// A separate pair of linear XRGB framebuffers. Keep both registrations
/// alive together for every test and for as long as either ID is in use.
struct ComputePair<M> {
    first: M,
    second: M,
}

impl<M: Registered> ComputePair<M> {
    fn fb_id(&self, slot: td_gpu::frames::Slot) -> u32 {
        match slot {
            td_gpu::frames::Slot::First => self.first.fb_id(),
            td_gpu::frames::Slot::Second => self.second.fb_id(),
        }
    }

    fn register(
        mut allocate: impl FnMut() -> Result<M, String>,
        mut test: impl FnMut(u32) -> Result<(), sys::DrmFailure>,
    ) -> Result<Self, String> {
        let pair = Self {
            first: allocate()?,
            second: allocate()?,
        };
        if pair.first.fb_id() == pair.second.fb_id()
            || pair.first.fb_id() == 0
            || pair.second.fb_id() == 0
        {
            return Err(refused(
                "register compute pair",
                sys::DrmFailure::Refused {
                    operation: "COMPUTE_LAYOUT",
                },
            ));
        }
        for fb in [pair.first.fb_id(), pair.second.fb_id()] {
            test(fb).map_err(|error| refused("test compute primary", error))?;
        }
        Ok(pair)
    }
}

/// What the cursor plane shows, or is asked to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorState {
    Hidden,
    /// Framebuffer `fb_id`, `width` by `height`, with its corner at `x`,
    /// `y` on the CRTC and the pointer on its pixel `hot_x`, `hot_y`.
    Shown {
        fb_id: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
    },
}

impl CursorState {
    fn fb_id(self) -> Option<u32> {
        match self {
            CursorState::Hidden => None,
            CursorState::Shown { fb_id, .. } => Some(fb_id),
        }
    }
}

/// What a swap chain asks of the CRTC it drives, for `ScanoutMemory`'s
/// reason. Each is one atomic commit.
pub trait ScanoutCrtc {
    fn poll_reset(&mut self, recovering: bool) -> Result<ResetState, sys::DrmFailure>;
    /// Queue `fb_id` on the primary plane, when there is one, and `cursor`
    /// on the cursor plane when it changes, tagged `cookie`.
    fn flip(
        &mut self,
        fb_id: Option<u32>,
        cursor: Option<CursorState>,
        cookie: u64,
    ) -> Result<(), sys::DrmFailure>;
    /// Put `fb_id` on the CRTC now, by modeset, with `cursor` on its cursor
    /// plane, and confirm it took.
    fn set(&mut self, fb_id: u32, cursor: CursorState) -> Result<(), String>;
    /// Turn the CRTC off: no mode, no framebuffer, no connector, nothing on
    /// its cursor plane, so the sink loses its signal and sleeps. `set`
    /// lights it again.
    fn off(&mut self) -> Result<(), String>;
    /// Ask whether the cursor plane would take `cursor`, applying nothing.
    fn test_cursor(&mut self, cursor: CursorState) -> Result<(), sys::DrmFailure>;
}

/// The CRTC the backend drives, mastership over it, and the state to put back.
///
/// Its `Drop` restores the saved state and then gives mastership back, in that
/// order because the restore is an atomic commit, which the kernel flags
/// `DRM_MASTER` (`drm_ioctl.c:714`). It is declared FIRST in
/// `SwapChain`, so it runs before any buffer is unregistered -- unregistering
/// a framebuffer the CRTC still scans out blanks the CRTC, which the restore
/// would then have to light again.
///
/// It runs when a start fails once the CRTC state is saved -- in `open_kms`,
/// or in `run_compositor` before the completion threads start -- and never
/// with a flip queued. A running compositor never drops its backend: the
/// completion threads hold the runtime until the process ends. At exit the
/// kernel releases mastership with the descriptors, and `drm_lastclose`
/// restores the fbdev client once the last one closes.
pub struct CardCrtc {
    card: Card,
    reset_context: Option<u32>,
    controls: KmsControls,
    mode: sys::DrmModeInfo,
    /// The mode as the blob every lit commit names.
    mode_blob: ModeBlob,
    /// The commit `Drop` makes, built at open from the state read then.
    restore: sys::AtomicRequest,
    /// The saved mode's blob, which `restore` names; none when the restore
    /// switches the CRTC off. Released after the restore, with `mode_blob`.
    _saved_blob: Option<ModeBlob>,
}

/// A mode blob this descriptor created, destroyed on drop. A commit that
/// named it holds its own reference, so destroying it never changes the
/// screen.
struct ModeBlob {
    card: Card,
    id: u32,
}

impl ModeBlob {
    fn create(card: &Card, mode: &sys::DrmModeInfo) -> Result<ModeBlob, sys::DrmFailure> {
        Ok(ModeBlob {
            card: Arc::clone(card),
            id: sys::drm_create_mode_blob(&**card, mode)?,
        })
    }
}

impl Drop for ModeBlob {
    fn drop(&mut self) {
        let _ = sys::drm_destroy_blob(&*self.card, self.id);
    }
}

/// A refused KMS request as the backend's error, naming what was asked.
/// The one place a `DrmFailure` becomes a string.
fn refused(what: &str, failure: sys::DrmFailure) -> String {
    format!("{what}: {failure}")
}

impl CardCrtc {
    fn test(&mut self, request: sys::AtomicRequest) -> Result<(), sys::DrmFailure> {
        self.commit(request, sys::AtomicMode::Test)
    }

    fn commit(
        &mut self,
        mut request: sys::AtomicRequest,
        mode: sys::AtomicMode,
    ) -> Result<(), sys::DrmFailure> {
        sys::drm_atomic_commit(&*self.card, &mut request, mode)
    }
}

// The context number is local to the DRM file. Command 0x42 has other
// meanings on other drivers, so use only this descriptor's VERSION.
fn reset_context(
    driver: &str,
    mut issue: impl FnMut(sys::AmdgpuCtx) -> Result<u32, sys::DrmFailure>,
) -> Result<Option<u32>, sys::DrmFailure> {
    if driver != "amdgpu" {
        return Ok(None);
    }
    let id = issue(sys::AmdgpuCtx::Allocate)?;
    // A reset already under way at allocation predates the new counter.
    if reset_state(id, true, issue)? == ResetState::InProgress {
        return Err(sys::DrmFailure::Refused {
            operation: "amdgpu reset during startup",
        });
    }
    Ok(Some(id))
}

fn reset_state(
    id: u32,
    recovering: bool,
    mut issue: impl FnMut(sys::AmdgpuCtx) -> Result<u32, sys::DrmFailure>,
) -> Result<ResetState, sys::DrmFailure> {
    // QUERY consumes the reset edge. QUERY2's reset bit stays set for
    // life, but its in-progress bit tells us when to repaint.
    const RESET_IN_PROGRESS: u32 = 1 << 5;
    let changed = issue(sys::AmdgpuCtx::Query(id))? != 0;
    if issue(sys::AmdgpuCtx::Query2(id))? & RESET_IN_PROGRESS != 0 {
        Ok(ResetState::InProgress)
    } else if changed || recovering {
        Ok(ResetState::Repaint)
    } else {
        Ok(ResetState::Clear)
    }
}

impl ScanoutCrtc for CardCrtc {
    fn poll_reset(&mut self, recovering: bool) -> Result<ResetState, sys::DrmFailure> {
        match self.reset_context {
            Some(id) => reset_state(id, recovering, |op| sys::drm_amdgpu_ctx(&*self.card, op)),
            None => Ok(ResetState::Clear),
        }
    }

    fn flip(
        &mut self,
        fb_id: Option<u32>,
        cursor: Option<CursorState>,
        cookie: u64,
    ) -> Result<(), sys::DrmFailure> {
        let mut request = sys::AtomicRequest::new();
        self.controls.flip(&mut request, fb_id, cursor)?;
        self.commit(request, sys::AtomicMode::Flip { user_data: cookie })
    }

    /// Read back: a modeset answering success says the commit was accepted,
    /// not that this framebuffer is the one the CRTC is committed to. The
    /// kernel may validate the request into another mode, and a driver that
    /// kept the previous framebuffer would still answer success.
    fn set(&mut self, fb_id: u32, cursor: CursorState) -> Result<(), String> {
        let size = (u32::from(self.mode.hdisplay), u32::from(self.mode.vdisplay));
        let mut request = sys::AtomicRequest::new();
        self.controls
            .lit(&mut request, self.mode_blob.id, size, fb_id, cursor)
            .and_then(|()| self.commit(request, sys::AtomicMode::Modeset))
            .map_err(|failure| refused("modeset", failure))?;
        let live = sys::drm_get_crtc(&*self.card, self.controls.crtc.id)?;
        crtc_shows(&live, self.controls.crtc.id, fb_id, &self.mode)
    }

    fn off(&mut self) -> Result<(), String> {
        let mut request = sys::AtomicRequest::new();
        self.controls
            .dark(&mut request)
            .and_then(|()| self.commit(request, sys::AtomicMode::Modeset))
            .map_err(|failure| refused("turn the CRTC off", failure))
    }

    fn test_cursor(&mut self, cursor: CursorState) -> Result<(), sys::DrmFailure> {
        let mut request = sys::AtomicRequest::new();
        self.controls.cursor(&mut request, cursor)?;
        self.test(request)
    }
}

impl Drop for CardCrtc {
    fn drop(&mut self) {
        // Reported rather than swallowed: a failed restore leaves a screen in a
        // state nothing intended. On stderr, because stdout carries the boot
        // markers the image's check reads whole-line. The restore clears the
        // cursor plane in the same commit, so the restored picture carries no
        // image this process put there.
        if let Err(failure) =
            sys::drm_atomic_commit(&*self.card, &mut self.restore, sys::AtomicMode::Modeset)
        {
            let _ = writeln!(
                std::io::stderr(),
                "td-compositor: restoring CRTC {} failed: {failure}",
                self.controls.crtc.id
            );
        }
        let _ = sys::drm_drop_master(&*self.card);
    }
}

/// One of the chain's two buffers and what it is known to hold.
struct Slot<M> {
    memory: M,
    /// A copy of `memory`'s first `stride * height` bytes, kept so what a
    /// frame changes is found by comparing ordinary memory rather than by
    /// reading back through a scanout mapping, which is write-combined on
    /// real hardware and slow to read.
    shadow: Vec<u8>,
    /// Copy every row into this buffer next time, not only those that differ
    /// from `shadow`. Set when the shadow is not known to describe the
    /// memory, and by a caller's `Damage::Whole`.
    stale: bool,
    /// Every region presented since this buffer was last written: the frame
    /// differs from `shadow` only inside it. `None` when a present said
    /// nothing, so only a comparison can tell.
    owed: Option<DamageRegion>,
}

/// The cursor plane's two images at the plane's size, and what the plane is
/// asked to show and shows. A new image is written only into a buffer
/// neither on glass nor in flight.
struct CursorImages<M> {
    buffers: [M; 2],
    size: CursorPlaneSize,
    /// What the runtime last asked for, committed or not.
    staged: CursorState,
    /// What the plane shows: the state the last completed or blocking
    /// commit carried.
    glass: CursorState,
    /// A refusal not yet taken by `take_cursor_fault`.
    fault: Option<CursorFault>,
    /// The plane refused a change, so it takes no new image; one more
    /// clear is tried, and once that has been carried or refused nothing
    /// is asked of the plane again.
    abandoned: bool,
    clear_tried: bool,
}

fn cursor_probe<M: ScanoutMemory>(
    [first, _]: &[M; 2],
    size: CursorPlaneSize,
) -> Option<CursorState> {
    Some(CursorState::Shown {
        fb_id: first.fb_id(),
        x: 0,
        y: 0,
        width: u32::try_from(size.width).ok()?,
        height: u32::try_from(size.height).ok()?,
        hot_x: 0,
        hot_y: 0,
    })
}

/// What the cursor plane probe found, for the KMS marker: one
/// whitespace-free field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorReport {
    /// Discovery listed no cursor plane free for the driven CRTC.
    Absent,
    /// The planes, the plane's properties, its size or its two images
    /// could not be had, or the plane refused a test of an image.
    Unavailable(sys::DrmFailure),
    /// The plane is the pointer's, at this size as used: capped at
    /// `MAX_CURSOR_DIMENSION`.
    Plane(CursorPlaneSize),
}

impl std::fmt::Display for CursorReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CursorReport::Absent => f.write_str("none"),
            CursorReport::Unavailable(failure) => write!(f, "unavailable/{failure}"),
            CursorReport::Plane(size) => write!(f, "{}x{}", size.width, size.height),
        }
    }
}

/// One cursor-plane extent as the kernel states it, capped by the largest
/// cursor td draws. Zero is refused: no image fits it.
fn cursor_extent(answer: Result<u64, sys::DrmFailure>) -> Result<u32, CursorReport> {
    let value = answer.map_err(CursorReport::Unavailable)?;
    let cap = u64::try_from(crate::scene::MAX_CURSOR_DIMENSION).unwrap_or(u64::MAX);
    if value == 0 {
        return Err(CursorReport::Unavailable(sys::DrmFailure::Refused {
            operation: "CURSOR_SIZE_ZERO",
        }));
    }
    u32::try_from(value.min(cap)).map_err(|_| {
        CursorReport::Unavailable(sys::DrmFailure::Refused {
            operation: "CURSOR_SIZE",
        })
    })
}

/// The cursor plane discovery found for the driven CRTC, on it or on none,
/// and its properties. Planes it could not read leave that unknown, which
/// is not absence.
fn cursor_listed(planes: &Planes, crtc_id: u32) -> Result<CursorControl, CursorReport> {
    if let Some(failure) = planes.failure {
        return Err(CursorReport::Unavailable(failure));
    }
    let shape = select_plane(planes, PlaneKind::Cursor, crtc_id).ok_or(CursorReport::Absent)?;
    CursorControl::from_shape(&shape).map_err(CursorReport::Unavailable)
}

/// One cursor image buffer, registered as ARGB8888. amdgpu's display core
/// reads a cursor at a pitch of exactly `width * 4`, so a driver that pads
/// the row cannot be used.
fn cursor_buffer(card: &Card, width: u32, height: u32) -> Result<ScanoutBuffer, CursorReport> {
    let refused = |operation| CursorReport::Unavailable(sys::DrmFailure::Refused { operation });
    let (buffer, pitch) = ScanoutBuffer::allocate(card, sys::FbFormat::Argb8888, width, height)
        .map_err(|_| refused("CURSOR_BUFFER"))?;
    if Some(pitch) != width.checked_mul(4) {
        return Err(refused("CURSOR_PITCH"));
    }
    Ok(buffer)
}

/// The cursor plane's size as used and two images. Never fatal: without
/// them the pointer is drawn into the frame.
fn cursor_images(card: &Card) -> Result<([ScanoutBuffer; 2], CursorPlaneSize), CursorReport> {
    let width = cursor_extent(sys::drm_cursor_cap(&**card, sys::CursorCap::Width))?;
    let height = cursor_extent(sys::drm_cursor_cap(&**card, sys::CursorCap::Height))?;
    let first = cursor_buffer(card, width, height)?;
    let second = cursor_buffer(card, width, height)?;
    let size = CursorPlaneSize {
        width: usize::try_from(width).unwrap_or(0),
        height: usize::try_from(height).unwrap_or(0),
    };
    Ok(([first, second], size))
}

/// Write `image` into a plane-sized buffer: the image at the top left, and
/// every other pixel transparent. Premultiplied alpha is copied as it is;
/// an opaque image's padding byte becomes full alpha.
fn write_cursor(
    target: &mut [u8],
    size: CursorPlaneSize,
    image: &CursorImage<'_>,
) -> Result<(), CursorFault> {
    if image.width > size.width || image.height > size.height {
        return Err(CursorFault::Image);
    }
    let row = size.width.checked_mul(4).ok_or(CursorFault::Image)?;
    let image_row = image.width.checked_mul(4).ok_or(CursorFault::Image)?;
    let target = target
        .get_mut(..row.checked_mul(size.height).ok_or(CursorFault::Image)?)
        .ok_or(CursorFault::Image)?;
    let source = image
        .pixels
        .get(
            ..image_row
                .checked_mul(image.height)
                .ok_or(CursorFault::Image)?,
        )
        .ok_or(CursorFault::Image)?;
    let mut source_rows = source.chunks_exact(image_row.max(1));
    for line in target.chunks_exact_mut(row.max(1)) {
        let (left, right) = line.split_at_mut(image_row.min(line.len()));
        match source_rows.next().filter(|_| image_row != 0) {
            Some(pixels) => {
                for (out, &[blue, green, red, alpha]) in left
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(pixels.as_chunks::<4>().0)
                {
                    *out = [blue, green, red, if image.opaque { 0xff } else { alpha }];
                }
                right.fill(0);
            }
            None => line.fill(0),
        }
    }
    Ok(())
}

/// One axis of the plane's corner: `at` clamped to where an image `extent`
/// wide is wholly off an output `span` wide and no further, so a hotspot
/// far outside its image never asks the kernel for a position it refuses.
fn plane_coordinate(at: i64, extent: usize, span: usize) -> i32 {
    let low = i64::try_from(extent).map_or(i64::MIN, i64::wrapping_neg);
    let high = i64::try_from(span).unwrap_or(i64::MAX);
    let clamped = at
        .max(low.max(i64::from(i32::MIN)))
        .min(high.min(i64::from(i32::MAX)));
    i32::try_from(clamped).unwrap_or(0)
}

/// The fault a refused cursor request reports, without allocating.
fn cursor_fault(failure: sys::DrmFailure) -> CursorFault {
    match failure {
        sys::DrmFailure::Errno { operation, errno } => CursorFault::Refused { operation, errno },
        sys::DrmFailure::Refused { operation }
        | sys::DrmFailure::Interrupted { operation }
        | sys::DrmFailure::Exceeds { operation, .. }
        | sys::DrmFailure::Missing {
            property: operation,
        } => CursorFault::Refused {
            operation,
            errno: 0,
        },
    }
}

/// Two scanout buffers alternating on one CRTC: the KMS output backend.
///
/// One buffer is FRONT -- on glass, or about to be replaced by a queued flip
/// -- and the other is written and flipped to. At most one commit is in
/// flight, a frame's or the cursor plane's alone. The runtime keeps it that
/// way by owing a paint rather than taking one while a commit is queued;
/// `present` refuses a second rather than trusting that, since a CRTC with a
/// commit pending answers `-EBUSY` to another.
///
/// Rendering goes into `frame`, ordinary memory, and only what the back
/// buffer lacks is copied into it: the rectangles callers named since that
/// buffer was last written, or else the rows that differ from its shadow.
/// The back buffer is two frames old rather than one, which is why each
/// buffer keeps its own shadow instead of the chain keeping one.
pub struct SwapChain<C, M> {
    /// Declared first so its teardown runs first: see `CardCrtc`.
    crtc: C,
    live: Option<Live<M>>,
    buffers: [Slot<M>; 2],
    /// The cursor plane's images, when the CRTC has a plane that took the
    /// probe. After `crtc`, whose restore clears the plane before they are
    /// freed.
    cursor: Option<CursorImages<M>>,
    /// Which of `buffers` is front: 0 or 1.
    front: usize,
    /// The commit in flight.
    queued: Option<Queued>,
    /// Whether the front buffer is known to be on glass. False before the
    /// first modeset answers and across a failed recovery.
    shown: bool,
    next: FrameId,
    frame: Vec<u8>,
    /// The caller said `Damage::Whole`: flip even if nothing changed.
    force: bool,
    /// Where the frame `begin_frame` handed out may differ from the one last
    /// presented, when the caller named it (`Damage::Region`).
    damage: Option<DamageRegion>,
    /// A frame target was handed out and its changes not yet counted into
    /// the buffers' `owed`: a target abandoned before `present` changed
    /// bytes no later region names.
    unfolded: bool,
    /// The CRTC is off (`sleep_display`). The next `present` lights it by
    /// modeset onto the frame it presents, never onto the stale front.
    dark: bool,
    /// How long without input before the runtime turns the display off.
    idle: Option<Duration>,
    /// The mode's refresh period, for the runtime's frame clock.
    period: Option<Duration>,
    output: OutputDimensions,
    stride: usize,
}

/// A commit in flight: its frame, the buffer it puts on the primary plane
/// (the front one for a cursor change alone), and what the cursor plane
/// shows once it lands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Queued {
    frame: FrameId,
    buffer: Primary,
    cursor: CursorState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Primary {
    Cpu(usize),
    Compute(td_gpu::frames::Job),
    ComputeCursor(td_gpu::frames::Slot),
    Replacing(usize),
}

impl Primary {
    fn cpu(self) -> Result<usize, String> {
        match self {
            Self::Cpu(index) => Ok(index),
            Self::Replacing(_) => Err("compute replacement requires its owning output".into()),
            Self::Compute(_) | Self::ComputeCursor(_) => {
                Err("compute flip requires its owning output".into())
            }
        }
    }
}

/// The KMS backend as `run --card` builds it.
pub type Kms = SwapChain<CardCrtc, ScanoutBuffer>;

impl Kms {
    /// Only amdgpu has a reset context. Reopening the card would lose
    /// the authentication needed for command submission.
    pub(crate) fn diagnostic_card(&self) -> Option<Diagnostic> {
        self.crtc.reset_context.map(|_| Diagnostic {
            card: Arc::clone(&self.crtc.card),
            width: self.crtc.mode.hdisplay,
            height: self.crtc.mode.vdisplay,
            stride: self.stride,
            plane: self.crtc.controls.primary.id,
            property: self.crtc.controls.primary.fb_id,
        })
    }
}

/// Fixed by the session modeset. No control request supplies an ID or size.
pub(crate) struct Diagnostic {
    pub card: Card,
    width: u16,
    height: u16,
    stride: usize,
    plane: u32,
    property: u32,
}

impl Diagnostic {
    fn request(&self, fb: u32) -> Result<sys::AtomicRequest, sys::DrmFailure> {
        let mut request = sys::AtomicRequest::new();
        request.set(self.plane, self.property, u64::from(fb))?;
        Ok(request)
    }

    fn layout(&self) -> Result<(u32, u64), String> {
        let invalid = || {
            refused(
                "compute output",
                sys::DrmFailure::Refused {
                    operation: "COMPUTE_LAYOUT",
                },
            )
        };
        let pitch = u32::try_from(self.stride).map_err(|_| invalid())?;
        if !pitch.is_multiple_of(4) {
            return Err(invalid());
        }
        let size = crate::framebuffer::validate_geometry(
            usize::from(self.width),
            usize::from(self.height),
            self.stride,
        )?;
        let bytes = (size as u64)
            .checked_next_multiple_of(4096)
            .ok_or_else(invalid)?;
        Ok((pitch, bytes))
    }

    fn register_pair(&self) -> Result<ComputePair<Registration>, String> {
        let (width, height) = (u32::from(self.width), u32::from(self.height));
        let (pitch, bytes) = self.layout()?;
        ComputePair::register(
            || {
                let handle = sys::drm_amdgpu_output(&*self.card, bytes)
                    .map_err(|error| refused("allocate compute output", error))?;
                let mut registration = Registration {
                    card: Arc::clone(&self.card),
                    handle,
                    release: Release::Gem,
                    fb_id: 0,
                };
                registration.register(sys::FbFormat::Xrgb8888, width, height, pitch)?;
                Ok(registration)
            },
            |fb| {
                let mut request = self.request(fb)?;
                sys::drm_atomic_commit(&*self.card, &mut request, sys::AtomicMode::Test)
            },
        )
    }

    pub fn test_primary(&self) -> Result<(), String> {
        let (width, height, pitch) = (self.width, self.height, self.stride);
        let pair = self.register_pair()?;
        let (first, second) = (pair.first.fb_id(), pair.second.fb_id());
        drop(pair);
        eprintln!(
            "TD-GPU-PRIMARY PASS {width}x{height} pitch={pitch} plane={} fb={first},{second}",
            self.plane
        );
        Ok(())
    }

    #[cfg(test)]
    pub fn standin(card: Card) -> Self {
        Self {
            card,
            width: 64,
            height: 32,
            stride: 256,
            plane: 32,
            property: 100,
        }
    }
}

// An address stays reserved across an in-flight copy, display and reuse.
// The card retains the handle until the last display reader retires.
// The owner and at most one repair reader can hold a slot.
static IN_USE: [std::sync::atomic::AtomicU8; 4] =
    [const { std::sync::atomic::AtomicU8::new(0) }; 4];

struct Reserved(usize);

impl Reserved {
    fn acquire(index: usize, holders: u8) -> Option<Self> {
        use std::sync::atomic::Ordering;
        IN_USE
            .get(index)?
            .compare_exchange(
                holders,
                holders.checked_add(1)?,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(Self(index))
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        if let Some(flag) = IN_USE.get(self.0) {
            flag.fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
}

pub(crate) struct SnapshotReader {
    pub(crate) export: File,
    _slot: Reserved,
}

pub struct Snapshot {
    region: sys::SnapshotMapping,
    pub(crate) export: File,
    pub(crate) version: Option<u64>,
    card: Card,
    bytes: u64,
    slot: Reserved,
}

impl Snapshot {
    pub(crate) fn reader(&self) -> Option<SnapshotReader> {
        Some(SnapshotReader {
            export: self.export.try_clone().ok()?,
            _slot: Reserved::acquire(self.slot.0, 1)?,
        })
    }

    pub(crate) fn pixels(&self) -> &[u8] {
        self.region.0.bytes()
    }
    pub(crate) fn pixels_mut(&mut self) -> &mut [u8] {
        self.region.0.bytes_mut()
    }
    pub(crate) fn location(&self) -> Option<(usize, u64)> {
        let i = self.slot.0;
        Some((i, *sys::SNAPSHOTS.get(i)?))
    }
}

/// All three objects are private to the compositor. The two outputs
/// alternate. No display request or GPU address names a client buffer.
struct Live<M> {
    snapshots: [Option<Registration>; 4],
    pair: ComputePair<M>,
    arena: M,
    resident: crate::gpu::Resident,
    ctx: u32,
    frames: td_gpu::frames::Frames,
    repairs: crate::gpu::Repairs,
    late: Option<td_gpu::frames::Job>,
    target: (usize, usize, usize),
    stats: crate::gpu::Stats,
    disabled: bool,
}

impl<M: ScanoutMemory> Live<M> {
    fn complete(&mut self, buffer: Primary, event: bool) -> Result<(), String> {
        if self.disabled {
            return Ok(());
        }
        match buffer {
            Primary::Compute(job) if self.frames.flipped(job) => {
                if event && self.stats.gpu_flips == 0 {
                    eprintln!(
                        "TD-GPU-LIVE Gfx1103 flip=ok fb={} fence={}",
                        self.pair.fb_id(job.slot()),
                        job.fence()
                    );
                }
                if event {
                    self.stats.gpu_flips = self.stats.gpu_flips.saturating_add(1);
                }
                Ok(())
            }
            Primary::ComputeCursor(slot) if self.frames.idle_front() == Some(slot) => Ok(()),
            _ => Err("stale compute completion".into()),
        }
    }
}

impl Live<ScanoutBuffer> {
    fn open(display: &Diagnostic) -> Result<Option<Self>, String> {
        let card = &*display.card;
        let (_, bytes) = display.layout()?;
        if bytes > 16 << 20 || !sys::drm_compute_supported(card) {
            return Ok(None);
        }
        let ComputePair { first, second } = display.register_pair()?;
        let map = |registration: Registration, base| {
            let region = sys::drm_map_compute(card, registration.handle, bytes)?;
            sys::drm_compute_bind(card, registration.handle, base, bytes)
                .map_err(|err| refused("bind output", err))?;
            Ok::<_, String>(ScanoutBuffer {
                region,
                registration,
            })
        };
        let pair = ComputePair {
            first: map(first, sys::COMPUTE_FIRST)?,
            second: map(second, sys::COMPUTE_SECOND)?,
        };
        let size = bytes * 2 + 8192;
        let handle =
            sys::drm_amdgpu_output(card, size).map_err(|err| refused("allocate staging", err))?;
        let registration = Registration {
            card: Arc::clone(&display.card),
            handle,
            release: Release::Gem,
            fb_id: 0,
        };
        let region = sys::drm_map_compute(card, handle, size)?;
        for (base, length) in [(sys::COMPUTE_CODE, 8192), (sys::COMPUTE_INPUT, bytes * 2)] {
            sys::drm_compute_bind(card, handle, base, length)
                .map_err(|err| refused("bind staging", err))?;
        }
        let ctx = sys::drm_amdgpu_ctx(card, sys::AmdgpuCtx::Allocate)
            .map_err(|err| refused("allocate compute context", err))?;
        Ok(Some(Self {
            snapshots: std::array::from_fn(|_| None),
            pair,
            arena: ScanoutBuffer {
                region,
                registration,
            },
            ctx,
            frames: td_gpu::frames::Frames::default(),
            resident: crate::gpu::Resident::default(),
            repairs: crate::gpu::Repairs::new(display.width, display.height),
            late: None,
            target: (
                usize::from(display.width),
                usize::from(display.height),
                display.stride,
            ),
            stats: crate::gpu::Stats::default(),
            disabled: false,
        }))
    }
}

impl<M: ScanoutMemory> Live<M> {
    fn snapshot_spare(&mut self, bytes: u64, spare: Option<Snapshot>) -> Option<Snapshot> {
        if self.disabled || self.late.is_some() || bytes > 16 << 20 {
            return None;
        }
        let owner = self.arena.card()?;
        if let Some(old) = spare {
            if bytes == old.bytes && Arc::ptr_eq(&old.card, owner) {
                return Some(old);
            }
        }
        let slot = (0..IN_USE.len()).find_map(|i| Reserved::acquire(i, 0))?;
        let i = slot.0;
        let kept = self.snapshots.get_mut(i)?;
        *kept = None;
        let card = &**owner;
        let base = *sys::SNAPSHOTS.get(i)?;
        let handle = sys::drm_amdgpu_output(card, bytes).ok()?;
        let registration = Registration {
            card: Arc::clone(owner),
            handle,
            release: Release::Gem,
            fb_id: 0,
        };
        let region = sys::drm_map_compute(card, handle, bytes).ok()?;
        sys::drm_compute_bind(card, handle, base, bytes).ok()?;
        let export = sys::drm_snapshot_export(card, handle)?;
        *kept = Some(registration);
        Some(Snapshot {
            region: sys::SnapshotMapping(region),
            export,
            version: None,
            card: Arc::clone(owner),
            bytes,
            slot,
        })
    }

    fn disable(&mut self, reason: &str) {
        if !self.disabled {
            eprintln!("TD-GPU-LIVE disabled {reason}");
            self.disabled = true;
            self.stats.disabled = true;
        }
        let _ = self.frames.disable();
        self.resident = crate::gpu::Resident::default();
        self.repairs.invalidate_all();
    }

    fn completed(&self) -> Option<&[u8]> {
        let slot = self.frames.idle_front()?;
        let region = match slot {
            ComputeSlot::First => &self.pair.first,
            ComputeSlot::Second => &self.pair.second,
        };
        region
            .completed_bytes()
            .get(..self.target.1.checked_mul(self.target.2)?)
    }

    fn render(
        &mut self,
        scene: &crate::scene::Scene,
        damage: Damage,
        mut queue: impl FnMut(u32, ComputeJob) -> Option<FrameId>,
    ) -> Option<FrameId> {
        use td_gpu::frames::{Action, Failure, Flip, Poll};
        self.repairs.record(damage);
        if matches!(damage, Damage::Whole) {
            self.resident = crate::gpu::Resident::default();
        }
        if self.disabled {
            return None;
        }
        if let Some(job) = self.late {
            let poll = self.arena.poll_job(self.ctx, job);
            match self.frames.poll(job, poll, true, |_| Err(Failure::Refused)) {
                Action::Retired => self.late = None,
                Action::Late => {
                    self.stats.busy = self.stats.busy.saturating_add(1);
                    return None;
                }
                _ => {
                    self.disable("late fence");
                    return None;
                }
            }
        }
        for (registration, busy) in self.snapshots.iter_mut().zip(&IN_USE) {
            if busy.load(std::sync::atomic::Ordering::Acquire) == 0 {
                *registration = None;
            }
        }
        if !scene.clip_allowed() {
            return None;
        }
        let target = self.target;
        let ctx = self.ctx;
        let mut foreground = None;
        let job = self.frames.submit(|slot| {
            let (output, base) = match slot {
                ComputeSlot::First => (&mut self.pair.first, sys::COMPUTE_FIRST),
                ComputeSlot::Second => (&mut self.pair.second, sys::COMPUTE_SECOND),
            };
            let draw = |area: td_gpu::scene::Rect| {
                let (width, height, stride) = target;
                let dst = td_gpu::Target {
                    base,
                    bytes: (height * stride) as u64,
                    pitch: stride as u32,
                    width: width as u16,
                    height: height as u16,
                };
                let arena = self.arena.bytes_mut();
                let bytes = if height > crate::bar::BAR_HEIGHT
                    && area.y == 0
                    && usize::from(area.height) <= crate::bar::BAR_HEIGHT
                {
                    // This slot owes only opaque bar pixels. Clip the pointer
                    // to the strip so its retained lower half blends once.
                    self.resident = crate::gpu::Resident::default();
                    let mut batch = crate::gpu::Batch::new(arena, dst);
                    batch.bar(scene, true).ok_or(Failure::Refused)?;
                    batch.encode().ok_or(Failure::Refused)?
                } else {
                    let (bytes, fg) = crate::gpu::Batch::compose(
                        arena,
                        dst,
                        output.bytes_mut(),
                        scene,
                        area,
                        &mut self.stats,
                        &mut self.resident,
                    )
                    .ok_or(Failure::Refused)?;
                    foreground = Some(fg);
                    bytes
                };
                let start = Instant::now();
                let mut sources = [0; 4];
                for ((dest, registered), used) in sources
                    .iter_mut()
                    .zip(&self.snapshots)
                    .zip(self.resident.sources)
                {
                    if used {
                        *dest = registered.as_ref().ok_or(Failure::Refused)?.handle;
                    }
                }
                let fence = self.arena.submit_to(ctx, output, bytes, sources);
                crate::gpu::add_time(&mut self.stats.submit_us, start.elapsed());
                fence
            };
            self.repairs
                .submit(slot, draw)
                .unwrap_or(Err(Failure::Refused))
        });
        let job = match job {
            Ok(job) => job,
            Err(Action::Disabled) => {
                self.disable("submission");
                return None;
            }
            Err(_) => return None,
        };
        // Poll only our own private work. A late job can never flip, and
        // neither its output nor the upload area is touched until retirement.
        let start = Instant::now();
        self.stats.submitted = self.stats.submitted.saturating_add(1);
        let mut queued = None;
        loop {
            let poll = self.arena.poll_job(self.ctx, job);
            let elapsed = start.elapsed();
            let missed = elapsed >= Duration::from_millis(4);
            if missed || poll != Poll::Busy {
                crate::gpu::add_time(&mut self.stats.wait_us, elapsed);
                if missed && matches!(poll, Poll::Busy | Poll::Signalled) {
                    self.stats.late = self.stats.late.saturating_add(1);
                }
            }
            let action = self.frames.poll(job, poll, missed, |slot| {
                let output = match slot {
                    ComputeSlot::First => &mut self.pair.first,
                    ComputeSlot::Second => &mut self.pair.second,
                };
                if let Some(fg) = foreground.take() {
                    scene.finish_clients(output.bytes_mut(), target, fg);
                }
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                queued = queue(output.fb_id(), job);
                queued.map(|_| Flip::Queued).ok_or(Failure::Uncertain)
            });
            match action {
                Action::Wait if poll == Poll::Busy => {
                    std::thread::sleep(Duration::from_micros(100));
                }
                Action::Display(Flip::Queued) => return queued,
                _ => {
                    self.repairs.invalidate(job.slot());
                    if action == Action::Late {
                        self.late = Some(job);
                    } else if action != Action::Cpu {
                        self.disable("fence or flip");
                    }
                    return None;
                }
            }
        }
    }
}

/// The first frame a swap chain queues. Not `FrameId::FIRST`: 1 is what a
/// zeroed or defaulted `user_data` is likeliest to hold, and a kernel echoing
/// a constant would then have its first completion accepted.
pub const FIRST_FLIP: FrameId = FrameId::FIRST.next();

impl<C: ScanoutCrtc, M: ScanoutMemory> SwapChain<C, M> {
    /// Build the chain and modeset onto a blank buffer 0, the cursor plane
    /// clear.
    ///
    /// The modeset is issued on the ASSEMBLED chain rather than before it, so
    /// a modeset that fails unwinds in field order: the CRTC's restore before
    /// any buffer is unregistered.
    fn new(
        crtc: C,
        memory: [M; 2],
        output: OutputDimensions,
        stride: usize,
    ) -> Result<Self, String> {
        let size = crate::framebuffer::validate_geometry(output.width, output.height, stride)?;
        let [mut first, mut second] = memory;
        for (index, buffer) in [&mut first, &mut second].into_iter().enumerate() {
            let length = buffer.bytes_mut().len();
            if length < size {
                return Err(format!(
                    "scanout buffer {index} maps {length} bytes, short of the {size} the frame needs"
                ));
            }
        }
        // Buffer 0 is what the modeset shows, so it is blanked here and its
        // shadow says so. Buffer 1 holds whatever the allocator left, so its
        // first copy is a whole one.
        first
            .bytes_mut()
            .get_mut(..size)
            .ok_or("scanout buffer 0 is shorter than the frame")?
            .fill(0);
        let mut chain = SwapChain {
            crtc,
            live: None,
            buffers: [
                Slot {
                    memory: first,
                    shadow: zeroed(size)?,
                    stale: false,
                    owed: None,
                },
                Slot {
                    memory: second,
                    shadow: zeroed(size)?,
                    stale: true,
                    owed: None,
                },
            ],
            cursor: None,
            front: 0,
            queued: None,
            shown: false,
            next: FIRST_FLIP,
            frame: zeroed(size)?,
            force: false,
            damage: None,
            unfolded: false,
            dark: false,
            idle: None,
            period: None,
            output,
            stride,
        };
        let fb_id = chain.fb_id(0)?;
        chain.crtc.set(fb_id, CursorState::Hidden)?;
        chain.shown = true;
        Ok(chain)
    }

    /// Take the cursor plane, given its two images: cleared transparent,
    /// and kept only if the plane passes a test of showing one, which a
    /// driver that cannot scan this image out refuses. Refused images are
    /// dropped, which frees them. The modeset already cleared the plane.
    fn with_cursor(mut self, images: [M; 2], size: CursorPlaneSize) -> (Self, CursorReport) {
        let mut images = images;
        let bytes = size.width.saturating_mul(size.height).saturating_mul(4);
        for image in &mut images {
            let Some(pixels) = image.bytes_mut().get_mut(..bytes) else {
                return (
                    self,
                    CursorReport::Unavailable(sys::DrmFailure::Refused {
                        operation: "CURSOR_BUFFER_SHORT",
                    }),
                );
            };
            pixels.fill(0);
        }
        let Some(probe) = cursor_probe(&images, size) else {
            return (
                self,
                CursorReport::Unavailable(sys::DrmFailure::Refused {
                    operation: "CURSOR_SIZE",
                }),
            );
        };
        if let Err(failure) = self.crtc.test_cursor(probe) {
            return (self, CursorReport::Unavailable(failure));
        }
        self.cursor = Some(CursorImages {
            buffers: images,
            size,
            staged: CursorState::Hidden,
            glass: CursorState::Hidden,
            fault: None,
            abandoned: false,
            clear_tried: false,
        });
        (self, CursorReport::Plane(size))
    }

    fn fb_id(&self, index: usize) -> Result<u32, String> {
        self.buffers
            .get(index)
            .map(|slot| slot.memory.fb_id())
            .ok_or_else(|| format!("the swap chain has no buffer {index}"))
    }

    /// The commit in flight for `frame`. Anything but the queued frame is
    /// refused: a completion this chain cannot place is not one it may act
    /// on.
    fn queued_for(&self, frame: FrameId) -> Result<Queued, String> {
        match self.queued {
            Some(queued) if queued.frame == frame => Ok(queued),
            Some(queued) => Err(format!(
                "frame {:#x} is not the frame in flight, {:#x}",
                frame.cookie(),
                queued.frame.cookie()
            )),
            None => Err(format!(
                "frame {:#x} is not in flight: nothing is",
                frame.cookie()
            )),
        }
    }

    /// What the cursor plane shows now, `Hidden` without one.
    fn cursor_glass(&self) -> CursorState {
        self.cursor
            .as_ref()
            .map_or(CursorState::Hidden, |images| images.glass)
    }

    /// The cursor change the next commit carries: what is staged, when it
    /// differs from what the plane shows. An abandoned plane is asked for
    /// its one last clear and then nothing.
    fn cursor_change(&self) -> Option<CursorState> {
        let images = self.cursor.as_ref()?;
        if images.abandoned && images.clear_tried {
            return None;
        }
        (images.staged != images.glass).then_some(images.staged)
    }

    /// A commit that carried a cursor change was refused. A refusal that
    /// says the plane will not take it (`refuses_the_plane`) abandons the
    /// plane, reported once; a refused last clear is the end of asking. Any
    /// other leaves the change staged for the next commit.
    fn cursor_refused(&mut self, failure: sys::DrmFailure) {
        if !refuses_the_plane(failure) {
            return;
        }
        let Some(images) = self.cursor.as_mut() else {
            return;
        };
        if images.abandoned {
            images.clear_tried = true;
            return;
        }
        images.abandoned = true;
        images.staged = CursorState::Hidden;
        images.fault = Some(cursor_fault(failure));
    }

    /// Queue `fb_id` on the primary plane, or nothing there for a cursor
    /// change alone, with the staged cursor change when there is one, as
    /// `frame`. Answers what the cursor plane will show once it lands, or
    /// `None` when nothing was queued.
    ///
    /// A CPU commit refused with an image or a move is retried once as
    /// the frame alone, so the plane never holds a frame back. A refused
    /// clear is not: a frame never goes out without the clear staged before
    /// it, which is what keeps a private screen's frame from reaching the
    /// glass under a client's cursor image. The paint stays owed instead,
    /// and once an abandoned plane's last clear has been refused too, frames
    /// go without it.
    fn queue(
        &mut self,
        fb_id: Option<u32>,
        frame: FrameId,
        retry_image: bool,
    ) -> Result<Option<CursorState>, String> {
        let glass = self.cursor_glass();
        let change = self.cursor_change();
        match self.crtc.flip(fb_id, change, frame.cookie()) {
            Ok(()) => {
                if let Some(images) = self.cursor.as_mut() {
                    if images.abandoned && change.is_some() {
                        images.clear_tried = true;
                    }
                }
                Ok(Some(change.unwrap_or(glass)))
            }
            Err(failure) => match change {
                None => Err(refused("queue a frame", failure)),
                Some(CursorState::Hidden) => {
                    self.cursor_refused(failure);
                    Err(refused("clear the cursor plane", failure))
                }
                Some(CursorState::Shown { .. }) => {
                    if !retry_image {
                        return Err(refused("queue compute with cursor", failure));
                    }
                    self.cursor_refused(failure);
                    if fb_id.is_none() {
                        return Ok(None);
                    }
                    self.crtc
                        .flip(fb_id, None, frame.cookie())
                        .map_err(|retry| refused("queue a frame", retry))?;
                    Ok(Some(glass))
                }
            },
        }
    }

    /// One cookie space for every primary and cursor-only commit.
    fn enqueue(
        &mut self,
        primary: Option<u32>,
        buffer: Primary,
    ) -> Result<Option<FrameId>, String> {
        if self.queued.is_some() || self.dark {
            return Err("cannot flip a busy or sleeping display".into());
        }
        let frame = self.next;
        let retry_image = primary.is_none() || matches!(buffer, Primary::Cpu(_));
        let Some(cursor) = self.queue(primary, frame, retry_image)? else {
            return Ok(None);
        };
        self.next = frame.next();
        self.queued = Some(Queued {
            frame,
            buffer,
            cursor,
        });
        Ok(Some(frame))
    }

    /// Modeset onto `fb_id` with `cursor` on the cursor plane, answering
    /// what the plane shows. A modeset refused with an image on the plane
    /// is made again with the plane clear, and if that is taken the plane
    /// was what the driver refused: it is abandoned, as a refused flip's
    /// would be.
    fn set_with_cursor(&mut self, fb_id: u32, cursor: CursorState) -> Result<CursorState, String> {
        match self.crtc.set(fb_id, cursor) {
            Ok(()) => Ok(cursor),
            Err(error) if cursor == CursorState::Hidden => Err(error),
            Err(_) => {
                self.crtc.set(fb_id, CursorState::Hidden)?;
                self.cursor_refused(sys::DrmFailure::Refused {
                    operation: "MODESET_CURSOR",
                });
                Ok(CursorState::Hidden)
            }
        }
    }
}

/// Whether a refused commit counts against the cursor plane. Only what says
/// the commit could not be made NOW is transient: `EBUSY`, `ENOMEM`, and a
/// request interrupted on every attempt. Every other answer counts, so an
/// errno no one expected cannot hold every frame back behind a clear, or
/// leave the pointer believed shown, for good.
fn refuses_the_plane(failure: sys::DrmFailure) -> bool {
    match failure {
        sys::DrmFailure::Errno { errno, .. } => !matches!(errno, EBUSY | ENOMEM | EINTR | EAGAIN),
        sys::DrmFailure::Refused { .. }
        | sys::DrmFailure::Exceeds { .. }
        | sys::DrmFailure::Missing { .. } => true,
        sys::DrmFailure::Interrupted { .. } => false,
    }
}

impl<C: ScanoutCrtc + 'static, M: ScanoutMemory + 'static> OutputBackend for SwapChain<C, M> {
    fn snapshot_spare(&mut self, bytes: u64, spare: Option<Snapshot>) -> Option<Snapshot> {
        self.live.as_mut()?.snapshot_spare(bytes, spare)
    }

    fn gpu_stats(&mut self) -> Option<&mut crate::gpu::Stats> {
        Some(&mut self.live.as_mut()?.stats)
    }

    fn paint(&mut self, scene: &crate::scene::Scene, damage: Damage) -> Result<Submission, String> {
        if let Some(id) = self.try_live(scene, damage)? {
            return Ok(Submission::Queued(id));
        }
        self.paint_cpu(scene, if self.shown { damage } else { Damage::Whole })
    }

    fn paint_clipped(
        &mut self,
        scene: &crate::scene::Scene,
        damage: &DamageRegion,
    ) -> Result<Submission, String> {
        if let Some(id) = self.try_live(scene, Damage::Region(*damage))? {
            return Ok(Submission::Queued(id));
        }
        if !self.shown {
            return self.paint_cpu(scene, Damage::Whole);
        }
        self.paint_clipped_cpu(scene, damage)
    }

    fn poll_reset(&mut self, recovering: bool) -> Result<ResetState, String> {
        let state = self.crtc.poll_reset(recovering);
        if !matches!(state, Ok(ResetState::Clear)) {
            if let Some(live) = self.live.as_mut() {
                live.disable("reset");
            }
            self.shown = false;
            self.force = true;
            for slot in &mut self.buffers {
                slot.stale = true;
            }
            self.hide_cursor();
        }
        state.map_err(|failure| refused("check for a GPU reset", failure))
    }

    fn dimensions(&self) -> OutputDimensions {
        self.output
    }

    fn supported_formats(&self) -> &[Fourcc] {
        &KMS_FORMATS
    }

    /// The kernel's pitch for the dumb buffers, which the frame is rendered
    /// at so a band copies row for row.
    fn target_stride(&self) -> usize {
        self.stride
    }

    /// The front buffer's shadow, and only while nothing is queued: once a
    /// flip is, the glass holds the front buffer until a vblank and the back
    /// one after it, and which of the two is not known until the completion
    /// says so. Nothing while the CRTC is dark.
    fn completed(&self) -> Option<FrameView<'_>> {
        if self.dark || self.queued.is_some() {
            return None;
        }
        let pixels = if self.shown {
            self.buffers.get(self.front)?.shadow.as_slice()
        } else {
            self.live.as_ref()?.completed()?
        };
        Some(FrameView {
            pixels,
            width: self.output.width,
            height: self.output.height,
            stride: self.stride,
        })
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// `Whole` means what fbdev's shadow distrust means: repaint everything.
    /// Nothing but this process writes these buffers, so it is a repair
    /// rather than a correction. It is honoured by marking both buffers for a
    /// whole copy, each made when that buffer is next written, and by
    /// flipping even when nothing changed.
    fn begin_frame(&mut self, damage: Damage) -> Result<FrameTarget<'_>, String> {
        if let Some(live) = self.live.as_mut() {
            live.repairs.invalidate_all();
            live.resident = crate::gpu::Resident::default();
        }
        if matches!(damage, Damage::Whole) {
            self.force = true;
            for slot in &mut self.buffers {
                slot.stale = true;
            }
        }
        // A target handed out before and never presented may have changed
        // anywhere.
        if self.unfolded {
            for slot in &mut self.buffers {
                slot.owed = None;
            }
        }
        self.unfolded = true;
        let OutputDimensions { width, height } = self.output;
        self.damage = match damage {
            Damage::Region(region) => Some(region.clipped(width, height)),
            Damage::StatusBar | Damage::Unknown | Damage::Whole => None,
        };
        Ok(FrameTarget {
            pixels: &mut self.frame,
            width: self.output.width,
            height: self.output.height,
            stride: self.stride,
        })
    }

    /// Copy the rows the back buffer lacks and queue it, with any staged
    /// cursor change.
    ///
    /// A frame identical to the one already on glass is `Presented` with no
    /// commit when the cursor plane has nothing new either: queuing it would
    /// only wait a vblank to show nothing new. With a cursor change it is
    /// committed onto the front buffer, and queued.
    fn present(&mut self) -> Result<Submission, String> {
        if let Some(queued) = self.queued {
            // The refused frame's changes are in no buffer and no region.
            for slot in &mut self.buffers {
                slot.owed = None;
            }
            self.damage = None;
            self.unfolded = false;
            return Err(format!(
                "frame {:#x} is still queued, and a CRTC takes one commit at a time",
                queued.frame.cookie()
            ));
        }
        // Read, not taken: a flip the kernel refuses keeps the repair owed.
        let force = self.force;
        let stride = self.stride;
        // Each buffer now also lacks whatever this frame changed.
        let damage = self.damage.take();
        for slot in &mut self.buffers {
            DamageRegion::accrue(&mut slot.owed, damage.as_ref());
        }
        self.unfolded = false;
        let unchanged = self
            .buffers
            .get(self.front)
            .is_some_and(|front| match &front.owed {
                Some(owed) => same_within(&front.shadow, &self.frame, stride, owed),
                None => front.shadow == self.frame,
            });
        let settled = !force && self.shown && !self.dark && unchanged;
        if settled && self.cursor_change().is_none() {
            return Ok(Submission::Presented);
        }
        let target = if settled {
            self.front
        } else {
            self.copy_to_back()?
        };
        let fb_id = self.fb_id(target)?;
        // Waking: a modeset, since a dark CRTC has no vblank to flip on. It
        // lights this frame and the staged cursor together, so nothing older
        // reaches the glass.
        if self.dark {
            let staged = self
                .cursor
                .as_ref()
                .map_or(CursorState::Hidden, |images| images.staged);
            let cursor = self.set_with_cursor(fb_id, staged)?;
            if let Some(images) = self.cursor.as_mut() {
                images.glass = cursor;
            }
            self.dark = false;
            self.force = false;
            self.front = target;
            self.shown = true;
            self.cpu_visible();
            return Ok(Submission::Presented);
        }
        // A frame identical to the one on glass names no primary
        // framebuffer: only its cursor change is committed.
        let primary = (!settled).then_some(fb_id);
        let Some(frame) = self.enqueue(primary, Primary::Cpu(target))? else {
            return Ok(Submission::Presented);
        };
        self.force = false;
        Ok(Submission::Queued(frame))
    }

    fn idle_sleep(&self) -> Option<Duration> {
        self.idle
    }

    /// Off only with nothing queued: a CRTC disabled under a pending flip
    /// would leave the runtime waiting on a completion with no vblank. The
    /// off commit clears the cursor plane with the CRTC.
    fn sleep_display(&mut self) -> Result<bool, String> {
        if self.queued.is_some() {
            return Err("a frame is still queued, so the display stays on".into());
        }
        if !self.dark {
            self.crtc.off()?;
            self.dark = true;
            if let Some(images) = self.cursor.as_mut() {
                images.glass = CursorState::Hidden;
            }
        }
        Ok(true)
    }

    fn replacing_primary(&self) -> bool {
        self.queued
            .is_some_and(|q| matches!(q.buffer, Primary::Replacing(_)))
    }

    fn frame_presented(&mut self, frame: FrameId) -> Result<(), String> {
        let queued = self.queued_for(frame)?;
        match queued.buffer {
            Primary::Compute(_) | Primary::ComputeCursor(_) => {
                let live = self.live.as_mut().ok_or("missing compute owner")?;
                live.complete(queued.buffer, true)?;
                self.shown = false;
            }
            _ => {
                let index = queued.buffer.cpu()?;
                if index != self.front {
                    if let Some(stats) = self.gpu_stats() {
                        stats.cpu_flips = stats.cpu_flips.saturating_add(1);
                    }
                }
                self.front = index;
                self.shown = self.buffers.get(self.front).is_some_and(|slot| !slot.stale);
                self.cpu_visible();
            }
        }
        self.queued = None;
        if let Some(images) = self.cursor.as_mut() {
            images.glass = queued.cursor;
        }
        Ok(())
    }

    /// Modeset onto the buffer and cursor the stalled commit was for. Not
    /// known to be on glass until the modeset answers, so `completed`
    /// answers nothing across it; a failed one leaves the frame queued for
    /// the caller to try again or give up on.
    fn recover_stalled_frame(&mut self, frame: FrameId) -> Result<(), String> {
        let queued = self.queued_for(frame)?;
        if let Primary::Replacing(index) = queued.buffer {
            return self.displace(index);
        }
        if matches!(
            queued.buffer,
            Primary::Compute(_) | Primary::ComputeCursor(_)
        ) {
            let live = self.live.as_ref().ok_or("missing compute recovery owner")?;
            if live.disabled {
                // A reset invalidated the queued output. Displace it with
                // black, then require fresh pixels before acknowledging it.
                let back = self
                    .buffers
                    .get_mut(self.front ^ 1)
                    .ok_or("missing CPU replacement")?;
                back.memory.bytes_mut().fill(0);
                back.stale = true;
                let index = self.front ^ 1;
                self.queued = Some(Queued {
                    buffer: Primary::Replacing(index),
                    ..queued
                });
                return self.displace(index);
            }
            let slot = match queued.buffer {
                Primary::Compute(job) => job.slot(),
                Primary::ComputeCursor(slot) => slot,
                _ => return Err("missing compute slot".into()),
            };
            let fb = live.pair.fb_id(slot);
            let cursor = self.set_with_cursor(fb, queued.cursor)?;
            self.live
                .as_mut()
                .ok_or("missing compute owner")?
                .complete(queued.buffer, false)?;
            self.shown = false;
            self.queued = None;
            if let Some(images) = self.cursor.as_mut() {
                images.glass = cursor;
            }
            return Ok(());
        }
        let buffer = queued.buffer.cpu()?;
        let fb_id = self.fb_id(buffer)?;
        self.shown = false;
        let valid = self.buffers.get(buffer).is_some_and(|slot| !slot.stale);
        let cursor = self.set_with_cursor(
            fb_id,
            if valid {
                queued.cursor
            } else {
                CursorState::Hidden
            },
        )?;
        self.queued = None;
        self.front = buffer;
        self.shown = valid;
        self.cpu_visible();
        if let Some(images) = self.cursor.as_mut() {
            images.glass = cursor;
        }
        Ok(())
    }

    fn cursor_plane(&self) -> Option<CursorPlaneSize> {
        self.cursor
            .as_ref()
            .filter(|images| !images.abandoned)
            .map(|images| images.size)
    }

    /// Written into an image neither on glass nor in flight, so the plane
    /// never scans out a half-written image, and staged at the pointer
    /// less its hotspot.
    fn show_cursor(
        &mut self,
        image: CursorImage<'_>,
        corner: (i64, i64),
    ) -> Result<CursorUpdate, CursorFault> {
        let output = self.output;
        let in_flight = self.queued.map(|queued| queued.cursor);
        let images = self
            .cursor
            .as_mut()
            .filter(|images| !images.abandoned)
            .ok_or(CursorFault::Absent)?;
        let busy = [images.glass.fb_id(), in_flight.and_then(CursorState::fb_id)];
        let Some(memory) = images
            .buffers
            .iter_mut()
            .find(|buffer| !busy.contains(&Some(buffer.fb_id())))
        else {
            return Ok(CursorUpdate::Deferred);
        };
        let size = images.size;
        write_cursor(memory.bytes_mut(), size, &image)?;
        let axis = |value: usize| u32::try_from(value).map_err(|_| CursorFault::Image);
        let hotspot = |at: i64, extent: usize| {
            let last = i64::try_from(extent.saturating_sub(1)).unwrap_or(0);
            i32::try_from(at.max(0).min(last)).unwrap_or(0)
        };
        images.staged = CursorState::Shown {
            fb_id: memory.fb_id(),
            x: plane_coordinate(corner.0, size.width, output.width),
            y: plane_coordinate(corner.1, size.height, output.height),
            width: axis(size.width)?,
            height: axis(size.height)?,
            hot_x: hotspot(image.hotspot.0, image.width),
            hot_y: hotspot(image.hotspot.1, image.height),
        };
        Ok(CursorUpdate::Staged)
    }

    fn move_cursor(&mut self, corner: (i64, i64)) -> Result<CursorUpdate, CursorFault> {
        let output = self.output;
        let images = self
            .cursor
            .as_mut()
            .filter(|images| !images.abandoned)
            .ok_or(CursorFault::Absent)?;
        let size = images.size;
        let CursorState::Shown { x, y, .. } = &mut images.staged else {
            return Ok(CursorUpdate::Deferred);
        };
        *x = plane_coordinate(corner.0, size.width, output.width);
        *y = plane_coordinate(corner.1, size.height, output.height);
        Ok(CursorUpdate::Staged)
    }

    fn hide_cursor(&mut self) {
        if let Some(images) = self.cursor.as_mut() {
            images.staged = CursorState::Hidden;
        }
    }

    /// A cursor change committed alone, the front buffer staying on glass:
    /// only with nothing in flight and the CRTC lit, since a dark CRTC's
    /// plane shows what its wake commits. A refusal is `queue`'s.
    fn commit_cursor(&mut self) -> Option<FrameId> {
        if self.queued.is_some() || self.dark {
            return None;
        }
        self.cursor_change()?;
        let buffer = if self.shown {
            Primary::Cpu(self.front)
        } else {
            Primary::ComputeCursor(self.live.as_ref()?.frames.idle_front()?)
        };
        self.enqueue(None, buffer).ok()?
    }

    fn take_cursor_fault(&mut self) -> Option<CursorFault> {
        self.cursor.as_mut().and_then(|images| images.fault.take())
    }

    /// Settled when the plane shows what is staged and no commit in flight
    /// is about to change it.
    fn cursor_settled(&self) -> bool {
        let Some(images) = self.cursor.as_ref() else {
            return true;
        };
        images.staged == images.glass
            && self
                .queued
                .is_none_or(|queued| queued.cursor == images.glass)
    }

    fn staged_cursor(&self) -> StagedCursor {
        match self.cursor_change() {
            None => StagedCursor::Nothing,
            Some(CursorState::Hidden) => StagedCursor::Clear,
            Some(CursorState::Shown { .. }) => StagedCursor::Image,
        }
    }

    fn queued_cursor_change(&self) -> bool {
        self.queued
            .is_some_and(|queued| queued.cursor != self.cursor_glass())
    }

    fn refresh_period(&self) -> Option<Duration> {
        self.period
    }
}

impl<C: ScanoutCrtc, M: ScanoutMemory> SwapChain<C, M> {
    fn cpu_visible(&mut self) {
        if let Some(live) = self.live.as_mut() {
            live.frames.cpu_presented();
        }
    }

    // A readback error can follow a successful modeset. Keep the same
    // replacement immutable and the old cursor reserved across retries.
    fn displace(&mut self, index: usize) -> Result<(), String> {
        self.set_with_cursor(self.fb_id(index)?, CursorState::Hidden)?;
        self.front = index;
        self.shown = self.buffers.get(index).is_some_and(|slot| !slot.stale);
        self.force = !self.shown;
        self.cpu_visible();
        self.queued = None;
        if let Some(images) = self.cursor.as_mut() {
            images.glass = CursorState::Hidden;
        }
        Ok(())
    }

    fn try_live(
        &mut self,
        scene: &crate::scene::Scene,
        damage: Damage,
    ) -> Result<Option<FrameId>, String> {
        if self.dark || self.unfolded || self.queued.is_some() {
            return Ok(None);
        }
        let Some(mut live) = self.live.take() else {
            return Ok(None);
        };
        let mut uncertain = None;
        let result = live.render(scene, damage, |fb, job| {
            let cursor = self.cursor_change().unwrap_or_else(|| self.cursor_glass());
            match self.enqueue(Some(fb), Primary::Compute(job)) {
                Ok(frame) => frame,
                Err(_) => {
                    // Never recycle an ambiguous cookie or its GPU storage.
                    uncertain = Some((self.next, cursor));
                    self.next = self.next.next();
                    self.shown = false;
                    None
                }
            }
        });
        if result.is_some() {
            live.stats.queued = live.stats.queued.saturating_add(1);
        } else {
            live.stats.fallback = live.stats.fallback.saturating_add(1);
        }
        self.live = Some(live);
        if let Some((frame, cursor)) = uncertain {
            // Only a public scene could have submitted. Reserve its CPU
            // replacement for immediate recovery, including a late event.
            let OutputDimensions { width, height } = self.output;
            scene.render(&mut self.frame, width, height, self.stride);
            for buffer in &mut self.buffers {
                buffer.stale = true;
            }
            let index = self.copy_to_back()?;
            self.queued = Some(Queued {
                frame,
                buffer: Primary::Replacing(index),
                cursor,
            });
            return Ok(Some(frame));
        }
        Ok(result)
    }

    /// Copy the rows the back buffer lacks from the frame, answering its
    /// index.
    fn copy_to_back(&mut self) -> Result<usize, String> {
        let back = self.front ^ 1;
        let stride = self.stride;
        let slot = self
            .buffers
            .get_mut(back)
            .ok_or("the swap chain has no back buffer")?;
        let rows = self.frame.len().checked_div(stride).unwrap_or(0);
        // What the buffer lacks: everything when stale, the regions owed
        // since it was last written when those are known, else whichever
        // rows a comparison finds.
        let owed = if slot.stale { None } else { slot.owed };
        let band = if slot.stale {
            rows.checked_sub(1).map(|last| (0, last))
        } else if owed.is_some() {
            None
        } else {
            crate::framebuffer::damaged_rows(&slot.shadow, &self.frame, stride)
        };
        if let Some((first, last)) = band {
            let start = first
                .checked_mul(stride)
                .ok_or("scanout damage offset overflow")?;
            let end = last
                .checked_add(1)
                .and_then(|rows| rows.checked_mul(stride))
                .ok_or("scanout damage extent overflow")?;
            let rows = self
                .frame
                .get(start..end)
                .ok_or_else(|| format!("scanout damage {start}..{end} is outside the frame"))?;
            // Pessimistic across the copy, as fbdev is across its write: an
            // error between the two halves leaves the shadow describing
            // nothing, and the next copy is then a whole one.
            slot.stale = true;
            slot.memory
                .bytes_mut()
                .get_mut(start..end)
                .ok_or_else(|| format!("scanout damage {start}..{end} is outside the buffer"))?
                .copy_from_slice(rows);
            slot.shadow
                .get_mut(start..end)
                .ok_or_else(|| format!("scanout damage {start}..{end} is outside the shadow"))?
                .copy_from_slice(rows);
        }
        if let Some(owed) = owed {
            slot.stale = true;
            for rect in owed.rects() {
                copy_rect(slot, &self.frame, stride, rect)?;
            }
        }
        slot.stale = false;
        slot.owed = Some(DamageRegion::default());
        Ok(back)
    }
}

/// Where `rect`'s pixels lie in a frame `stride` bytes a row: `count` spans
/// of `bytes` each from `start`, `stride` apart, or one span when its rows
/// are whole and therefore contiguous.
fn rect_spans(rect: &DamageRect, stride: usize) -> Option<(usize, usize, usize)> {
    let x0 = usize::try_from(rect.x0).ok()?.checked_mul(4)?;
    let x1 = usize::try_from(rect.x1).ok()?.checked_mul(4)?;
    let y0 = usize::try_from(rect.y0).ok()?;
    let y1 = usize::try_from(rect.y1).ok()?;
    let start = y0.checked_mul(stride)?.checked_add(x0)?;
    let rows = y1.checked_sub(y0)?;
    let bytes = x1.checked_sub(x0)?;
    if bytes == stride {
        return Some((start, bytes.checked_mul(rows)?, 1));
    }
    Some((start, bytes, rows))
}

/// The byte range of span `index` of `rect_spans`' answer.
fn span(start: usize, bytes: usize, stride: usize, index: usize) -> Option<std::ops::Range<usize>> {
    let at = start.checked_add(index.checked_mul(stride)?)?;
    Some(at..at.checked_add(bytes)?)
}

/// Whether `shadow` and `frame` agree everywhere inside `region`. A span
/// either lacks is a disagreement.
fn same_within(shadow: &[u8], frame: &[u8], stride: usize, region: &DamageRegion) -> bool {
    region.rects().iter().all(|rect| {
        let Some((start, bytes, count)) = rect_spans(rect, stride) else {
            return false;
        };
        (0..count).all(|index| {
            span(start, bytes, stride, index).is_some_and(|range| {
                shadow
                    .get(range.start..range.end)
                    .is_some_and(|held| frame.get(range) == Some(held))
            })
        })
    })
}

/// Copy `rect` of `frame` into a buffer's memory and its shadow.
fn copy_rect<M: ScanoutMemory>(
    slot: &mut Slot<M>,
    frame: &[u8],
    stride: usize,
    rect: &DamageRect,
) -> Result<(), String> {
    let (start, bytes, count) =
        rect_spans(rect, stride).ok_or("scanout damage rectangle overflows")?;
    for index in 0..count {
        let range = span(start, bytes, stride, index).ok_or("scanout damage span overflows")?;
        let pixels = frame
            .get(range.start..range.end)
            .ok_or("scanout damage is outside the frame")?;
        slot.memory
            .bytes_mut()
            .get_mut(range.start..range.end)
            .ok_or("scanout damage is outside the buffer")?
            .copy_from_slice(pixels);
        slot.shadow
            .get_mut(range.start..range.end)
            .ok_or("scanout damage is outside the shadow")?
            .copy_from_slice(pixels);
    }
    Ok(())
}

/// A zeroed buffer of `size` bytes, or the reason there is none. Not `vec!`,
/// which aborts the process on an allocation the kernel refused.
fn zeroed(size: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|error| format!("allocate a {size}-byte scanout frame: {error}"))?;
    bytes.resize(size, 0);
    Ok(bytes)
}

/// The card's page-flip completions, read on a thread of their own.
///
/// A second descriptor for the same open card -- `try_clone` is `dup`, so it
/// shares the open file description and with it the event queue -- which is
/// what lets a thread block in `read` on it while the runtime, behind its
/// lock, holds the backend. Blocking and unbounded, deliberately: an idle
/// screen queues no flip and should wait forever. The bound on a flip that
/// was queued and never answered is the runtime's watchdog, which does not
/// need this thread to wake.
///
/// Sharing the description means sharing its status flags. Nothing may make
/// the backend's card non-blocking: this read would answer `WouldBlock`,
/// which it reports as a failure.
pub struct FlipEvents {
    card: File,
    crtc_id: u32,
    pending: Vec<u8>,
    /// A page, because the kernel's documentation recommends one: `drm_read`
    /// never splits an event, and puts back one that does not fit and answers
    /// zero (`drm_file.c:582`), so a smaller buffer takes on a
    /// forward-progress contract this reader has no reason to accept.
    chunk: Vec<u8>,
    /// When the read that delivered `pending` returned.
    read_at: Instant,
}

/// One page-flip completion: its frame, the vblank's stamp, and when it was
/// read, which the frame clock relates to the stamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlipCompletion {
    pub frame: FrameId,
    pub vblank: crate::frame_clock::VblankStamp,
    pub read_at: Instant,
}

impl FlipEvents {
    /// Block until the next page-flip completion and name its frame.
    pub fn next(&mut self) -> Result<FlipCompletion, String> {
        loop {
            if let Some(completion) = take_completion(&mut self.pending) {
                // The one CRTC this backend drives is the only one it flips,
                // so a completion naming another is not a stale event but a
                // card this code does not understand.
                if completion.crtc_id != self.crtc_id {
                    return Err(format!(
                        "a page-flip completion named CRTC {} rather than the {} this backend \
                         drives",
                        completion.crtc_id, self.crtc_id
                    ));
                }
                return Ok(FlipCompletion {
                    frame: FrameId::from_cookie(completion.user_data),
                    vblank: crate::frame_clock::VblankStamp {
                        micros: completion.micros,
                        sequence: completion.sequence,
                    },
                    read_at: self.read_at,
                });
            }
            // Everything a whole read delivered has been parsed, and the
            // kernel never splits an event across reads, so bytes left over
            // do not frame one. Waiting for more would wait on a buffer that
            // never parses; refused instead.
            if !self.pending.is_empty() {
                return Err(format!(
                    "the card delivered {} bytes that do not frame a DRM event",
                    self.pending.len()
                ));
            }
            match (&self.card).read(&mut self.chunk) {
                Ok(0) => {
                    return Err(
                        "the DRM card returned a short read for a page-flip completion: the next \
                         event does not fit in a 4 KiB buffer"
                            .to_string(),
                    )
                }
                Ok(read) => {
                    self.read_at = Instant::now();
                    self.pending
                        .extend_from_slice(self.chunk.get(..read).unwrap_or_default());
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(format!(
                        "read a page-flip completion from the card: {error}"
                    ))
                }
            }
        }
    }
}

/// Parse `pending` up to and including its first flip completion and drop
/// what was parsed. Events that are not completions -- a vblank, a type this
/// build does not know -- are stepped over by the length they declare.
fn take_completion(pending: &mut Vec<u8>) -> Option<sys::DrmFlipCompletion> {
    let mut consumed = 0usize;
    let mut found = None;
    while let Some((length, completion)) =
        sys::parse_drm_event(pending.get(consumed..).unwrap_or_default())
    {
        consumed = consumed.saturating_add(length);
        if completion.is_some() {
            found = completion;
            break;
        }
    }
    pending.drain(..consumed.min(pending.len()));
    found
}

/// Open `path`, take mastership for good, and modeset a blank frame onto the
/// connector discovery prefers. Answers the backend, the reader for its
/// completions, and one line describing what was lit.
///
/// Mastership is dropped by `open_card` and re-taken at once. The window
/// between is two syscalls, and re-taking is permitted to a process that is
/// not root only because its descriptor was master when opened
/// (`drm_master_check_perm`'s `was_master`), which is what the seat grant of
/// the card to the compositor account relies on. Held from here to the
/// backend's drop; an error before `CardCrtc` exists needs no guard, because
/// nothing has been changed yet and closing the only descriptor gives it back.
///
/// `most` is the bytes one picture may take (`Limits::output_bytes`).
pub fn open_kms(path: &Path, most: usize) -> Result<(Kms, FlipEvents, String), String> {
    let card = open_card(path)?;
    sys::drm_set_master(&card).map_err(|error| {
        format!(
            "take DRM mastership of {}: {error} -- another process may be driving the display",
            path.display()
        )
    })?;
    // Atomic commits are the only way this backend changes the screen, and
    // the capability also lists primary and cursor planes. A virtual
    // driver lists its cursor plane only to a client that sets its hotspot;
    // every other driver refuses that capability, which changes nothing.
    sys::drm_set_client_cap(&card, sys::ClientCap::Atomic)
        .map_err(|failure| refused("enable atomic modesetting", failure))?;
    let _ = sys::drm_set_client_cap(&card, sys::ClientCap::CursorPlaneHotspot);
    // Discovery reads the mode list the kernel already has (fbcon probed it
    // at boot); it never forces a probe, which "can be slow, might cause
    // flickering and the ioctl will block" (drm_mode.h). A sink that changed
    // since is followed only once hotplug is.
    let discovery = discover(&card, most)?;
    let reset_context = reset_context(&discovery.driver, |op| sys::drm_amdgpu_ctx(&card, op))
        .map_err(|failure| refused("start the GPU reset monitor", failure))?;
    let scanout = discovery.scanout;
    let output = scanout.dimensions()?;
    let width = u32::from(scanout.mode.hdisplay);
    let height = u32::from(scanout.mode.vdisplay);
    // The frame limits at the tightest pitch the mode allows, before a byte
    // is allocated for it. The kernel's pitch is checked again once known.
    crate::framebuffer::validate_geometry(
        output.width,
        output.height,
        output.width.saturating_mul(4),
    )?;
    // Read under mastership and before anything changes: this is the state
    // the restore puts back. `GETCRTC` reports no connector routing
    // (`drm_crtc.c:543`), and the connector just selected need not be the one
    // lit: on a card with two connected sinks `crtc_for` can pick a CRTC
    // another connector is lit by, and restoring to the selected connector
    // would leave that sink dark. So the routing is read, not assumed.
    let saved = sys::drm_get_crtc(&card, scanout.crtc_id)?;
    let routed = connectors_on_crtc(&card, scanout.crtc_id)?;
    let controls = kms_controls(&card, &discovery, &routed)
        .map_err(|failure| refused("describe the CRTC for atomic commits", failure))?;
    let card: Card = Arc::new(card);
    let mode_blob = ModeBlob::create(&card, &scanout.mode)
        .map_err(|failure| refused("store the mode", failure))?;
    // The cursor plane joins the controls before anything commits, so the
    // modeset and the restore both clear it.
    let mut controls = controls;
    // A cursor plane found is cleared by both even when its images cannot
    // be had, so no image an earlier master left rides over td's frames.
    let cursor = cursor_listed(&discovery.planes, scanout.crtc_id).and_then(|control| {
        controls.cursor = Some(control);
        cursor_images(&card)
    });
    // A saved mode the kernel will not take as a blob is restored as a dark
    // CRTC, as an unreplayable saved state is.
    let saved_blob = is_restorable(&saved, controls.routed())
        .then(|| ModeBlob::create(&card, &saved.mode).ok())
        .flatten();
    let mut restore = sys::AtomicRequest::new();
    controls
        .restore(
            &mut restore,
            &saved,
            saved_blob.as_ref().map(|blob| blob.id),
        )
        .map_err(|failure| refused("build the restore", failure))?;
    let crtc = CardCrtc {
        card: Arc::clone(&card),
        reset_context,
        controls,
        mode: scanout.mode,
        mode_blob,
        restore,
        _saved_blob: saved_blob,
    };
    let (first, pitch) = ScanoutBuffer::allocate(&card, sys::FbFormat::Xrgb8888, width, height)?;
    let (second, second_pitch) =
        ScanoutBuffer::allocate(&card, sys::FbFormat::Xrgb8888, width, height)?;
    // One stride for both, because one frame is rendered at it and copied
    // into either. A driver that pitched two identical allocations
    // differently is not one this backend can drive.
    if pitch != second_pitch {
        return Err(format!(
            "two {width}x{height} dumb buffers came back at pitches {pitch} and {second_pitch}"
        ));
    }
    let stride = usize::try_from(pitch).map_err(|_| format!("pitch {pitch} is not a usize"))?;
    let fbs = (first.fb_id(), second.fb_id());
    let events = FlipEvents {
        card: card
            .try_clone()
            .map_err(|error| format!("duplicate the card descriptor for completions: {error}"))?,
        crtc_id: scanout.crtc_id,
        pending: Vec::with_capacity(sys::DRM_EVENT_VBLANK_LEN * 4),
        chunk: zeroed(4096)?,
        read_at: Instant::now(),
    };
    let mut chain = SwapChain::new(crtc, [first, second], output, stride)?;
    chain.idle = idle_sleep(&discovery.driver);
    chain.period = crate::frame_clock::mode_period(
        scanout.mode.clock,
        scanout.mode.htotal,
        scanout.mode.vtotal,
        scanout.mode.vscan,
        scanout.mode.flags,
    );
    let (mut chain, cursor) = match cursor {
        Ok((images, size)) => chain.with_cursor(images, size),
        Err(report) => (chain, report),
    };
    let overlay = match chain
        .cursor
        .as_ref()
        .and_then(|images| cursor_probe(&images.buffers, images.size))
    {
        Some(probe) if discovery.driver == "amdgpu" => controls.probe_overlay(
            &discovery.planes,
            (width, height),
            fbs.1,
            probe,
            |request| chain.crtc.test(request),
        ),
        _ => OverlayProbe::None,
    };
    if let Some(display) = chain.diagnostic_card() {
        match Live::open(&display) {
            Ok(live) => chain.live = live,
            Err(error) => eprintln!("TD-GPU-LIVE setup failed {error}"),
        }
    }
    let described = format!(
        "{} fb={},{} modeset=ok atomic=1 primary={} cursor={cursor} cursor-plane={} overlay-test={overlay}",
        discovery.describe(),
        fbs.0,
        fbs.1,
        controls.primary.id,
        PlaneId(controls.cursor.map(|control| control.plane.id))
    );
    Ok((chain, events, described))
}

/// A plane id for the KMS marker, `none` for no plane.
struct PlaneId(Option<u32>);

impl std::fmt::Display for PlaneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(id) => write!(f, "{id}"),
            None => f.write_str("none"),
        }
    }
}

/// What an atomic commit on the selected CRTC names: its own and its
/// connector's properties, the connectors the saved state routed to it,
/// the primary plane, and the overlays to keep off. Refused when the planes
/// could not be read, when the CRTC has no primary plane free for it, or
/// when a property a commit must set is missing.
fn kms_controls(
    card: &File,
    discovery: &Discovery,
    routed: &[u32],
) -> Result<KmsControls, sys::DrmFailure> {
    if let Some(failure) = discovery.planes.failure {
        return Err(failure);
    }
    let crtc_id = discovery.scanout.crtc_id;
    let primary = select_plane(&discovery.planes, PlaneKind::Primary, crtc_id).ok_or(
        sys::DrmFailure::Missing {
            property: "PRIMARY_PLANE",
        },
    )?;
    let (overlays, overlays_len) = overlays_to_clear(&discovery.planes, crtc_id)?;
    let mut controls = KmsControls {
        crtc: CrtcControl::read(card, crtc_id)?,
        connector: ConnectorControl::read(card, discovery.scanout.connector_id)?,
        routed: [NO_CONNECTOR; MAX_ROUTED_CONNECTORS],
        routed_len: 0,
        primary: PlaneControl::from_shape(&primary)?,
        cursor: None,
        overlays,
        overlays_len,
    };
    for id in routed {
        // A connector that vanished since it was listed (`ENOENT`) is not
        // routed here, as `connectors_on_crtc` itself skips one. Any other
        // failure would leave a routed connector neither detached by the
        // modeset nor routed back by the restore, so it is refused.
        let connector = match ConnectorControl::read(card, *id) {
            Ok(connector) => connector,
            Err(sys::DrmFailure::Errno { errno: ENOENT, .. }) => continue,
            Err(failure) => return Err(failure),
        };
        let slot =
            controls
                .routed
                .get_mut(controls.routed_len)
                .ok_or(sys::DrmFailure::Exceeds {
                    operation: "ROUTED_CONNECTORS",
                    reported: u64::try_from(routed.len()).unwrap_or(u64::MAX),
                    capacity: u64::try_from(MAX_ROUTED_CONNECTORS).unwrap_or(u64::MAX),
                })?;
        *slot = connector;
        controls.routed_len += 1;
    }
    Ok(controls)
}

/// The overlay planes on `crtc_id` or on none, which a modeset turns off.
/// One that lacks either property can be put on no CRTC by a commit and is
/// left alone.
fn overlays_to_clear(
    planes: &Planes,
    crtc_id: u32,
) -> Result<([OverlayControl; MAX_CRTC_PLANES], usize), sys::DrmFailure> {
    let mut overlays = [NO_OVERLAY; MAX_CRTC_PLANES];
    let mut len = 0usize;
    for plane in planes.shapes() {
        if plane.kind != PlaneKind::Overlay || (plane.crtc_id != 0 && plane.crtc_id != crtc_id) {
            continue;
        }
        let (Some(fb_id), Some(crtc)) = (
            plane.properties.get(PlaneProperty::FbId),
            plane.properties.get(PlaneProperty::CrtcId),
        ) else {
            continue;
        };
        let slot = overlays.get_mut(len).ok_or(sys::DrmFailure::Exceeds {
            operation: "OVERLAYS",
            reported: u64::try_from(planes.shapes().len()).unwrap_or(u64::MAX),
            capacity: u64::try_from(MAX_CRTC_PLANES).unwrap_or(u64::MAX),
        })?;
        *slot = OverlayControl {
            id: plane.id,
            fb_id,
            crtc_id: crtc,
        };
        len += 1;
    }
    Ok((overlays, len))
}

/// How long without input before a display on hardware sleeps.
pub const IDLE_SLEEP: Duration = Duration::from_secs(5 * 60);

/// Drivers whose CRTC off saves nothing. A virtual one's display is a
/// window on a host, not glass, and a guest watched from the host would go
/// black. A firmware framebuffer's (simpledrm and its kin, which td-vmm's
/// guests also use) cannot power its sink down at all.
const IDLE_EXEMPT_DRIVERS: &[&str] = &[
    "simpledrm",
    "efidrm",
    "vesadrm",
    "ofdrm",
    "virtio_gpu",
    "bochs-drm",
    "qxl",
    "cirrus",
    "cirrus-qemu",
    "vmwgfx",
    "vboxvideo",
    "hyperv_drm",
    "vkms",
];

/// `IDLE_SLEEP` where off saves power; an exempt display sleeps only when
/// asked.
fn idle_sleep(driver: &str) -> Option<Duration> {
    (!IDLE_EXEMPT_DRIVERS.contains(&driver)).then_some(IDLE_SLEEP)
}

/// A swap chain over ordinary memory and a CRTC that records what it was
/// asked, for tests of the chain and of the runtime driving it.
#[cfg(test)]
pub(crate) mod testing {
    pub(crate) static SNAPSHOT_PAIR: Mutex<()> = Mutex::new(());

    pub(crate) fn snapshot(index: usize) -> super::Snapshot {
        let (export, region) = sys::test_snapshot();
        let slot = super::Reserved::acquire(index, 0).unwrap();
        super::Snapshot {
            region,
            card: Arc::new(export.try_clone().unwrap()),
            export,
            bytes: 4096,
            slot,
            version: None,
        }
    }

    use super::{CursorState, Registered, ScanoutCrtc, ScanoutMemory, SwapChain};
    use crate::output::{CursorPlaneSize, OutputDimensions};
    use crate::sys;
    use std::sync::{Arc, Mutex};

    /// One commit the chain asked of its CRTC.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CrtcCall {
        /// A frame, or a cursor change alone with no `fb_id`: `cursor`
        /// is the change it carried, if any.
        Flip {
            fb_id: Option<u32>,
            cursor: Option<CursorState>,
            cookie: u64,
        },
        Set {
            fb_id: u32,
            cursor: CursorState,
        },
        Off,
        TestCursor {
            cursor: CursorState,
        },
    }

    impl CrtcCall {
        /// The cursor state this commit asked the plane for, if it named one.
        pub fn cursor(&self) -> Option<CursorState> {
            match *self {
                CrtcCall::Flip { cursor, .. } => cursor,
                CrtcCall::Set { cursor, .. } => Some(cursor),
                CrtcCall::Off => Some(CursorState::Hidden),
                CrtcCall::TestCursor { .. } => None,
            }
        }
    }

    #[derive(Default)]
    pub struct CrtcLog {
        pub reset: super::ResetState,
        pub reset_on_set: Option<super::ResetState>,
        pub recovering: bool,
        pub fail_query: bool,
        pub calls: Vec<CrtcCall>,
        pub fail_next_flip: bool,
        pub fail_next_set: bool,
        /// Refuse every flip and modeset while set.
        pub refuse_frames: bool,
        /// Refuse the next commit or test that names a cursor change.
        pub fail_next_cursor: bool,
        /// Answer the next commit naming a cursor change `EBUSY`.
        pub busy_next_cursor: bool,
    }

    pub struct RecordingCrtc(pub Arc<Mutex<CrtcLog>>);

    const REFUSED: sys::DrmFailure = sys::DrmFailure::Errno {
        operation: "CURSOR_TEST",
        errno: 22,
    };

    impl ScanoutCrtc for RecordingCrtc {
        fn poll_reset(&mut self, recovering: bool) -> Result<super::ResetState, sys::DrmFailure> {
            let mut log = self.0.lock().map_err(|_| REFUSED)?;
            log.recovering = recovering;
            if log.fail_query {
                return Err(REFUSED);
            }
            Ok(std::mem::take(&mut log.reset))
        }

        fn flip(
            &mut self,
            fb_id: Option<u32>,
            cursor: Option<CursorState>,
            cookie: u64,
        ) -> Result<(), sys::DrmFailure> {
            let mut log = self.0.lock().map_err(|_| REFUSED)?;
            if cursor.is_some() && std::mem::take(&mut log.busy_next_cursor) {
                return Err(sys::DrmFailure::Errno {
                    operation: "CURSOR_BUSY",
                    errno: 16,
                });
            }
            if cursor.is_some() && std::mem::take(&mut log.fail_next_cursor) {
                return Err(REFUSED);
            }
            if log.refuse_frames || std::mem::take(&mut log.fail_next_flip) {
                return Err(sys::DrmFailure::Errno {
                    operation: "FLIP_TEST",
                    errno: 16,
                });
            }
            log.calls.push(CrtcCall::Flip {
                fb_id,
                cursor,
                cookie,
            });
            Ok(())
        }

        fn set(&mut self, fb_id: u32, cursor: CursorState) -> Result<(), String> {
            let mut log = self.0.lock().map_err(|_| "crtc log poisoned")?;
            if let Some(reset) = log.reset_on_set.take() {
                log.reset = reset;
            }
            if log.refuse_frames || std::mem::take(&mut log.fail_next_set) {
                return Err("injected modeset failure".into());
            }
            log.calls.push(CrtcCall::Set { fb_id, cursor });
            Ok(())
        }

        fn off(&mut self) -> Result<(), String> {
            let mut log = self.0.lock().map_err(|_| "crtc log poisoned")?;
            log.calls.push(CrtcCall::Off);
            Ok(())
        }

        fn test_cursor(&mut self, cursor: CursorState) -> Result<(), sys::DrmFailure> {
            let mut log = self.0.lock().map_err(|_| REFUSED)?;
            if std::mem::take(&mut log.fail_next_cursor) {
                return Err(REFUSED);
            }
            log.calls.push(CrtcCall::TestCursor { cursor });
            Ok(())
        }
    }

    /// A buffer's bytes, in ordinary memory.
    pub struct TestMemory {
        fb_id: u32,
        view: Vec<u8>,
    }

    impl ScanoutMemory for TestMemory {
        fn bytes_mut(&mut self) -> &mut [u8] {
            &mut self.view
        }
        fn completed_bytes(&self) -> &[u8] {
            &self.view
        }
        fn submit_to(
            &self,
            _ctx: u32,
            output: &Self,
            bytes: u32,
            _sources: [u32; 4],
        ) -> Result<u64, td_gpu::frames::Failure> {
            assert_eq!(self.fb_id, 0);
            assert!(bytes > 0 && bytes <= 4096 && bytes.is_multiple_of(256));
            Ok(u64::from(output.fb_id))
        }
        fn poll_job(&self, ctx: u32, _job: super::ComputeJob) -> td_gpu::frames::Poll {
            match ctx {
                0 => td_gpu::frames::Poll::Signalled,
                1 => td_gpu::frames::Poll::Busy,
                _ => td_gpu::frames::Poll::Failed,
            }
        }
    }

    impl Registered for TestMemory {
        fn fb_id(&self) -> u32 {
            self.fb_id
        }
    }

    pub type TestChain = SwapChain<RecordingCrtc, TestMemory>;

    pub fn live_chain() -> (TestChain, Arc<Mutex<CrtcLog>>) {
        let (mut chain, log) = chain_with_cursor(160, 160, 4);
        let bytes = 160 * 160 * 4;
        chain.live = Some(super::Live {
            snapshots: std::array::from_fn(|_| None),
            pair: super::ComputePair {
                first: memory(61, bytes),
                second: memory(62, bytes),
            },
            arena: memory(0, 8192 + 2 * bytes),
            ctx: 0,
            frames: td_gpu::frames::Frames::default(),
            resident: crate::gpu::Resident::default(),
            repairs: crate::gpu::Repairs::new(160, 160),
            late: None,
            target: (160, 160, 640),
            stats: crate::gpu::Stats::default(),
            disabled: false,
        });
        (chain, log)
    }

    /// `bytes` of `0xee`, registered as `fb_id`: a cursor image's buffer.
    pub fn memory(fb_id: u32, bytes: usize) -> TestMemory {
        TestMemory {
            fb_id,
            view: vec![0xee; bytes],
        }
    }

    /// A chain at `width`x`height`, its buffers pre-filled with `0xee` so a
    /// copy that skipped a row is visible, and the log its CRTC writes.
    pub fn chain(width: usize, height: usize) -> (TestChain, Arc<Mutex<CrtcLog>>) {
        padded_chain(width, height, 0, 0)
    }

    /// `chain`'s, with `pad` bytes after each row and buffers `tail` bytes
    /// longer than the frame, as a dumb buffer's pitch and size may be.
    pub fn padded_chain(
        width: usize,
        height: usize,
        pad: usize,
        tail: usize,
    ) -> (TestChain, Arc<Mutex<CrtcLog>>) {
        let stride = width * 4 + pad;
        let log = Arc::new(Mutex::new(CrtcLog::default()));
        let memory = |fb_id| TestMemory {
            fb_id,
            view: vec![0xee; stride * height + tail],
        };
        let output = OutputDimensions { width, height };
        let chain = SwapChain::new(
            RecordingCrtc(Arc::clone(&log)),
            [memory(41), memory(42)],
            output,
            stride,
        )
        .unwrap();
        (chain, log)
    }

    /// `chain`'s, with a `side`x`side` cursor plane whose images
    /// (framebuffers 51 and 52) are pre-filled with `0xee`. The probe's
    /// test is cleared from the log.
    pub fn chain_with_cursor(
        width: usize,
        height: usize,
        side: usize,
    ) -> (TestChain, Arc<Mutex<CrtcLog>>) {
        let (chain, log) = chain(width, height);
        let size = CursorPlaneSize {
            width: side,
            height: side,
        };
        let bytes = side * side * 4;
        let (chain, report) = chain.with_cursor([memory(51, bytes), memory(52, bytes)], size);
        assert_eq!(report, super::CursorReport::Plane(size));
        log.lock().unwrap().calls.clear();
        (chain, log)
    }

    impl TestChain {
        /// The chain on a mode refreshing every `period`.
        pub fn with_period(mut self, period: std::time::Duration) -> Self {
            self.period = Some(period);
            self
        }

        /// The bytes buffer `index` holds.
        pub fn buffer(&self, index: usize) -> &[u8] {
            &self.buffers[index].memory.view
        }

        /// What the chain believes buffer `index` holds, unless it is stale.
        pub fn shadow(&self, index: usize) -> Option<&[u8]> {
            let slot = &self.buffers[index];
            (!slot.stale).then_some(&slot.shadow[..])
        }

        /// The bytes cursor image `index` holds.
        pub fn cursor_buffer(&self, index: usize) -> &[u8] {
            &self.cursor.as_ref().unwrap().buffers[index].view
        }

        pub fn front_index(&self) -> usize {
            self.front
        }

        /// The frame last rendered, before any copy.
        pub fn frame(&self) -> &[u8] {
            &self.frame
        }
    }
}

/// Host integration only. The owner keeps both framebuffer registrations
/// and the corresponding compute mappings alive for the whole session.
#[cfg(test)]
mod compute {
    use super::*;
    use crate::gpu::{Client, Output as ComputeOutput, Scratch};
    use td_gpu::frames::{Action, Failure, Flip, Job, Poll, Slot as ComputeSlot};

    struct Display<C, M, const N: usize> {
        chain: SwapChain<C, M>,
        compute: ComputeOutput<N>,
        eligible: Option<Job>,
        pair: ComputePair<M>,
    }

    impl<C: ScanoutCrtc + 'static, M: ScanoutMemory + 'static, const N: usize> Display<C, M, N> {
        fn commit_cursor(&mut self) -> Option<FrameId> {
            if self.compute.rendering() && self.eligible.is_some() {
                return None;
            }
            if self.chain.shown {
                return self.chain.commit_cursor();
            }
            let front = self.compute.idle_front()?;
            self.chain.cursor_change()?;
            self.chain
                .enqueue(None, Primary::ComputeCursor(front))
                .ok()?
        }

        /// A cursor commit never flips the compute slots. Restore the
        /// same primary, or require CPU displacement if it was invalidated.
        fn recover_cursor(&mut self, frame: FrameId) -> Result<(), String> {
            let queued = self.chain.queued_for(frame)?;
            let Primary::ComputeCursor(front) = queued.buffer else {
                return Err("expected a cursor commit over compute".into());
            };
            if self.compute.idle_front() != Some(front) {
                return Err("compute front invalidated".into());
            }
            let fb = self.pair.fb_id(front);
            let cursor = self.chain.set_with_cursor(fb, queued.cursor)?;
            self.chain.queued = None;
            if let Some(images) = self.chain.cursor.as_mut() {
                images.glass = cursor;
            }
            Ok(())
        }

        fn render(
            &mut self,
            clients: &[Client<'_>],
            scratch: Scratch<'_>,
            send: impl FnOnce(ComputeSlot, &[u32]) -> Result<u64, Failure>,
        ) -> Result<Job, Action> {
            if self.chain.dark || self.chain.unfolded || self.chain.queued.is_some() {
                return Err(Action::Ignore);
            }
            let job = self.compute.render(clients, scratch, send)?;
            self.eligible = Some(job);
            Ok(job)
        }

        fn fallback(&mut self, paint: impl FnOnce(FrameTarget<'_>)) -> Result<Submission, String> {
            if self.chain.queued.is_some() {
                return Err("a display commit is pending".into());
            }
            // An older completion cannot replace this paint even if it
            // arrives after the CPU flip has already retired.
            self.eligible = None;
            self.compute.record(Damage::Whole);
            paint(self.chain.begin_frame(Damage::Whole)?);
            let submission = self.chain.present()?;
            // Damage::Whole cannot settle without changing the primary.
            if submission == Submission::Presented {
                self.compute.cpu_presented();
            }
            Ok(submission)
        }

        fn poll(
            &mut self,
            job: Job,
            poll: Poll,
            late: bool,
            draw: impl FnOnce(ComputeSlot) -> Result<DamageRegion, Failure>,
        ) -> (Action, Option<FrameId>) {
            let chain = &mut self.chain;
            let missed = late || self.eligible != Some(job);
            let mut pending = None;
            let action = self.compute.poll(job, poll, missed, |slot| {
                if chain.queued.is_some() || chain.dark || chain.unfolded {
                    return Err(Failure::Refused);
                }
                let fb = self.pair.fb_id(slot);
                let touched = draw(slot)?;
                let primary = Primary::Compute(job);
                let cursor = chain
                    .cursor_change()
                    .unwrap_or_else(|| chain.cursor_glass());
                match chain.enqueue(Some(fb), primary) {
                    Ok(Some(frame)) => {
                        pending = Some(frame);
                        Ok((Flip::Queued, touched))
                    }
                    Ok(None) => Err(Failure::Refused),
                    Err(_) => {
                        // The queue error has lost its errno. Reserve the cookie
                        // and require blocking displacement before CPU reuse.
                        let frame = chain.next;
                        chain.next = frame.next();
                        pending = Some(frame);
                        chain.queued = Some(Queued {
                            frame,
                            buffer: primary,
                            cursor,
                        });
                        Err(Failure::Uncertain)
                    }
                }
            });
            (action, pending)
        }

        fn complete(&mut self, frame: FrameId) -> Result<(), String> {
            let chain = &mut self.chain;
            let queued = chain.queued_for(frame)?;
            match queued.buffer {
                Primary::Cpu(index) => {
                    let changed_primary = index != chain.front;
                    chain.frame_presented(frame)?;
                    if changed_primary {
                        self.compute.cpu_presented();
                    }
                    return Ok(());
                }
                Primary::Compute(job) if self.compute.flipped(job) => {}
                Primary::ComputeCursor(slot) if self.compute.idle_front() == Some(slot) => {}
                _ => return Err("compute flip is no longer eligible".into()),
            }
            chain.queued = None;
            if let Some(images) = chain.cursor.as_mut() {
                images.glass = queued.cursor;
            }
            // Neither dumb shadow describes this frame. Do not let an
            // identical CPU frame skip the next primary commit.
            chain.shown = false;
            chain.force = true;
            for buffer in &mut chain.buffers {
                buffer.stale = true;
            }
            Ok(())
        }

        /// Replace a stalled or reset compute flip with a fresh CPU frame.
        /// A failed readback can mean the modeset took. Freeze the replacement
        /// before issuing it and retry just the modeset, never the paint.
        fn displace(
            &mut self,
            frame: FrameId,
            paint: impl FnOnce(FrameTarget<'_>),
        ) -> Result<(), String> {
            let chain = &mut self.chain;
            let queued = chain.queued_for(frame)?;
            let back = match queued.buffer {
                Primary::Cpu(_) => return Err("CPU flip has its own recovery".into()),
                Primary::Replacing(index) => index,
                Primary::Compute(_) | Primary::ComputeCursor(_) => {
                    self.compute.record(Damage::Whole);
                    chain.hide_cursor();
                    paint(chain.begin_frame(Damage::Whole)?);
                    let back = chain.copy_to_back()?;
                    chain.queued = Some(Queued {
                        buffer: Primary::Replacing(back),
                        ..queued
                    });
                    back
                }
            };
            let fb = chain.fb_id(back)?;
            chain.set_with_cursor(fb, CursorState::Hidden)?;
            self.compute.cpu_presented();
            chain.queued = None;
            chain.front = back;
            chain.shown = chain.buffers.get(back).is_some_and(|slot| !slot.stale);
            chain.force = !chain.shown;
            chain.unfolded = false;
            if let Some(images) = chain.cursor.as_mut() {
                images.glass = CursorState::Hidden;
            }
            Ok(())
        }
    }

    mod tests {
        use super::super::testing::{
            chain_with_cursor, CrtcCall, CrtcLog, RecordingCrtc, TestMemory,
        };
        use super::*;
        use std::sync::{Arc, Mutex};
        use td_gpu::{
            frames::Reset,
            scene::{Scene, Step},
            Chip, Target,
        };

        type Screen = Display<RecordingCrtc, TestMemory, 0>;
        fn screen() -> (Screen, Arc<Mutex<CrtcLog>>) {
            let (chain, log) = chain_with_cursor(64, 32, 4);
            let output = Target {
                base: 65536,
                bytes: 8192,
                pitch: 256,
                width: 64,
                height: 32,
            };
            let compute = ComputeOutput::new(
                Scene {
                    chip: Chip::Gfx1103,
                    programs: 4096,
                    output,
                    background: [1, 2, 3],
                },
                Target {
                    base: 131072,
                    ..output
                },
            )
            .unwrap();
            (
                Display {
                    chain,
                    compute,
                    eligible: None,
                    pair: ComputePair {
                        first: testing::memory(61, 8192),
                        second: testing::memory(62, 8192),
                    },
                },
                log,
            )
        }

        fn send(display: &mut Screen) -> Result<Job, Action> {
            display.compute.record(Damage::Whole);
            display.render(
                &[],
                Scratch {
                    layers: &mut [],
                    steps: &mut [Step::Unused],
                    commands: &mut [0; 64],
                },
                |_, words| {
                    assert_eq!(words.len(), 64);
                    Ok(9)
                },
            )
        }

        fn no_draw(_: ComputeSlot) -> Result<DamageRegion, Failure> {
            panic!()
        }

        fn queue(display: &mut Screen, job: Job) -> FrameId {
            let (action, id) =
                display.poll(job, Poll::Signalled, false, |_| Ok(DamageRegion::default()));
            assert_eq!(action, Action::Display(Flip::Queued));
            id.unwrap()
        }

        fn stage_cursor(display: &mut Screen) {
            let cursor = CursorImage {
                pixels: &[255; 4],
                width: 1,
                height: 1,
                opaque: true,
                hotspot: (0, 0),
            };
            display.chain.show_cursor(cursor, (2, 3)).unwrap();
        }

        #[test]
        fn cursor_only_flips_preserve_either_compute_front() {
            let (mut display, log) = screen();
            for fb in [61, 62] {
                let job = send(&mut display).unwrap();
                stage_cursor(&mut display);
                assert_eq!(display.commit_cursor(), None);
                let id = queue(&mut display, job);
                display.complete(id).unwrap();
                display.chain.move_cursor((7, 9)).unwrap();
                log.lock().unwrap().busy_next_cursor = true;
                assert_eq!(display.commit_cursor(), None);
                let motion = display.commit_cursor().unwrap();
                assert_eq!(motion, id.next());
                assert_eq!(send(&mut display), Err(Action::Ignore));
                assert!(display.complete(id).is_err());
                assert!(matches!(
                    log.lock().unwrap().calls.last(),
                    Some(CrtcCall::Flip {
                        fb_id: None,
                        cursor: Some(CursorState::Shown { x: 7, y: 9, .. }),
                        ..
                    })
                ));
                display.chain.hide_cursor();
                display.complete(motion).unwrap();
                assert!(!display.chain.cursor_settled());
                let hide = display.commit_cursor().unwrap();
                log.lock().unwrap().fail_next_set = true;
                assert!(display.recover_cursor(hide).is_err());
                assert!(display.recover_cursor(motion).is_err());
                display.recover_cursor(hide).unwrap();
                assert_eq!(
                    log.lock().unwrap().calls.last(),
                    Some(&CrtcCall::Set {
                        fb_id: fb,
                        cursor: CursorState::Hidden
                    })
                );
                assert!(display.complete(hide).is_err());
                assert_eq!(display.compute.idle_front(), Some(job.slot()));
                assert!(display.chain.cursor_settled());
                assert!(display.chain.completed().is_none());
            }
        }

        #[test]
        fn abandoned_compute_work_cannot_block_cursor_motion_on_cpu() {
            for reset in [true, false] {
                let (mut display, _) = screen();
                let job = send(&mut display).unwrap();
                stage_cursor(&mut display);
                assert_eq!(display.commit_cursor(), None);
                if reset {
                    assert_eq!(display.compute.reset(Reset::Guilty), Action::Disabled);
                } else {
                    assert_eq!(display.compute.disable(), Action::Disabled);
                }
                assert_eq!(
                    display.poll(job, Poll::Signalled, false, no_draw),
                    (Action::Ignore, None)
                );
                let frame = display.commit_cursor().unwrap();
                display.complete(frame).unwrap();
                assert!(display.chain.cursor_settled());
                assert!(display.chain.completed().is_some());
            }
        }

        #[test]
        fn restoring_a_visible_compute_cursor_can_abandon_the_plane() {
            for fail in [false, true] {
                let (mut display, log) = screen();
                let job = send(&mut display).unwrap();
                let id = queue(&mut display, job);
                display.complete(id).unwrap();
                stage_cursor(&mut display);
                let motion = display.commit_cursor().unwrap();
                log.lock().unwrap().fail_next_set = fail;
                display.recover_cursor(motion).unwrap();
                assert_eq!(display.chain.take_cursor_fault().is_some(), fail);
                let glass = display.chain.cursor_glass();
                assert_eq!(glass == CursorState::Hidden, fail);
                assert_eq!(
                    log.lock().unwrap().calls.last(),
                    Some(&CrtcCall::Set {
                        fb_id: 61,
                        cursor: glass
                    })
                );
                assert_eq!(display.compute.idle_front(), Some(job.slot()));
                if !fail {
                    display.chain.move_cursor((4, 5)).unwrap();
                    log.lock().unwrap().fail_next_cursor = true;
                    assert_eq!(display.commit_cursor(), None);
                    assert!(display.chain.take_cursor_fault().is_some());
                    let clear = display.commit_cursor().unwrap();
                    display.complete(clear).unwrap();
                    assert_eq!(display.chain.cursor_glass(), CursorState::Hidden);
                }
                assert!(matches!(
                    display.compute.reset(Reset::Innocent),
                    Action::Recover(_)
                ));
                assert_eq!(display.commit_cursor(), None);
            }
        }

        #[test]
        fn a_reset_during_cursor_motion_requires_cpu_displacement() {
            let (mut display, log) = screen();
            let job = send(&mut display).unwrap();
            let id = queue(&mut display, job);
            display.complete(id).unwrap();
            stage_cursor(&mut display);
            let motion = display.commit_cursor().unwrap();
            assert!(matches!(
                display.compute.reset(Reset::Innocent),
                Action::Recover(_)
            ));
            assert!(display.complete(motion).is_err());
            assert!(display.recover_cursor(motion).is_err());
            display
                .displace(motion, |frame| frame.pixels.fill(4))
                .unwrap();
            assert!(display.chain.completed().is_some());
            assert!(matches!(
                log.lock().unwrap().calls.last(),
                Some(CrtcCall::Set {
                    fb_id: 42,
                    cursor: CursorState::Hidden
                })
            ));
            assert!(display.complete(motion).is_err());
        }

        #[test]
        fn flip_cookie_and_slot_retire_together_before_cpu_fallback() {
            let (mut display, log) = screen();
            stage_cursor(&mut display);
            let job = send(&mut display).unwrap();
            assert_eq!(
                display.poll(job, Poll::Busy, false, no_draw),
                (Action::Wait, None)
            );
            let (action, id) = display.poll(job, Poll::Signalled, false, |slot| {
                assert_eq!(slot, ComputeSlot::First);
                assert!(log.lock().unwrap().calls.is_empty());
                Ok(DamageRegion::default())
            });
            assert_eq!(action, Action::Display(Flip::Queued));
            let first = id.unwrap();
            assert_eq!(first, FIRST_FLIP);
            assert!(matches!(log.lock().unwrap().calls.as_slice(),
                [CrtcCall::Flip{fb_id:Some(61),cursor:Some(CursorState::Shown{..}),cookie}] if *cookie==first.cookie()));
            assert!(display.chain.sleep_display().is_err());
            assert!(display.chain.present().is_err());
            assert!(display.chain.frame_presented(first).is_err());
            assert!(display.chain.recover_stalled_frame(first).is_err());
            assert!(display.complete(first.next()).is_err());
            assert_eq!(send(&mut display), Err(Action::Ignore));
            display.complete(first).unwrap();
            assert!(display.chain.cursor_settled());
            assert!(display.chain.completed().is_none());
            let next = send(&mut display).unwrap();
            assert_eq!(next.slot(), ComputeSlot::Second);
            let second = queue(&mut display, next);
            assert_eq!(second, first.next());
            assert!(display.complete(first).is_err());
            display.complete(second).unwrap();
            let job = send(&mut display).unwrap();
            // Even identical CPU bytes need a primary commit after compute.
            let Submission::Queued(fallback) =
                display.fallback(|frame| frame.pixels.fill(0)).unwrap()
            else {
                panic!()
            };
            assert_eq!(fallback, second.next());
            assert_eq!(send(&mut display), Err(Action::Ignore));
            display.complete(fallback).unwrap();
            assert_eq!(
                display.poll(job, Poll::Signalled, false, no_draw),
                (Action::Retired, None)
            );
            assert!(display.chain.completed().is_some());
            assert!(matches!(log.lock().unwrap().calls.as_slice(),[
                _,CrtcCall::Flip{fb_id:Some(62),..},CrtcCall::Flip{fb_id:Some(42),cookie,..}
            ] if *cookie==fallback.cookie()));
            assert_eq!(send(&mut display).unwrap().slot(), ComputeSlot::First);
        }

        #[test]
        fn reset_and_failed_displacement_keep_the_replacement_immutable() {
            for again in [false, true] {
                let (mut display, log) = screen();
                let job = send(&mut display).unwrap();
                let id = queue(&mut display, job);
                let Action::Recover(mut token) = display.compute.reset(Reset::Innocent) else {
                    panic!()
                };
                assert!(display.complete(id).is_err());
                log.lock().unwrap().fail_next_set = true;
                assert!(display.displace(id, |frame| frame.pixels.fill(7)).is_err());
                assert!(display.chain.completed().is_none());
                assert!(display.complete(id).is_err());
                assert_eq!(send(&mut display), Err(Action::Ignore));
                if again {
                    log.lock().unwrap().reset = ResetState::Repaint;
                    assert_eq!(display.chain.poll_reset(true).unwrap(), ResetState::Repaint);
                    let Action::Recover(new) = display.compute.reset(Reset::Innocent) else {
                        panic!()
                    };
                    token = new;
                }
                display.displace(id, |_| panic!()).unwrap();
                assert!(display.complete(id).is_err());
                assert!(display.chain.buffer(1).iter().all(|&p| p == 7));
                assert!(matches!(
                    log.lock().unwrap().calls.last(),
                    Some(CrtcCall::Set {
                        fb_id: 42,
                        cursor: CursorState::Hidden
                    })
                ));
                if again {
                    assert!(display.chain.completed().is_none());
                    let Submission::Queued(fresh) =
                        display.fallback(|frame| frame.pixels.fill(8)).unwrap()
                    else {
                        panic!()
                    };
                    display.complete(fresh).unwrap();
                }
                assert!(display
                    .chain
                    .completed()
                    .unwrap()
                    .pixels
                    .iter()
                    .all(|&p| p == if again { 8 } else { 7 }));
                assert!(display.compute.retired_onto_cpu(token));
                assert!(display.compute.rebuilt(token));
                assert_eq!(send(&mut display).unwrap().slot(), ComputeSlot::First);
            }
        }

        #[test]
        fn stalled_flip_and_wake_release_only_the_displaced_primary() {
            let (mut display, _) = screen();
            let job = send(&mut display).unwrap();
            let id = queue(&mut display, job);
            display.displace(id, |frame| frame.pixels.fill(8)).unwrap();
            assert!(display.complete(id).is_err());
            let job = send(&mut display).unwrap();
            let id = queue(&mut display, job);
            display.complete(id).unwrap();
            let job = send(&mut display).unwrap();
            assert!(display.chain.sleep_display().unwrap());
            assert_eq!(
                display.fallback(|frame| frame.pixels.fill(1)).unwrap(),
                Submission::Presented
            );
            assert_eq!(
                display.poll(job, Poll::Signalled, false, no_draw),
                (Action::Retired, None)
            );
            assert_eq!(send(&mut display).unwrap().slot(), ComputeSlot::First);
        }

        #[test]
        fn dark_late_and_uncertain_results_never_publish_a_compute_frame() {
            for cursor in [false, true] {
                let (mut display, log) = screen();
                let job = send(&mut display).unwrap();
                assert_eq!(
                    display.poll(job, Poll::Busy, true, no_draw),
                    (Action::Late, None)
                );
                assert_eq!(
                    display.poll(job, Poll::Signalled, false, no_draw),
                    (Action::Retired, None)
                );
                let job = send(&mut display).unwrap();
                assert!(display.chain.sleep_display().unwrap());
                assert_eq!(
                    display.poll(job, Poll::Signalled, false, no_draw),
                    (Action::Cpu, None)
                );
                assert_eq!(
                    display.fallback(|frame| frame.pixels.fill(1)).unwrap(),
                    Submission::Presented
                );
                if cursor {
                    stage_cursor(&mut display);
                }
                let job = send(&mut display).unwrap();
                log.lock().unwrap().fail_next_flip = true;
                let (action, id) =
                    display.poll(job, Poll::Signalled, false, |_| Ok(DamageRegion::default()));
                assert_eq!(action, Action::Disabled);
                let id = id.unwrap();
                assert!(display.complete(id).is_err());
                assert!(display.chain.present().is_err());
                display.displace(id, |frame| frame.pixels.fill(3)).unwrap();
                assert!(display.complete(id).is_err());
                assert_eq!(send(&mut display), Err(Action::Disabled));
                assert!(log
                    .lock()
                    .unwrap()
                    .calls
                    .iter()
                    .all(|c| !matches!(c, CrtcCall::Flip { .. })));
            }
            let (mut display, _) = screen();
            let job = send(&mut display).unwrap();
            assert_eq!(
                display.poll(job, Poll::Failed, false, no_draw),
                (Action::Disabled, None)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `IN_FORMATS` blob as `drm_plane.c` lays it out: header, formats,
    /// then 24-byte modifier records of (mask, offset, pad, modifier).
    fn in_formats_blob(formats: &[u32], records: &[(u64, u32, u64)]) -> Vec<u8> {
        let formats_offset = 24u32;
        let formats_len = u32::try_from(formats.len() * 4).unwrap();
        // `ALIGN(formats_offset + formats_size, 8)`, as `drm_plane.c` does.
        let modifiers_offset = (formats_offset + formats_len).next_multiple_of(8);
        let mut blob = Vec::new();
        for word in [
            1u32,
            0,
            u32::try_from(formats.len()).unwrap(),
            formats_offset,
            u32::try_from(records.len()).unwrap(),
            modifiers_offset,
        ] {
            blob.extend_from_slice(&word.to_le_bytes());
        }
        for format in formats {
            blob.extend_from_slice(&format.to_le_bytes());
        }
        blob.resize(usize::try_from(modifiers_offset).unwrap(), 0);
        for (mask, offset, modifier) in records {
            blob.extend_from_slice(&mask.to_le_bytes());
            blob.extend_from_slice(&offset.to_le_bytes());
            blob.extend_from_slice(&0u32.to_le_bytes());
            blob.extend_from_slice(&modifier.to_le_bytes());
        }
        blob
    }

    /// An odd format count leaves the kernel's 4-byte gap before the
    /// modifiers; the parser follows the header's offset across it.
    #[test]
    fn in_formats_follows_the_aligned_modifier_offset() {
        let blob = in_formats_blob(&[1, 2, 3], &[(0b111, 0, 0)]);
        assert_eq!(blob.get(20..24), Some(&40u32.to_le_bytes()[..]));
        assert_eq!(in_formats_pairs(&blob).unwrap().count, 3);
    }

    #[test]
    fn in_formats_counts_each_admitted_pair() {
        // Three formats; LINEAR (0) takes all three, a tiled modifier two.
        let blob = in_formats_blob(
            &[1, 2, 3],
            &[(0b111, 0, 0), (0b101, 0, 0x0200_0000_0000_0001)],
        );
        assert_eq!(in_formats_pairs(&blob).unwrap().count, 5);
        assert_eq!(
            in_formats_pairs(&in_formats_blob(&[1], &[])),
            Some(PlaneFormats::default())
        );
    }

    #[test]
    fn linear_formats_require_the_exact_format_and_modifier_pair() {
        let mut formats = [0; 66];
        formats[0] = DRM_FORMAT_XRGB8888.value();
        formats[65] = DRM_FORMAT_ARGB8888.value();
        let parse = |records| in_formats_pairs(&in_formats_blob(&formats, records)).unwrap();
        assert_eq!(
            parse(&[(1, 0, 1 << 32), (0b10, 64, 0)]),
            PlaneFormats {
                count: 2,
                linear_xrgb: false,
                linear_argb: true
            }
        );
        assert_eq!(
            parse(&[(1, 0, 0), (1 << 63, 2, 0)]),
            PlaneFormats {
                count: 2,
                linear_xrgb: true,
                linear_argb: true
            }
        );
        assert_eq!(
            parse(&[(0b10, 0, 0), (1, 65, 1)]),
            PlaneFormats {
                count: 2,
                ..PlaneFormats::default()
            }
        );
    }

    /// A mask bit past the listed formats names nothing, and a record whose
    /// offset starts past them admits nothing.
    #[test]
    fn in_formats_ignores_bits_past_the_listed_formats() {
        let blob = in_formats_blob(&[1, 2], &[(u64::MAX, 0, 0), (u64::MAX, 5, 0)]);
        assert_eq!(in_formats_pairs(&blob).unwrap().count, 2);
    }

    #[test]
    fn a_malformed_in_formats_blob_is_refused() {
        let blob = in_formats_blob(&[1, 2], &[(0b11, 0, 0)]);
        assert_eq!(in_formats_pairs(blob.get(..23).unwrap()), None);
        assert_eq!(in_formats_pairs(blob.get(..blob.len() - 1).unwrap()), None);
        let mut version = blob.clone();
        version[0] = 2;
        assert_eq!(in_formats_pairs(&version), None);
        let mut past = blob.clone();
        past[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(in_formats_pairs(&past), None);
        for (at, value) in [(4, 1u32), (12, 8), (20, 8), (20, 24), (12, 28)] {
            let mut invalid = blob.clone();
            invalid[at..at + 4].copy_from_slice(&value.to_le_bytes());
            assert_eq!(in_formats_pairs(&invalid), None);
        }
    }

    #[test]
    fn planes_describe_as_one_whitespace_free_field() {
        let mut planes = Planes {
            shapes: [NO_PLANE; MAX_CRTC_PLANES],
            len: 3,
            failure: None,
        };
        planes.shapes[0] = PlaneShape {
            id: 31,
            kind: PlaneKind::Primary,
            formats: 12,
            modifier_pairs: ModifierPairs::Known(PlaneFormats {
                count: 24,
                linear_xrgb: true,
                linear_argb: true,
            }),
            zpos: Some((0, 0)),
            ..NO_PLANE
        };
        planes.shapes[1] = PlaneShape {
            id: 33,
            kind: PlaneKind::Cursor,
            formats: 1,
            modifier_pairs: ModifierPairs::Absent,
            zpos: None,
            ..NO_PLANE
        };
        planes.shapes[2] = PlaneShape {
            id: 35,
            kind: PlaneKind::Overlay,
            formats: 2,
            modifier_pairs: ModifierPairs::Unreadable,
            zpos: Some((1, 254)),
            ..NO_PLANE
        };
        assert_eq!(
            planes.to_string(),
            "31/primary/f12/p24+XR24+AR24/z0-0,33/cursor/f1/p-/z-,35/overlay/f2/p?/z1-254"
        );
        let none = Planes { len: 0, ..planes };
        assert_eq!(none.to_string(), "none");
        let failed = Planes::failed(sys::DrmFailure::Errno {
            operation: "GETPLANE",
            errno: 22,
        });
        assert_eq!(failed.to_string(), "unavailable/GETPLANE/errno22");
    }

    /// The mask is over CRTC INDEXES; an index past its bits is unusable,
    /// not a shift overflow.
    #[test]
    fn a_plane_is_usable_only_on_the_crtc_indexes_its_mask_names() {
        assert!(usable_on(0b0101, 0));
        assert!(!usable_on(0b0101, 1));
        assert!(usable_on(0b0101, 2));
        assert!(usable_on(u32::MAX, 31));
        assert!(!usable_on(u32::MAX, 32));
        assert!(!usable_on(u32::MAX, usize::MAX));
    }

    #[test]
    fn each_property_contributes_only_what_its_name_and_type_say() {
        let range = sys::DRM_MODE_PROP_RANGE;
        let type_property = sys::DrmProperty::for_test("type", 8, 3);
        assert_eq!(
            classify(&type_property, 1, None),
            PropertyUse::Kind(PlaneKind::Primary)
        );
        let zpos = sys::DrmProperty::for_test("zpos", range, 2);
        assert_eq!(
            classify(&zpos, 3, Some(&[1, 254])),
            PropertyUse::Zpos(1, 254)
        );
        // A zpos whose bounds were not read whole, or that is not a range,
        // says nothing about its bounds.
        assert_eq!(classify(&zpos, 3, None), PropertyUse::Ignored);
        assert_eq!(classify(&zpos, 3, Some(&[1])), PropertyUse::Ignored);
        let enum_zpos = sys::DrmProperty::for_test("zpos", 8, 2);
        assert_eq!(
            classify(&enum_zpos, 3, Some(&[1, 254])),
            PropertyUse::Ignored
        );
        let in_formats = sys::DrmProperty::for_test("IN_FORMATS", 16, 0);
        assert_eq!(classify(&in_formats, 77, None), PropertyUse::InFormats(77));
        assert_eq!(
            classify(&in_formats, u64::from(u32::MAX) + 1, None),
            PropertyUse::Ignored
        );
        let other = sys::DrmProperty::for_test("rotation", 32, 6);
        assert_eq!(classify(&other, 1, None), PropertyUse::Ignored);
        // Each placement property by its whole name, and nothing that only
        // shares a prefix with one.
        for (control, name) in PLANE_PROPERTY_NAMES {
            let property = sys::DrmProperty::for_test(name, 0, 0);
            assert_eq!(classify(&property, 0, None), PropertyUse::Control(control));
        }
        let prefixed = sys::DrmProperty::for_test("CRTC_ID_EXTRA", 0, 0);
        assert_eq!(classify(&prefixed, 0, None), PropertyUse::Ignored);
    }

    /// A property listing more values than were offered is reported, and its
    /// values are not believed.
    #[test]
    fn a_long_value_list_is_not_read_as_bounds() {
        let property = sys::DrmProperty::for_test("zpos", sys::DRM_MODE_PROP_RANGE, 20);
        let storage = [1u64; MAX_PROPERTY_VALUES];
        assert_eq!(property.values(&storage), None);
        let short = sys::DrmProperty::for_test("zpos", sys::DRM_MODE_PROP_RANGE, 2);
        assert_eq!(short.values(&storage), Some(&[1u64, 1][..]));
    }

    #[test]
    fn a_plane_past_the_fixed_storage_is_refused() {
        let mut planes = Planes::empty();
        for id in 0..MAX_CRTC_PLANES {
            let id = u32::try_from(id).unwrap();
            planes.add(PlaneShape { id, ..NO_PLANE }).unwrap();
        }
        assert_eq!(
            planes.add(NO_PLANE),
            Err(sys::DrmFailure::Exceeds {
                operation: "CRTC_PLANES",
                reported: 17,
                capacity: 16,
            })
        );
        assert_eq!(planes.shapes().len(), MAX_CRTC_PLANES);
    }

    /// The KMS report carries the plane field the boot check reads.
    #[test]
    fn discovery_describes_its_planes_as_one_field() {
        let mut planes = Planes::empty();
        planes
            .add(PlaneShape {
                id: 32,
                kind: PlaneKind::Primary,
                formats: 6,
                modifier_pairs: ModifierPairs::Known(PlaneFormats {
                    count: 6,
                    ..PlaneFormats::default()
                }),
                zpos: None,
                ..NO_PLANE
            })
            .unwrap();
        let discovery = Discovery {
            driver: "virtio_gpu".to_string(),
            scanout: Scanout {
                connector_id: 31,
                connector_type: 15,
                connector_type_id: 1,
                connection: sys::DRM_MODE_CONNECTED,
                encoder_id: 30,
                crtc_id: 29,
                mode: mode(1280, 800, true, "1280x800"),
                mm_width: 0,
                mm_height: 0,
            },
            planes,
        };
        let described = discovery.describe();
        assert!(
            described.ends_with(" mm=0x0 planes=32/primary/f6/p6/z-"),
            "{described}"
        );
    }

    #[test]
    fn plane_types_are_the_kernels_numbers() {
        assert_eq!(PlaneKind::from_type(0), PlaneKind::Overlay);
        assert_eq!(PlaneKind::from_type(1), PlaneKind::Primary);
        assert_eq!(PlaneKind::from_type(2), PlaneKind::Cursor);
        assert_eq!(PlaneKind::from_type(3), PlaneKind::Unknown);
    }

    use crate::output::{Damage, FrameId, OutputBackend, Submission};
    use testing::CrtcCall;

    #[test]
    fn gpu_reset_queries_only_amdgpu_and_tracks_edges_during_recovery() {
        use sys::AmdgpuCtx::*;
        for driver in ["i915", "virtio_gpu", "amdgpu2", ""] {
            assert_eq!(reset_context(driver, |_| panic!()).unwrap(), None);
        }
        let allocate = |op| match op {
            Allocate => Ok(0),
            Query(0) | Query2(0) => Ok(0),
            _ => panic!(),
        };
        assert_eq!(reset_context("amdgpu", allocate).unwrap(), Some(0));
        assert!(reset_context("amdgpu", |op| match op {
            Query2(0) => Ok(32),
            _ => allocate(op),
        })
        .is_err());
        for (status, flags, recovering, expected) in [
            (0, 1, false, ResetState::Clear),
            (0, 32, false, ResetState::InProgress),
            (3, 33, false, ResetState::InProgress),
            (0, 33, true, ResetState::InProgress),
            (0, 1, true, ResetState::Repaint),
            (3, 1, false, ResetState::Repaint),
        ] {
            let state = reset_state(72, recovering, |op| match op {
                Query(72) => Ok(status),
                Query2(72) => Ok(flags),
                _ => panic!(),
            });
            assert_eq!(state.unwrap(), expected);
        }
    }

    #[test]
    fn gpu_reset_invalidates_both_shadows_even_when_the_flip_fails() {
        let (mut chain, log) = testing::chain(4, 3);
        for byte in [1, 2] {
            fill(&mut chain, Damage::Unknown, byte, 0..3);
            let Submission::Queued(id) = chain.present().unwrap() else {
                panic!()
            };
            chain.frame_presented(id).unwrap();
        }
        for slot in &mut chain.buffers {
            slot.memory.bytes_mut().fill(0xff);
        }
        log.lock().unwrap().reset = ResetState::Repaint;
        assert_eq!(chain.poll_reset(false).unwrap(), ResetState::Repaint);
        assert!(chain.completed().is_none());
        assert!(chain.shadow(0).is_none() && chain.shadow(1).is_none());
        log.lock().unwrap().fail_next_flip = true;
        fill(&mut chain, Damage::Whole, 2, 0..3);
        assert!(chain.present().is_err());
        assert!(chain.completed().is_none());
        for byte in [2, 1] {
            fill(&mut chain, Damage::Unknown, byte, 0..3);
            let Submission::Queued(id) = chain.present().unwrap() else {
                panic!()
            };
            chain.frame_presented(id).unwrap();
            assert_eq!(chain.buffer(chain.front_index()), chain.frame());
        }
    }

    fn fill(
        chain: &mut testing::TestChain,
        damage: Damage,
        byte: u8,
        rows: std::ops::Range<usize>,
    ) {
        let target = chain.begin_frame(damage).unwrap();
        let stride = target.stride;
        for row in rows {
            target.pixels[row * stride..(row + 1) * stride].fill(byte);
        }
    }

    /// The chain lights buffer 0, blank, at construction, and a first frame
    /// is queued to buffer 1 as a whole copy: buffer 1 held whatever the
    /// allocator left, so its shadow describes nothing.
    #[test]
    fn a_new_chain_modesets_a_blank_front_and_queues_a_whole_first_frame() {
        let (mut chain, log) = testing::chain(4, 3);
        assert_eq!(
            log.lock().unwrap().calls,
            [CrtcCall::Set {
                fb_id: 41,
                cursor: CursorState::Hidden
            }]
        );
        assert!(chain.buffer(0).iter().all(|byte| *byte == 0));
        let blank = chain.completed().unwrap();
        assert!(blank.pixels.iter().all(|byte| *byte == 0));

        fill(&mut chain, Damage::Unknown, 7, 1..2);
        let submission = chain.present().unwrap();
        assert_eq!(submission, Submission::Queued(FIRST_FLIP));
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Flip {
                fb_id: Some(42),
                cursor: None,
                cookie: FIRST_FLIP.cookie()
            })
        );
        // Every row, including the two the frame left at zero: the 0xee the
        // test allocator left there is gone.
        assert_eq!(chain.buffer(1), chain.frame());
        // Nothing is known to be on glass while the flip is in flight.
        assert!(chain.completed().is_none());
        assert!(
            chain.present().is_err(),
            "a second flip was queued over the first"
        );

        chain.frame_presented(FIRST_FLIP).unwrap();
        assert_eq!(chain.front_index(), 1);
        assert_eq!(chain.completed().unwrap().pixels, chain.frame());
    }

    /// The display sleeps only with nothing queued. Dark, a present lights
    /// it by modeset onto the frame presented, even one identical to the
    /// front, and answers `Presented`; the next change flips again.
    #[test]
    fn a_dark_chain_wakes_by_modeset_onto_the_frame_it_presents() {
        let (mut chain, log) = testing::chain(4, 3);
        fill(&mut chain, Damage::Unknown, 7, 1..2);
        chain.present().unwrap();
        assert!(chain.sleep_display().is_err(), "slept under a queued flip");
        chain.frame_presented(FIRST_FLIP).unwrap();
        assert!(chain.sleep_display().unwrap());
        assert!(chain.sleep_display().unwrap());
        let offs = |log: &std::sync::Mutex<testing::CrtcLog>| {
            log.lock()
                .unwrap()
                .calls
                .iter()
                .filter(|call| **call == CrtcCall::Off)
                .count()
        };
        assert_eq!(offs(&log), 1, "a second sleep turned the CRTC off again");
        assert!(chain.completed().is_none(), "a dark CRTC claimed a frame");

        fill(&mut chain, Damage::Unknown, 7, 1..2);
        assert_eq!(chain.present().unwrap(), Submission::Presented);
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Set {
                fb_id: 41,
                cursor: CursorState::Hidden
            })
        );
        assert_eq!(chain.front_index(), 0);
        assert_eq!(chain.buffer(0), chain.frame());

        fill(&mut chain, Damage::Unknown, 9, 0..1);
        assert_eq!(
            chain.present().unwrap(),
            Submission::Queued(FIRST_FLIP.next())
        );
    }

    /// Hardware sleeps after five idle minutes; a virtual display never
    /// does on its own.
    #[test]
    fn only_hardware_displays_sleep_when_idle() {
        assert_eq!(idle_sleep("i915"), Some(IDLE_SLEEP));
        assert_eq!(idle_sleep("amdgpu"), Some(IDLE_SLEEP));
        assert_eq!(IDLE_SLEEP, Duration::from_secs(300));
        for driver in IDLE_EXEMPT_DRIVERS {
            assert_eq!(idle_sleep(driver), None, "{driver}");
        }
    }

    /// The back buffer is two frames old, so its copy is the rows IT lacks,
    /// which is more than the rows the last frame changed.
    #[test]
    fn a_back_buffer_receives_the_rows_it_lacks_not_only_the_last_frames() {
        let (mut chain, _log) = testing::chain(2, 4);
        // Frame 1 → buffer 1: row 0 set.
        fill(&mut chain, Damage::Unknown, 1, 0..1);
        chain.present().unwrap();
        chain.frame_presented(FIRST_FLIP).unwrap();
        // Frame 2 → buffer 0: row 3 set too. Buffer 0 is blank, so it needs
        // row 0 as well as row 3.
        fill(&mut chain, Damage::Unknown, 3, 3..4);
        let second = FIRST_FLIP.next();
        assert_eq!(chain.present().unwrap(), Submission::Queued(second));
        assert_eq!(chain.buffer(0), chain.frame());
        chain.frame_presented(second).unwrap();
        assert_eq!(chain.front_index(), 0);
    }

    /// A region a caller names is all that is copied, into the back buffer
    /// with every region presented since that buffer was last written, so
    /// the glass ends up holding exactly the frame across any run of region,
    /// unknown, whole and unchanged presents.
    #[test]
    fn named_regions_reach_both_buffers_and_nothing_else_does() {
        let (width, height) = (16usize, 12usize);
        let (mut chain, _log) = testing::chain(width, height);
        fill(&mut chain, Damage::Unknown, 1, 0..height);
        chain.present().unwrap();
        chain.frame_presented(FIRST_FLIP).unwrap();
        // Buffer 0's first write is found by comparison; from then on both
        // buffers know what they lack.
        let target = chain
            .begin_frame(Damage::Region(region(&[[0, 0, 1, 1]])))
            .unwrap();
        target.pixels[0] = 2;
        chain.present().unwrap();
        chain.frame_presented(FIRST_FLIP.next()).unwrap();
        // A region present copies only what is owed: a change outside it,
        // which a caller must not make, stays out of the buffer.
        let target = chain
            .begin_frame(Damage::Region(region(&[[2, 3, 5, 6]])))
            .unwrap();
        target.pixels.fill(7);
        chain.present().unwrap();
        // Buffer 1 lacked the first region and the second, and nothing else.
        let back = chain.buffer(1);
        for y in 0..height {
            for x in 0..width {
                let inside = (2..5).contains(&x) && (3..6).contains(&y) || (x, y) == (0, 0);
                let at = (y * width + x) * 4;
                assert_eq!(back[at], if inside { 7 } else { 1 }, "{x},{y}");
            }
        }

        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % u64::try_from(bound).unwrap()).unwrap()
        };
        // Rows padded or not, and buffers longer than the frame.
        for (pad, tail) in [(0, 0), (8, 7)] {
            let (mut chain, log) = testing::padded_chain(width, height, pad, tail);
            let stride = width * 4 + pad;
            let size = stride * height;
            let mut frame = chain.frame().to_vec();
            // A failed paint is followed by one that names no region, as
            // `Display::unclip` makes it.
            let mut failed = false;
            for step in 0..600 {
                let kind = next(12);
                let damage = match kind {
                    0 => Damage::Unknown,
                    1 => Damage::Whole,
                    2 => Damage::StatusBar,
                    _ if failed => Damage::Unknown,
                    _ => {
                        let mut named = DamageRegion::default();
                        for _ in 0..next(4) {
                            let (x, y) = (next(width + 2), next(height + 2));
                            named.add(DamageRect {
                                x0: i64::try_from(x).unwrap() - 1,
                                y0: i64::try_from(y).unwrap() - 1,
                                x1: i64::try_from(x + next(width + 4)).unwrap(),
                                y1: i64::try_from(y + next(height + 4)).unwrap(),
                            });
                        }
                        Damage::Region(named)
                    }
                };
                failed = false;
                // The frame changes only where the caller says, or anywhere
                // when it does not say.
                for y in 0..height {
                    for x in 0..width {
                        let free = match &damage {
                            Damage::Region(named) => named.rects().iter().any(|rect| {
                                rect.x0 <= x as i64
                                    && (x as i64) < rect.x1
                                    && rect.y0 <= y as i64
                                    && (y as i64) < rect.y1
                            }),
                            _ => true,
                        };
                        if free && next(3) == 0 {
                            frame[y * stride + x * 4] = next(256) as u8;
                        }
                    }
                }
                let target = chain.begin_frame(damage).unwrap();
                target.pixels.copy_from_slice(&frame);
                match next(10) {
                    // Rendered and abandoned: the next paint must not rely
                    // on this one's region.
                    0 => {
                        for byte in frame.iter_mut().step_by(4 * 7) {
                            *byte = byte.wrapping_add(1);
                        }
                        chain
                            .begin_frame(damage)
                            .unwrap()
                            .pixels
                            .copy_from_slice(&frame);
                    }
                    1 => log.lock().unwrap().fail_next_flip = true,
                    2 => {
                        let _ = chain.sleep_display();
                    }
                    _ => {}
                }
                match chain.present() {
                    Ok(Submission::Queued(id)) => match next(6) {
                        0 => {
                            log.lock().unwrap().fail_next_set = next(2) == 0;
                            if chain.recover_stalled_frame(id).is_err() {
                                chain.recover_stalled_frame(id).unwrap();
                            }
                        }
                        _ => chain.frame_presented(id).unwrap(),
                    },
                    Ok(Submission::Presented) => {}
                    Err(_) => {
                        failed = true;
                        continue;
                    }
                }
                let front = chain.front_index();
                assert_eq!(
                    &chain.buffer(front)[..size],
                    &frame[..],
                    "step {step} kind {kind}"
                );
                assert_eq!(chain.completed().unwrap().pixels, &frame[..]);
                for index in 0..2 {
                    let buffer = chain.buffer(index);
                    if let Some(shadow) = chain.shadow(index) {
                        assert_eq!(&buffer[..size], shadow, "step {step} buffer {index}");
                    }
                    assert!(
                        buffer[size..].iter().all(|byte| *byte == 0xee),
                        "tail written"
                    );
                }
            }
        }
    }

    /// A target handed out with `Whole` and never presented leaves both
    /// buffers to be copied whole, whatever region the next paint names.
    #[test]
    fn an_abandoned_frame_is_copied_whole_by_the_next_region_present() {
        let (width, height) = (8usize, 6usize);
        let (mut chain, _log) = testing::chain(width, height);
        for (byte, id) in [(1, FIRST_FLIP), (2, FIRST_FLIP.next())] {
            fill(&mut chain, Damage::Unknown, byte, 0..height);
            if let Submission::Queued(frame) = chain.present().unwrap() {
                assert_eq!(frame, id);
                chain.frame_presented(frame).unwrap();
            }
        }
        fill(&mut chain, Damage::Whole, 4, 0..height);
        let target = chain
            .begin_frame(Damage::Region(region(&[[0, 0, 1, 1]])))
            .unwrap();
        target.pixels[0] = 5;
        let Submission::Queued(frame) = chain.present().unwrap() else {
            panic!("a changed frame was not flipped");
        };
        chain.frame_presented(frame).unwrap();
        assert_eq!(chain.buffer(chain.front_index()), chain.frame());
    }

    #[test]
    fn regions_compare_by_their_rectangles_alone() {
        let mut collapsed = DamageRegion::default();
        for index in 0..=crate::buffer::MAX_DAMAGE_RECTS {
            let at = i64::try_from(index).unwrap() * 3;
            collapsed.add(DamageRect {
                x0: at,
                y0: 0,
                x1: at + 1,
                y1: 1,
            });
        }
        // Collapsed to one rectangle, with stale slots behind it.
        let bounds = collapsed.rects()[0];
        assert_eq!(
            collapsed,
            region(&[[bounds.x0, bounds.y0, bounds.x1, bounds.y1]])
        );
        assert_ne!(collapsed, DamageRegion::default());
    }

    fn region(rects: &[[i64; 4]]) -> DamageRegion {
        let mut region = DamageRegion::default();
        for [x0, y0, x1, y1] in rects.iter().copied() {
            region.add(DamageRect { x0, y0, x1, y1 });
        }
        region
    }

    /// A frame the glass already shows is answered without a flip: queuing
    /// it would wait a vblank to show nothing, and would owe a completion.
    /// `Whole` flips anyway, because it is a request to repaint.
    #[test]
    fn an_unchanged_frame_is_presented_without_a_flip_unless_whole() {
        let (mut chain, log) = testing::chain(2, 2);
        fill(&mut chain, Damage::Unknown, 0, 0..0);
        assert_eq!(chain.present().unwrap(), Submission::Presented);
        assert_eq!(log.lock().unwrap().calls.len(), 1, "only the modeset");

        fill(&mut chain, Damage::Whole, 0, 0..0);
        assert_eq!(chain.present().unwrap(), Submission::Queued(FIRST_FLIP));
    }

    /// Completions are matched on the frame, and one for anything but the
    /// queued frame is refused without moving the front.
    #[test]
    fn a_completion_for_another_frame_is_refused() {
        let (mut chain, _log) = testing::chain(2, 2);
        assert!(
            chain.frame_presented(FIRST_FLIP).is_err(),
            "nothing was queued"
        );
        fill(&mut chain, Damage::Unknown, 5, 0..1);
        chain.present().unwrap();
        assert!(chain.frame_presented(FIRST_FLIP.next()).is_err());
        assert_eq!(chain.front_index(), 0);
        assert!(chain.completed().is_none());
    }

    /// A stalled flip is recovered by modesetting onto its buffer, and a
    /// failed recovery leaves it queued and the glass unknown.
    #[test]
    fn a_stalled_flip_is_recovered_by_modeset_onto_its_buffer() {
        let (mut chain, log) = testing::chain(2, 2);
        fill(&mut chain, Damage::Unknown, 5, 0..1);
        chain.present().unwrap();

        log.lock().unwrap().fail_next_set = true;
        assert!(chain.recover_stalled_frame(FIRST_FLIP).is_err());
        assert!(chain.completed().is_none());
        assert!(
            chain.present().is_err(),
            "the failed recovery released the flip"
        );

        chain.recover_stalled_frame(FIRST_FLIP).unwrap();
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Set {
                fb_id: 42,
                cursor: CursorState::Hidden
            })
        );
        assert_eq!(chain.front_index(), 1);
        assert_eq!(chain.completed().unwrap().pixels, chain.frame());
        // And the late completion the kernel may still send is not the
        // chain's to act on.
        assert!(chain.frame_presented(FIRST_FLIP).is_err());
    }

    /// A `Whole` repair of an unchanged frame survives a refused flip: a
    /// retry flips rather than answering that the glass already shows it.
    #[test]
    fn a_refused_forced_flip_keeps_the_repair_owed() {
        let (mut chain, log) = testing::chain(2, 2);
        fill(&mut chain, Damage::Whole, 0, 0..0);
        log.lock().unwrap().fail_next_flip = true;
        assert!(chain.present().is_err());
        assert_eq!(chain.present().unwrap(), Submission::Queued(FIRST_FLIP));
    }

    /// A flip the kernel refused leaves nothing queued, and the frame's rows
    /// are still in the back buffer, so a retry need not copy them again.
    #[test]
    fn a_refused_flip_queues_nothing() {
        let (mut chain, log) = testing::chain(2, 2);
        fill(&mut chain, Damage::Unknown, 5, 0..1);
        log.lock().unwrap().fail_next_flip = true;
        assert!(chain.present().is_err());
        assert_eq!(chain.present().unwrap(), Submission::Queued(FIRST_FLIP));
    }

    fn cursor(pixels: &[u8], width: usize, opaque: bool, hotspot: (i64, i64)) -> CursorImage<'_> {
        CursorImage {
            pixels,
            width,
            height: pixels.len() / 4 / width,
            opaque,
            hotspot,
        }
    }

    const PLANE_4: CursorPlaneSize = CursorPlaneSize {
        width: 4,
        height: 3,
    };

    /// The image sits at the top left of a plane-sized buffer and every
    /// other byte is cleared, whatever the buffer held: the hardware reads
    /// all of it. Premultiplied alpha is copied as it is.
    #[test]
    fn a_cursor_image_is_padded_transparent_to_the_plane() {
        let pixels = [1, 2, 3, 0x80, 4, 5, 6, 0x40];
        let mut target = [0xee; 4 * 3 * 4];
        write_cursor(&mut target, PLANE_4, &cursor(&pixels, 2, false, (0, 0))).unwrap();
        let mut expected = [0u8; 4 * 3 * 4];
        expected[..8].copy_from_slice(&pixels);
        assert_eq!(target, expected);
    }

    /// An XRGB image's fourth byte is padding, so the plane is told opaque.
    #[test]
    fn an_opaque_cursor_image_gets_full_alpha() {
        let pixels = [1, 2, 3, 0, 4, 5, 6, 0x11];
        let mut target = [0u8; 4 * 3 * 4];
        write_cursor(&mut target, PLANE_4, &cursor(&pixels, 1, true, (0, 0))).unwrap();
        assert_eq!(target[..4], [1, 2, 3, 0xff]);
        assert_eq!(target[16..20], [4, 5, 6, 0xff]);
        assert!(target[4..16].iter().all(|byte| *byte == 0));
    }

    /// An image larger than the plane, or bytes short of what it claims, is
    /// refused rather than cropped or read past.
    #[test]
    fn a_cursor_image_that_does_not_fit_is_refused() {
        let mut target = [0u8; 4 * 3 * 4];
        let wide = [0u8; 5 * 4];
        assert_eq!(
            write_cursor(&mut target, PLANE_4, &cursor(&wide, 5, false, (0, 0))),
            Err(CursorFault::Image)
        );
        let short = CursorImage {
            height: 2,
            ..cursor(&wide[..8], 2, false, (0, 0))
        };
        assert_eq!(
            write_cursor(&mut target, PLANE_4, &short),
            Err(CursorFault::Image)
        );
        assert_eq!(
            write_cursor(
                &mut target[..20],
                PLANE_4,
                &cursor(&wide[..8], 2, false, (0, 0))
            ),
            Err(CursorFault::Image)
        );
    }

    /// The corner may be off the output, but no further than where the
    /// image is wholly hidden, so a far hotspot asks nothing the kernel's
    /// overflow check refuses.
    #[test]
    fn a_plane_corner_is_clamped_to_just_off_the_output() {
        assert_eq!(plane_coordinate(10, 64, 800), 10);
        assert_eq!(plane_coordinate(-6, 64, 800), -6);
        assert_eq!(plane_coordinate(-1_000, 64, 800), -64);
        assert_eq!(plane_coordinate(i64::MIN, 64, 800), -64);
        assert_eq!(plane_coordinate(5_000, 64, 800), 800);
        assert_eq!(plane_coordinate(i64::MAX, 64, 800), 800);
    }

    /// The kernel's extent, capped by the largest cursor td draws; zero and
    /// a refusal leave the plane unused.
    #[test]
    fn a_cursor_extent_is_capped_and_zero_is_refused() {
        assert_eq!(cursor_extent(Ok(64)), Ok(64));
        assert_eq!(
            cursor_extent(Ok(512)),
            Ok(u32::try_from(crate::scene::MAX_CURSOR_DIMENSION).unwrap())
        );
        assert!(matches!(
            cursor_extent(Ok(0)),
            Err(CursorReport::Unavailable(_))
        ));
        let refused = sys::DrmFailure::Errno {
            operation: "GET_CAP",
            errno: 22,
        };
        assert_eq!(
            cursor_extent(Err(refused)),
            Err(CursorReport::Unavailable(refused))
        );
    }

    /// The cursor plane on the CRTC or free is the pointer's, with its
    /// hotspot properties when it has them; none listed is absent; a plane
    /// without its placement properties, or planes that could not be read,
    /// leave it unavailable with the cause.
    #[test]
    fn a_cursor_plane_is_present_only_when_discovery_lists_one() {
        let mut planes = Planes::empty();
        planes
            .add(placeable(32, PlaneKind::Primary, 29, 100))
            .unwrap();
        assert_eq!(cursor_listed(&planes, 29), Err(CursorReport::Absent));
        planes
            .add(placeable(33, PlaneKind::Cursor, 30, 200))
            .unwrap();
        assert_eq!(cursor_listed(&planes, 29), Err(CursorReport::Absent));
        planes
            .add(placeable(34, PlaneKind::Cursor, 0, 400))
            .unwrap();
        let control = cursor_listed(&planes, 29).unwrap();
        assert_eq!(control.plane.id, 34);
        assert_eq!(control.plane.fb_id, 400);
        assert_eq!(control.hotspot, Some((410, 411)));
        let mut bare = Planes::empty();
        bare.add(PlaneShape {
            id: 34,
            kind: PlaneKind::Cursor,
            ..NO_PLANE
        })
        .unwrap();
        assert_eq!(
            cursor_listed(&bare, 29),
            Err(CursorReport::Unavailable(sys::DrmFailure::Missing {
                property: "FB_ID"
            }))
        );
        let failure = sys::DrmFailure::Errno {
            operation: "GETPLANE",
            errno: 22,
        };
        assert_eq!(
            cursor_listed(&Planes::failed(failure), 29),
            Err(CursorReport::Unavailable(failure))
        );
    }

    /// One whitespace-free field for the KMS marker.
    #[test]
    fn the_cursor_report_is_one_field() {
        let plane = CursorReport::Plane(CursorPlaneSize {
            width: 64,
            height: 64,
        });
        assert_eq!(plane.to_string(), "64x64");
        assert_eq!(CursorReport::Absent.to_string(), "none");
        let refused = CursorReport::Unavailable(sys::DrmFailure::Errno {
            operation: "ATOMIC",
            errno: 22,
        });
        assert_eq!(refused.to_string(), "unavailable/ATOMIC/errno22");
        assert_eq!(PlaneId(Some(376)).to_string(), "376");
        assert_eq!(PlaneId(None).to_string(), "none");
    }

    /// The 4x4 plane's image `fb_id` with its corner at `x`, `y` and the
    /// pointer on its pixel (1, 1).
    fn shown(fb_id: u32, x: i32, y: i32) -> CursorState {
        CursorState::Shown {
            fb_id,
            x,
            y,
            width: 4,
            height: 4,
            hot_x: 1,
            hot_y: 1,
        }
    }

    /// The cursor change each commit carried, in order.
    fn cursor_commits(log: &std::sync::Mutex<testing::CrtcLog>) -> Vec<Option<CursorState>> {
        log.lock()
            .unwrap()
            .calls
            .iter()
            .map(testing::CrtcCall::cursor)
            .collect()
    }

    /// Cursor requests are staged and committed: alone onto the front
    /// buffer when no frame is made, or with the next frame. Each image
    /// goes into a buffer the plane is not showing, and a move keeps it.
    fn client_scene() -> crate::scene::Scene {
        let mut scene = crate::scene::Scene::new();
        let surface = crate::buffer::Surface::from_shm_pixels(
            100,
            100,
            [1, 2, 3, 0].repeat(10_000),
            crate::buffer::SHM_XRGB8888,
        )
        .unwrap();
        scene
            .commit(
                crate::scene::SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface,
            )
            .unwrap();
        scene
    }

    #[test]
    fn live_empty_desktop_warms_both_slots_then_ticks_without_a_client() {
        let (mut chain, _) = testing::live_chain();
        let mut scene = crate::scene::Scene::new();
        let mut id = FIRST_FLIP;
        for tick in 0..4 {
            scene.set_status(crate::bar::Status {
                text: format!("{tick}"),
                audio: None,
            });
            let damage = if tick == 0 {
                Damage::Whole
            } else {
                Damage::StatusBar
            };
            assert_eq!(chain.paint(&scene, damage).unwrap(), Submission::Queued(id));
            assert!(matches!(chain.queued.unwrap().buffer, Primary::Compute(_)));
            chain.frame_presented(id).unwrap();
            id = id.next();
        }
        let stats = chain.gpu_stats().unwrap();
        assert_eq!(stats.gpu_flips, 4);
        assert_eq!(stats.fallback, 0);
        assert_eq!(stats.upload_bytes, 0);
    }

    #[test]
    fn live_clock_reuses_both_primaries_without_uploading_windows() {
        let (mut chain, _) = testing::live_chain();
        let mut scene = client_scene();
        scene.move_pointer(12, 18, 160, 160);
        let mut id = FIRST_FLIP;
        for tick in 0..4 {
            let before = chain.gpu_stats().unwrap().upload_bytes;
            scene.set_status(crate::bar::Status {
                text: format!("{tick}"),
                audio: None,
            });
            let damage = if tick == 0 {
                Damage::Whole
            } else {
                Damage::StatusBar
            };
            assert_eq!(chain.paint(&scene, damage).unwrap(), Submission::Queued(id));
            assert!(matches!(chain.queued.unwrap().buffer, Primary::Compute(_)));
            chain.frame_presented(id).unwrap();
            id = id.next();
            let after = chain.gpu_stats().unwrap().upload_bytes;
            let reused = chain.gpu_stats().unwrap().shm_reuse_bytes;
            assert_eq!(reused, if tick == 0 { 0 } else { 40_000 });
            if tick == 0 {
                assert!(after > before);
            } else {
                assert_eq!(after, before);
            }
            let mut expected = vec![0; 160 * 640];
            if tick < 2 {
                scene.paint_strip(&mut expected, 160, crate::bar::BAR_HEIGHT, 640, false);
            } else {
                scene.render(&mut expected, 160, 160, 640);
            }
            let arena = chain.live.as_ref().unwrap().arena.completed_bytes();
            let title = if tick < 2 {
                scene
                    .tiled_placements(160, 160)
                    .iter()
                    .map(|p| p.band.width * p.band.height * 4)
                    .sum::<usize>()
            } else {
                0
            };
            let start = 8192 + title + if tick < 2 { 100 * 100 * 4 } else { 0 };
            let bytes = crate::bar::BAR_HEIGHT * 640;
            assert_eq!(
                arena
                    .get(start..start + bytes)
                    .unwrap()
                    .iter()
                    .zip(expected.iter())
                    .position(|(a, b)| a != b),
                None
            );
        }
    }

    #[test]
    fn live_strip_and_whole_repair_discard_staging_history() {
        let (mut chain, _) = testing::live_chain();
        let scene = client_scene();
        let mut id = FIRST_FLIP;
        for (damage, uploads) in [
            (Damage::Whole, 1),
            (Damage::StatusBar, 1),
            (Damage::StatusBar, 1),
            (Damage::Unknown, 2),
            (Damage::Unknown, 2),
            (Damage::Whole, 3),
        ] {
            assert_eq!(chain.paint(&scene, damage).unwrap(), Submission::Queued(id));
            chain.frame_presented(id).unwrap();
            assert_eq!(chain.gpu_stats().unwrap().upload_bytes, uploads * 40_000);
            id = id.next();
        }
    }

    #[test]
    fn live_full_staging_finishes_the_bar_on_cpu() {
        let (mut chain, _) = testing::live_chain();
        let scene = client_scene();
        chain.live.as_mut().unwrap().arena = testing::memory(0, 8192 + 100 * 100 * 4);
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Queued(FIRST_FLIP)
        );
        assert!(matches!(chain.queued.unwrap().buffer, Primary::Compute(_)));
        chain.frame_presented(FIRST_FLIP).unwrap();
        let mut expected = vec![0; 160 * 640];
        scene.render(&mut expected, 160, 160, 640);
        let got = chain.live.as_ref().unwrap().completed().unwrap();
        let bytes = crate::bar::BAR_HEIGHT * 640;
        assert_eq!(
            got.iter()
                .zip(expected.iter())
                .take(bytes)
                .position(|(a, b)| a != b),
            None
        );
    }

    #[test]
    fn live_recovery_and_cursor_motion_keep_the_signalled_primary() {
        let (mut chain, log) = testing::live_chain();
        let scene = client_scene();
        let first = FIRST_FLIP;
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Queued(first)
        );
        assert!(matches!(chain.queued.unwrap().buffer, Primary::Compute(_)));
        assert!(chain.completed().is_none());
        chain.recover_stalled_frame(first).unwrap();
        assert_eq!(chain.gpu_stats().unwrap().gpu_flips, 0);
        assert!(chain.completed().is_some());
        let image = cursor(&[1; 16], 2, false, (0, 0));
        chain.show_cursor(image, (9, 8)).unwrap();
        let motion = chain.commit_cursor().unwrap();
        assert_eq!(
            chain.queued.unwrap().buffer,
            Primary::ComputeCursor(ComputeSlot::First)
        );
        chain.recover_stalled_frame(motion).unwrap();
        assert!(matches!(
            log.lock().unwrap().calls.last(),
            Some(CrtcCall::Set { fb_id: 61, .. })
        ));
        let next = motion.next();
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Queued(next)
        );
        assert!(chain.frame_presented(motion).is_err());
        chain.frame_presented(next).unwrap();
        let stats = chain.gpu_stats().unwrap();
        assert_eq!((stats.submitted, stats.queued, stats.gpu_flips), (2, 2, 1));
        assert_eq!((stats.cpu_flips, stats.fallback), (0, 0));
        assert!(stats.upload_bytes > 0);
        assert_eq!(
            chain.live.as_ref().unwrap().frames.idle_front(),
            Some(ComputeSlot::Second)
        );
        assert!(chain.sleep_display().unwrap());
        assert!(chain.completed().is_none());
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Presented
        );
        assert!(chain.shown);
        assert_eq!(chain.live.as_ref().unwrap().frames.idle_front(), None);
    }

    #[test]
    fn live_late_work_falls_back_and_reset_pins_the_black_replacement() {
        let (mut chain, log) = testing::live_chain();
        let scene = client_scene();
        let image = testing::snapshot(3);
        let card = image.card.clone();
        chain.live.as_mut().unwrap().snapshots[3] = Some(super::Registration {
            card: card.clone(),
            handle: 47,
            release: super::Release::Gem,
            fb_id: 0,
        });
        chain.live.as_mut().unwrap().ctx = 1;
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Queued(FIRST_FLIP)
        );
        assert!(matches!(chain.queued.unwrap().buffer, Primary::Cpu(_)));
        assert!(chain.live.as_ref().unwrap().late.is_some());
        let reader = image.reader().unwrap();
        assert!(image.reader().is_none());
        drop(image);
        assert!(super::Reserved::acquire(3, 0).is_none());
        drop(reader);
        assert!(super::Reserved::acquire(3, 0).is_some());
        let live = chain.live.as_mut().unwrap();
        assert!(live.snapshot_spare(4096, None).is_none());
        assert_eq!(live.snapshots[3].as_ref().unwrap().handle, 47);
        assert_eq!(std::sync::Arc::strong_count(&card), 2);
        let stats = chain.gpu_stats().unwrap();
        assert_eq!((stats.submitted, stats.late, stats.fallback), (1, 1, 1));
        assert_eq!((stats.queued, stats.gpu_flips, stats.cpu_flips), (0, 0, 0));
        chain.frame_presented(FIRST_FLIP).unwrap();
        assert_eq!(chain.gpu_stats().unwrap().cpu_flips, 1);
        let busy = FIRST_FLIP.next();
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Queued(busy)
        );
        let stats = chain.gpu_stats().unwrap();
        assert_eq!((stats.busy, stats.fallback, stats.cpu_flips), (1, 2, 1));
        assert_eq!(
            chain.live.as_ref().unwrap().snapshots[3]
                .as_ref()
                .unwrap()
                .handle,
            47
        );
        chain.frame_presented(busy).unwrap();
        chain.live.as_mut().unwrap().ctx = 0;
        let id = busy.next();
        assert_eq!(
            chain.paint(&scene, Damage::Whole).unwrap(),
            Submission::Queued(id)
        );
        assert!(chain.live.as_ref().unwrap().late.is_none());
        assert!(matches!(chain.queued.unwrap().buffer, Primary::Compute(_)));
        log.lock().unwrap().reset = ResetState::Repaint;
        assert_eq!(chain.poll_reset(false).unwrap(), ResetState::Repaint);
        assert!(chain.gpu_stats().unwrap().disabled);
        log.lock().unwrap().fail_next_set = true;
        assert!(chain.recover_stalled_frame(id).is_err());
        assert!(chain.replacing_primary());
        assert!(chain.frame_presented(id).is_err());
        assert!(chain.completed().is_none());
        let back = chain.front ^ 1;
        assert!(chain.buffer(back).iter().all(|&b| b == 0));
        chain.recover_stalled_frame(id).unwrap();
        assert_eq!(chain.front, back);
        assert!(chain.completed().is_none());
        assert!(chain.live.as_ref().unwrap().disabled);
    }

    #[test]
    fn staged_cursor_changes_ride_the_next_commit() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        let image = cursor(&pixels, 2, false, (1, 1));
        assert_eq!(chain.show_cursor(image, (10, -1)), Ok(CursorUpdate::Staged));
        assert!(!chain.cursor_settled());
        assert!(log.lock().unwrap().calls.is_empty(), "staging committed");
        // Nothing else changed, so the change goes alone onto the front.
        let frame = chain.commit_cursor().unwrap();
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Flip {
                fb_id: None,
                cursor: Some(shown(51, 10, -1)),
                cookie: frame.cookie(),
            })
        );
        assert_eq!(chain.commit_cursor(), None, "a second commit in flight");
        assert!(!chain.cursor_settled());
        chain.frame_presented(frame).unwrap();
        assert!(chain.cursor_settled());
        assert_eq!(chain.front_index(), 0);
        // Image 51 is on glass, so the next goes into 52; the move keeps it.
        chain.show_cursor(image, (11, 2)).unwrap();
        chain.move_cursor((-500, 60)).unwrap();
        fill(&mut chain, Damage::Unknown, 7, 0..1);
        let Submission::Queued(frame) = chain.present().unwrap() else {
            panic!("a changed frame was not queued");
        };
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Flip {
                fb_id: Some(42),
                cursor: Some(shown(52, -4, 50)),
                cookie: frame.cookie(),
            })
        );
        chain.frame_presented(frame).unwrap();
        // A frame identical to the one on glass carries a clear alone.
        chain.hide_cursor();
        fill(&mut chain, Damage::Unknown, 7, 0..1);
        let Submission::Queued(frame) = chain.present().unwrap() else {
            panic!("a cursor change was answered without a commit");
        };
        chain.frame_presented(frame).unwrap();
        assert_eq!(
            cursor_commits(&log),
            [
                Some(shown(51, 10, -1)),
                Some(shown(52, -4, 50)),
                Some(CursorState::Hidden)
            ]
        );
        // Nothing staged: neither a commit nor a flip.
        assert_eq!(chain.commit_cursor(), None);
        assert_eq!(chain.present().unwrap(), Submission::Presented);
        for index in 0..2 {
            let written = chain.cursor_buffer(index);
            assert_eq!(written[..8], [9; 8]);
            assert!(written[8..16].iter().all(|byte| *byte == 0));
        }
    }

    /// With one image on glass and the other in flight no buffer is free,
    /// so a new image waits; a move and a clear are staged regardless.
    #[test]
    fn a_new_image_waits_while_both_buffers_are_busy() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        let image = cursor(&pixels, 2, false, (1, 1));
        chain.show_cursor(image, (0, 0)).unwrap();
        let first = chain.commit_cursor().unwrap();
        chain.frame_presented(first).unwrap();
        chain.show_cursor(image, (1, 1)).unwrap();
        let second = chain.commit_cursor().unwrap();
        assert_eq!(chain.show_cursor(image, (2, 2)), Ok(CursorUpdate::Deferred));
        assert_eq!(chain.move_cursor((3, 3)), Ok(CursorUpdate::Staged));
        chain.frame_presented(second).unwrap();
        // Image 52 is on glass now and 51 free again.
        assert_eq!(chain.show_cursor(image, (4, 4)), Ok(CursorUpdate::Staged));
        let third = chain.commit_cursor().unwrap();
        chain.frame_presented(third).unwrap();
        assert_eq!(
            cursor_commits(&log),
            [
                Some(shown(51, 0, 0)),
                Some(shown(52, 1, 1)),
                Some(shown(51, 4, 4))
            ]
        );
    }

    /// A hotspot outside its image is the client's accumulator, not a pixel:
    /// the corner carries it, and the hotspot the plane is told stays inside.
    #[test]
    fn a_hotspot_outside_its_image_is_clamped_into_it() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        chain
            .show_cursor(cursor(&pixels, 2, false, (-7, 40)), (3, 3))
            .unwrap();
        chain.commit_cursor().unwrap();
        assert_eq!(
            cursor_commits(&log),
            [Some(CursorState::Shown {
                fb_id: 51,
                x: 3,
                y: 3,
                width: 4,
                height: 4,
                hot_x: 0,
                hot_y: 1,
            })]
        );
    }

    /// A frame whose commit carried a refused cursor change is queued
    /// without it: the plane is abandoned, the fault reported once, and one
    /// last clear tried with the next commit; a refused clear ends the
    /// asking.
    #[test]
    fn a_refused_cursor_change_leaves_the_frame_and_abandons_the_plane() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        let image = cursor(&pixels, 2, false, (1, 1));
        chain.show_cursor(image, (5, 5)).unwrap();
        let frame = chain.commit_cursor().unwrap();
        chain.frame_presented(frame).unwrap();
        chain.move_cursor((6, 6)).unwrap();
        log.lock().unwrap().fail_next_cursor = true;
        fill(&mut chain, Damage::Unknown, 7, 0..1);
        let Submission::Queued(frame) = chain.present().unwrap() else {
            panic!("the frame was not queued without its cursor");
        };
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Flip {
                fb_id: Some(42),
                cursor: None,
                cookie: frame.cookie(),
            })
        );
        assert_eq!(
            chain.take_cursor_fault(),
            Some(CursorFault::Refused {
                operation: "CURSOR_TEST",
                errno: 22
            })
        );
        assert_eq!(chain.take_cursor_fault(), None);
        assert_eq!(chain.cursor_plane(), None);
        assert_eq!(chain.show_cursor(image, (0, 0)), Err(CursorFault::Absent));
        chain.frame_presented(frame).unwrap();
        // The last clear, refused too: nothing is asked of the plane again.
        log.lock().unwrap().fail_next_cursor = true;
        assert_eq!(chain.commit_cursor(), None);
        assert_eq!(chain.take_cursor_fault(), None);
        assert_eq!(chain.commit_cursor(), None);
        fill(&mut chain, Damage::Unknown, 9, 0..1);
        let Submission::Queued(frame) = chain.present().unwrap() else {
            panic!("a changed frame was not queued");
        };
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Flip {
                fb_id: Some(41),
                cursor: None,
                cookie: frame.cookie(),
            })
        );
    }

    /// A frame never goes out without the clear staged before it: a refused
    /// commit carrying a clear fails the present, the paint stays owed, and
    /// the next carries the clear again.
    #[test]
    fn a_refused_clear_holds_its_frame_back() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        chain
            .show_cursor(cursor(&pixels, 2, false, (1, 1)), (5, 5))
            .unwrap();
        let frame = chain.commit_cursor().unwrap();
        chain.frame_presented(frame).unwrap();
        chain.hide_cursor();
        log.lock().unwrap().fail_next_cursor = true;
        fill(&mut chain, Damage::Unknown, 7, 0..1);
        let committed = log.lock().unwrap().calls.len();
        assert!(
            chain.present().is_err(),
            "a frame went out without its clear"
        );
        assert_eq!(log.lock().unwrap().calls.len(), committed);
        assert!(chain.take_cursor_fault().is_some());
        let Submission::Queued(frame) = chain.present().unwrap() else {
            panic!("the owed frame was not queued");
        };
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Flip {
                fb_id: Some(42),
                cursor: Some(CursorState::Hidden),
                cookie: frame.cookie(),
            })
        );
    }

    /// Only `EBUSY`, `ENOMEM`, `EINTR`, `EAGAIN` and an interrupted request
    /// are transient; any other answer, an unexpected `EIO` included, counts
    /// against the plane.
    #[test]
    fn only_a_refusal_for_now_leaves_the_plane_in_use() {
        let errno = |errno| sys::DrmFailure::Errno {
            operation: "ATOMIC",
            errno,
        };
        for transient in [16, 12, 4, 11] {
            assert!(!refuses_the_plane(errno(transient)), "{transient}");
        }
        assert!(!refuses_the_plane(sys::DrmFailure::Interrupted {
            operation: "ATOMIC"
        }));
        for counted in [22, 34, 28, 5, 2, 95] {
            assert!(refuses_the_plane(errno(counted)), "{counted}");
        }
        assert!(refuses_the_plane(sys::DrmFailure::Missing {
            property: "CURSOR_PLANE"
        }));
    }

    /// A refusal for now (`EBUSY`) leaves the change staged: nothing is
    /// abandoned, and the next commit carries it.
    #[test]
    fn a_busy_refusal_keeps_the_change_staged() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        chain
            .show_cursor(cursor(&pixels, 2, false, (1, 1)), (5, 5))
            .unwrap();
        log.lock().unwrap().busy_next_cursor = true;
        assert_eq!(chain.commit_cursor(), None);
        assert_eq!(chain.take_cursor_fault(), None);
        assert!(chain.cursor_plane().is_some());
        let frame = chain.commit_cursor().unwrap();
        chain.frame_presented(frame).unwrap();
        assert_eq!(cursor_commits(&log), [Some(shown(51, 5, 5))]);
        assert!(chain.cursor_settled());
    }

    /// A stalled frame recovered by a modeset the driver refuses with an
    /// image on the plane is recovered with the plane clear, and the plane
    /// abandoned.
    #[test]
    fn a_recovery_refused_with_an_image_recovers_without_it() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        chain
            .show_cursor(cursor(&pixels, 2, false, (1, 1)), (5, 5))
            .unwrap();
        let frame = chain.commit_cursor().unwrap();
        log.lock().unwrap().fail_next_set = true;
        chain.recover_stalled_frame(frame).unwrap();
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Set {
                fb_id: 41,
                cursor: CursorState::Hidden
            })
        );
        assert_eq!(
            chain.take_cursor_fault(),
            Some(CursorFault::Refused {
                operation: "MODESET_CURSOR",
                errno: 0
            })
        );
        assert_eq!(chain.cursor_plane(), None);
        assert!(chain.cursor_settled());
    }

    /// The last clear of an abandoned plane is committed once, and the
    /// plane is left alone after it.
    #[test]
    fn an_abandoned_plane_is_cleared_once() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        chain
            .show_cursor(cursor(&pixels, 2, false, (1, 1)), (5, 5))
            .unwrap();
        let frame = chain.commit_cursor().unwrap();
        chain.frame_presented(frame).unwrap();
        chain.move_cursor((6, 6)).unwrap();
        log.lock().unwrap().fail_next_cursor = true;
        assert_eq!(chain.commit_cursor(), None, "a refused move committed");
        assert!(chain.take_cursor_fault().is_some());
        let clear = chain.commit_cursor().unwrap();
        chain.frame_presented(clear).unwrap();
        assert_eq!(chain.commit_cursor(), None);
        assert_eq!(
            cursor_commits(&log),
            [Some(shown(51, 5, 5)), Some(CursorState::Hidden)]
        );
    }

    /// A chain with no plane asks nothing of one.
    #[test]
    fn no_cursor_plane_asks_nothing() {
        let (mut bare, log) = testing::chain(100, 50);
        let pixels = [9; 4];
        assert_eq!(bare.cursor_plane(), None);
        bare.hide_cursor();
        assert_eq!(
            bare.show_cursor(cursor(&pixels, 1, false, (0, 0)), (0, 0)),
            Err(CursorFault::Absent)
        );
        assert_eq!(bare.move_cursor((0, 0)), Err(CursorFault::Absent));
        assert_eq!(bare.commit_cursor(), None);
        assert!(bare.cursor_settled());
        assert!(log
            .lock()
            .unwrap()
            .calls
            .iter()
            .all(|call| matches!(call, CrtcCall::Set { .. })));
    }

    /// Off clears the plane with the CRTC, and the wake commits what is
    /// staged with the frame that lights it.
    #[test]
    fn sleep_clears_the_plane_and_the_wake_shows_what_is_staged() {
        let (mut chain, log) = testing::chain_with_cursor(100, 50, 4);
        let pixels = [9; 2 * 2 * 4];
        let image = cursor(&pixels, 2, false, (1, 1));
        chain.show_cursor(image, (5, 5)).unwrap();
        let frame = chain.commit_cursor().unwrap();
        chain.frame_presented(frame).unwrap();
        chain.hide_cursor();
        assert!(chain.sleep_display().unwrap());
        assert_eq!(chain.commit_cursor(), None, "committed onto a dark CRTC");
        chain.show_cursor(image, (8, 8)).unwrap();
        fill(&mut chain, Damage::Unknown, 7, 0..1);
        assert_eq!(chain.present().unwrap(), Submission::Presented);
        assert_eq!(
            log.lock().unwrap().calls[1..],
            [
                CrtcCall::Off,
                CrtcCall::Set {
                    fb_id: 42,
                    cursor: shown(51, 8, 8)
                }
            ]
        );
        assert!(chain.cursor_settled());
    }

    /// The probe keeps a plane only if a test of an image on it passes, and
    /// short images are not kept; a kept plane's images start transparent.
    #[test]
    fn a_cursor_plane_that_refuses_the_probe_is_not_used() {
        let size = CursorPlaneSize {
            width: 2,
            height: 2,
        };
        let (chain, log) = testing::chain(100, 50);
        log.lock().unwrap().fail_next_cursor = true;
        let images = || [testing::memory(51, 16), testing::memory(52, 16)];
        let (chain, report) = chain.with_cursor(images(), size);
        assert!(matches!(report, CursorReport::Unavailable(_)));
        assert_eq!(chain.cursor_plane(), None);

        let (chain, report) = chain.with_cursor(images(), size);
        assert_eq!(report, CursorReport::Plane(size));
        assert_eq!(chain.cursor_plane(), Some(size));
        assert!(chain.cursor_buffer(0).iter().all(|byte| *byte == 0));
        assert!(chain.cursor_buffer(1).iter().all(|byte| *byte == 0));
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::TestCursor {
                cursor: CursorState::Shown {
                    fb_id: 51,
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                    hot_x: 0,
                    hot_y: 0,
                }
            })
        );

        let (chain, _) = testing::chain(100, 50);
        let short = [testing::memory(51, 15), testing::memory(52, 16)];
        let (chain, report) = chain.with_cursor(short, size);
        assert!(matches!(report, CursorReport::Unavailable(_)));
        assert_eq!(chain.cursor_plane(), None);
    }

    /// One DRM event: `kind`, a 32-byte length, the cookie, and CRTC `crtc`.
    fn event_bytes(kind: u32, cookie: u64, crtc: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&32u32.to_le_bytes());
        bytes.extend_from_slice(&cookie.to_le_bytes());
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&crtc.to_le_bytes());
        bytes
    }

    /// A reader over a regular file holding `bytes`, which reads them and
    /// then answers end-of-file the way `drm_read` answers an event too
    /// large for the buffer.
    fn events_from(bytes: &[u8], name: &str) -> FlipEvents {
        let path =
            std::env::temp_dir().join(format!("td-flip-events-{name}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let card = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        FlipEvents {
            card,
            crtc_id: 29,
            pending: Vec::new(),
            chunk: vec![0; 4096],
            read_at: Instant::now(),
        }
    }

    /// The reader names each completion's frame, in order, past a vblank.
    #[test]
    fn flip_events_name_each_completions_frame_in_order() {
        let mut bytes = event_bytes(0x01, 9, 29);
        bytes.extend(event_bytes(sys::DRM_EVENT_FLIP_COMPLETE, 2, 29));
        bytes.extend(event_bytes(sys::DRM_EVENT_FLIP_COMPLETE, 3, 29));
        let mut events = events_from(&bytes, "order");
        assert_eq!(events.next().unwrap().frame, FrameId::from_cookie(2));
        assert_eq!(events.next().unwrap().frame, FrameId::from_cookie(3));
        let short = events.next().unwrap_err();
        assert!(short.contains("short read"), "{short}");
    }

    /// Each of the reader's refusals, which end the compositor: another
    /// CRTC's completion, and bytes that cannot frame an event.
    #[test]
    fn flip_events_refuse_another_crtc_and_unframed_bytes() {
        let foreign = events_from(&event_bytes(sys::DRM_EVENT_FLIP_COMPLETE, 2, 30), "crtc")
            .next()
            .unwrap_err();
        assert!(foreign.contains("CRTC 30"), "{foreign}");
        // A header declaring 64 bytes over a 32-byte read: the kernel never
        // splits an event, so what is left over is not the start of one.
        let mut torn = event_bytes(sys::DRM_EVENT_FLIP_COMPLETE, 2, 29);
        torn[4] = 64;
        let unframed = events_from(&torn, "torn").next().unwrap_err();
        assert!(unframed.contains("do not frame"), "{unframed}");
    }

    /// Completion parsing takes the first completion and leaves the rest,
    /// stepping over any other event on the way.
    #[test]
    fn completions_are_taken_one_at_a_time_past_other_events() {
        let event = |kind: u32, cookie: u64| event_bytes(kind, cookie, 29);
        let mut pending = event(0x01, 9);
        pending.extend(event(sys::DRM_EVENT_FLIP_COMPLETE, 2));
        pending.extend(event(sys::DRM_EVENT_FLIP_COMPLETE, 3));
        assert_eq!(take_completion(&mut pending).map(|c| c.user_data), Some(2));
        assert_eq!(pending.len(), 32);
        assert_eq!(take_completion(&mut pending).map(|c| c.user_data), Some(3));
        assert!(pending.is_empty());
        assert_eq!(take_completion(&mut pending), None);
    }

    /// A driver whose reported size covers its own stride is accepted, and an
    /// over-aligned pitch is fine: the kernel picks it.
    #[test]
    fn a_buffer_that_covers_its_scanout_is_accepted() {
        assert_eq!(buffer_covers_scanout(5120, 1280, 800, 4_096_000), Ok(()));
        // A driver padding the scanline to 8192 needs a bigger buffer, and
        // reports one. Demanding pitch == width * 4 would reject this.
        assert_eq!(buffer_covers_scanout(8192, 1280, 800, 6_553_600), Ok(()));
    }

    /// A pitch narrower than four bytes per pixel means the driver and this
    /// code disagree about the format, and every row would land on the one
    /// before it.
    #[test]
    fn a_pitch_narrower_than_the_row_is_refused() {
        let error = buffer_covers_scanout(4096, 1280, 800, 4_096_000).unwrap_err();
        assert!(error.contains("pitch 4096"), "{error}");
        assert!(error.contains("5120"), "{error}");
    }

    /// A size below `pitch * height` is a buffer short of its own stride, and
    /// a renderer trusting it writes past the mapping on the last rows.
    #[test]
    fn a_size_below_its_own_stride_is_refused() {
        let error = buffer_covers_scanout(5120, 1280, 800, 4_095_999).unwrap_err();
        assert!(error.contains("4096000"), "{error}");
    }

    /// The widest inputs do not wrap into a small `needed` that would pass.
    ///
    /// `u32 * u32` fits a `u64`, so the product is exact even at the extreme
    /// and a short buffer is still refused there. This is the test that made
    /// the point: an earlier revision guarded the multiply with `checked_mul`
    /// and reported an overflow that cannot happen, and this test could not be
    /// written to reach it.
    #[test]
    fn the_widest_pitch_and_height_do_not_wrap() {
        let error = buffer_covers_scanout(u32::MAX, 1, u32::MAX, 0).unwrap_err();
        assert!(error.contains("needs"), "{error}");
        assert!(error.contains("18446744065119617025"), "{error}");
    }

    fn live_crtc(fb_id: u32, width: u16, height: u16, valid: u32) -> sys::DrmModeCrtc {
        let mut state = sys::DrmModeCrtc::empty();
        state.crtc_id = 29;
        state.fb_id = fb_id;
        state.mode_valid = valid;
        state.mode = mode(width, height, true, "1280x800");
        state
    }

    /// A CRTC showing exactly what was asked for passes.
    #[test]
    fn a_crtc_showing_the_requested_framebuffer_and_mode_passes() {
        let wanted = mode(1280, 800, true, "1280x800");
        assert_eq!(
            crtc_shows(&live_crtc(7, 1280, 800, 1), 29, 7, &wanted),
            Ok(())
        );
    }

    /// A modeset answering success is not the same claim as the CRTC being on.
    #[test]
    fn a_crtc_that_stayed_dark_is_refused() {
        let wanted = mode(1280, 800, true, "1280x800");
        let error = crtc_shows(&live_crtc(7, 1280, 800, 0), 29, 7, &wanted).unwrap_err();
        assert!(error.contains("no valid mode"), "{error}");
    }

    /// The failure this check exists for: a driver that accepted the request,
    /// answered success, and kept scanning out the picture that was already
    /// there. Nothing else in the backend would notice.
    #[test]
    fn a_crtc_still_showing_the_previous_framebuffer_is_refused() {
        let wanted = mode(1280, 800, true, "1280x800");
        let error = crtc_shows(&live_crtc(3, 1280, 800, 1), 29, 7, &wanted).unwrap_err();
        assert!(error.contains("framebuffer 3"), "{error}");
        assert!(error.contains("the 7 just set"), "{error}");
    }

    /// The kernel validates a requested mode and may land on another one, so
    /// the size that matters is the size the CRTC ended up at.
    #[test]
    fn a_crtc_that_settled_on_another_mode_is_refused() {
        let wanted = mode(1280, 800, true, "1280x800");
        let error = crtc_shows(&live_crtc(7, 1024, 768, 1), 29, 7, &wanted).unwrap_err();
        assert!(error.contains("1024x768"), "{error}");
        assert!(error.contains("1280x800"), "{error}");
    }

    /// A CRTC that was lit, onto a real framebuffer, with somewhere to send
    /// it: the only shape that can be replayed as it stands.
    #[test]
    fn a_lit_crtc_is_restored_as_it_was() {
        assert!(is_restorable(&live_crtc(7, 1280, 800, 1), &[ROUTED]));
    }

    /// A CRTC that was already off. Replaying it means switching it off, which
    /// the restore expresses as the off commit rather than as this one.
    #[test]
    fn a_dark_crtc_is_not_replayed() {
        assert!(!is_restorable(&live_crtc(7, 1280, 800, 0), &[ROUTED]));
    }

    /// The edge `GETCRTC` makes reachable: `mode_valid` comes from
    /// `crtc->state->enable` and `fb_id` from the primary plane, filled
    /// INDEPENDENTLY, so an enabled CRTC with no primary framebuffer reads
    /// back like this, and a replay would put no framebuffer on the primary
    /// plane of a CRTC it lights.
    #[test]
    fn an_enabled_crtc_with_no_framebuffer_is_not_replayed() {
        assert!(!is_restorable(&live_crtc(0, 1280, 800, 1), &[ROUTED]));
    }

    /// An enabled CRTC with no connector is one the atomic check refuses,
    /// so it is never sent.
    #[test]
    fn a_mode_with_nowhere_to_send_it_is_not_replayed() {
        assert!(!is_restorable(&live_crtc(7, 1280, 800, 1), &[]));
    }

    /// A connector the saved state routed to the CRTC, with its `CRTC_ID`.
    const ROUTED: ConnectorControl = ConnectorControl {
        id: 50,
        crtc_id: 501,
    };

    /// A plane with every placement property, numbered from `base`.
    fn placeable(id: u32, kind: PlaneKind, crtc_id: u32, base: u32) -> PlaneShape {
        let mut properties = PlaneProperties::NONE;
        for (offset, (property, _)) in PLANE_PROPERTY_NAMES.iter().enumerate() {
            properties.record(*property, base + u32::try_from(offset).unwrap());
        }
        PlaneShape {
            id,
            kind,
            crtc_id,
            properties,
            ..NO_PLANE
        }
    }

    /// CRTC 29 (`ACTIVE` 291, `MODE_ID` 292) driving connector 31
    /// (`CRTC_ID` 311), whose saved state also routed `ROUTED`; primary 32
    /// with properties 100..; cursor 34 with properties 400.., its hotspot
    /// 410 and 411; overlay 35 (`FB_ID` 300, `CRTC_ID` 301).
    fn controls() -> KmsControls {
        let mut routed = [NO_CONNECTOR; MAX_ROUTED_CONNECTORS];
        routed[0] = ROUTED;
        let mut overlays = [NO_OVERLAY; MAX_CRTC_PLANES];
        overlays[0] = OverlayControl {
            id: 35,
            fb_id: 300,
            crtc_id: 301,
        };
        KmsControls {
            crtc: CrtcControl {
                id: 29,
                active: 291,
                mode_id: 292,
            },
            connector: ConnectorControl {
                id: 31,
                crtc_id: 311,
            },
            routed,
            routed_len: 1,
            primary: PlaneControl::from_shape(&placeable(32, PlaneKind::Primary, 29, 100)).unwrap(),
            cursor: Some(
                CursorControl::from_shape(&placeable(34, PlaneKind::Cursor, 29, 400)).unwrap(),
            ),
            overlays,
            overlays_len: 1,
        }
    }

    /// The T14s zpos ranges, with synthetic property ids and format support.
    fn overlay_setup() -> (KmsControls, Planes, CursorState) {
        let mut planes = Planes::empty();
        for (id, kind, crtc, base, range) in [
            (32, PlaneKind::Primary, 29, 100, (2, 2)),
            (34, PlaneKind::Cursor, 29, 400, (255, 255)),
            (35, PlaneKind::Overlay, 0, 300, (0, 254)),
            (36, PlaneKind::Overlay, 29, 500, (4, 254)),
            (37, PlaneKind::Overlay, 99, 600, (0, 254)),
        ] {
            planes
                .add(PlaneShape {
                    zpos: Some(range),
                    writable_zpos: Some(base + 12),
                    modifier_pairs: ModifierPairs::Known(PlaneFormats {
                        count: 1,
                        linear_xrgb: true,
                        linear_argb: false,
                    }),
                    ..placeable(id, kind, crtc, base)
                })
                .unwrap();
        }
        let mut kms = controls();
        (kms.overlays, kms.overlays_len) = overlays_to_clear(&planes, kms.crtc.id).unwrap();
        let cursor = CursorState::Shown {
            fb_id: 51,
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            hot_x: 0,
            hot_y: 0,
        };
        (kms, planes, cursor)
    }

    #[test]
    fn an_overlay_probe_uses_the_back_buffer_below_the_bar_with_a_cursor() {
        let (kms, planes, cursor) = overlay_setup();
        let mut tried = Vec::new();
        let refused = sys::DrmFailure::Refused { operation: "TEST" };
        let result = kms.probe_overlay(&planes, (1920, 1200), 42, cursor, |request| {
            tried.push(request.entries().collect::<Vec<_>>());
            if tried.len() == 1 {
                Err(refused)
            } else {
                Ok(())
            }
        });
        assert_eq!(result, OverlayProbe::Accepted(36, 4));
        assert_eq!(result.to_string(), "36/z4/ok");
        assert_eq!(tried.len(), 2);
        for (entries, id, base, z) in [(&tried[0], 35, 300, 3), (&tried[1], 36, 500, 4)] {
            let values = [42, 29, 0, 0, 1920 << 16, 1176 << 16, 0, 24, 1920, 1176];
            for (i, value) in values.into_iter().enumerate() {
                assert_eq!(entries[i], (id, base + i as u32, value));
            }
            assert_eq!(entries[10], (id, base + 12, z));
            let mut image = sys::AtomicRequest::new();
            kms.cursor(&mut image, cursor).unwrap();
            assert!(entries[11..].iter().copied().eq(image.entries()));
        }
        let failed = kms.probe_overlay(&planes, (1920, 1200), 42, cursor, |_| Err(refused));
        assert_eq!(failed, OverlayProbe::Refused(36, refused));
    }

    #[test]
    fn a_fixed_overlay_needs_no_zpos_write_and_a_missing_placement_cannot_mask_a_refusal() {
        let (kms, mut planes, cursor) = overlay_setup();
        planes.shapes[2].zpos = Some((3, 3));
        planes.shapes[2].writable_zpos = None;
        planes.shapes[3].properties.record(PlaneProperty::SrcW, 0);
        let refused = sys::DrmFailure::Refused { operation: "TEST" };
        let result = kms.probe_overlay(&planes, (1920, 1200), 42, cursor, |request| {
            assert_eq!(request.entries().filter(|(id, _, _)| *id == 35).count(), 10);
            assert!(!request.entries().any(|(_, property, _)| property == 312));
            Err(refused)
        });
        assert_eq!(result, OverlayProbe::Refused(35, refused));
        planes.shapes[2].zpos = Some((3, 4));
        assert_eq!(
            kms.probe_overlay(&planes, (1920, 1200), 42, cursor, |_| panic!(
                "unexpected probe"
            )),
            OverlayProbe::None
        );
    }

    #[test]
    fn a_probe_needs_a_linear_plane_strictly_between_primary_and_cursor() {
        let (kms, mut planes, cursor) = overlay_setup();
        let skipped = |planes: &Planes| {
            let result = kms.probe_overlay(planes, (1920, 1200), 42, cursor, |_| {
                panic!("unexpected probe")
            });
            assert_eq!(result, OverlayProbe::None);
        };
        planes.shapes[2].zpos = Some((0, 2));
        planes.shapes[3].zpos = Some((255, 255));
        skipped(&planes);
        planes.shapes[2].zpos = Some((0, 254));
        planes.shapes[2].modifier_pairs = ModifierPairs::Known(PlaneFormats {
            count: 1,
            linear_argb: true,
            linear_xrgb: false,
        });
        skipped(&planes);
        planes.shapes[2].modifier_pairs = ModifierPairs::Unreadable;
        skipped(&planes);
        planes.shapes[2].modifier_pairs = planes.shapes[3].modifier_pairs;
        planes.shapes[0].zpos = None;
        skipped(&planes);
    }

    /// The lit state names the mode blob, routes the driven connector and
    /// detaches the other, fills the primary plane at the mode's size in
    /// 16.16 source and whole-pixel destination, clears the cursor plane,
    /// and turns the overlay off.
    #[test]
    fn a_modeset_names_the_whole_lit_state() {
        let mut request = sys::AtomicRequest::new();
        controls()
            .lit(&mut request, 77, (1920, 1200), 41, CursorState::Hidden)
            .unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [
                (29, 292, 77),
                (29, 291, 1),
                (31, 311, 29),
                (50, 501, 0),
                (32, 100, 41),
                (32, 101, 29),
                (32, 102, 0),
                (32, 103, 0),
                (32, 104, 1920 << 16),
                (32, 105, 1200 << 16),
                (32, 106, 0),
                (32, 107, 0),
                (32, 108, 1920),
                (32, 109, 1200),
                (34, 400, 0),
                (34, 401, 0),
                (35, 300, 0),
                (35, 301, 0),
            ]
        );
    }

    #[test]
    fn diagnostic_changes_only_the_driven_primary_framebuffer() {
        let card = Arc::new(File::open("/dev/null").unwrap());
        let mut diagnostic = Diagnostic::standin(card);
        assert_eq!(diagnostic.layout().unwrap(), (256, 8192));
        diagnostic.stride = 260;
        assert_eq!(diagnostic.layout().unwrap(), (260, 12288));
        for stride in [0, 252, 257, usize::MAX] {
            diagnostic.stride = stride;
            assert!(diagnostic.layout().is_err());
        }
        diagnostic.stride = 256;
        for fb in [61, 62] {
            let request = diagnostic.request(fb).unwrap();
            assert_eq!(
                request.entries().collect::<Vec<_>>(),
                [(32, 100, u64::from(fb))]
            );
        }
    }

    #[test]
    fn compute_pair_holds_both_registrations_until_tests_finish() {
        use std::cell::Cell;
        struct Guard<'a>(u32, &'a Cell<u32>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.1.set(self.1.get() - 1);
            }
        }
        impl Registered for Guard<'_> {
            fn fb_id(&self) -> u32 {
                self.0
            }
        }
        for (second_id, fail, expected) in [
            (Some(62), None, 2),
            (None, None, 0),
            (Some(0), None, 0),
            (Some(61), None, 0),
            (Some(62), Some(61), 1),
            (Some(62), Some(62), 2),
        ] {
            let live = Cell::new(0);
            let mut ids = Vec::new();
            let pair = ComputePair::register(
                || {
                    let id = if live.get() == 0 {
                        61
                    } else {
                        second_id.ok_or("allocation refused")?
                    };
                    live.set(live.get() + 1);
                    Ok(Guard(id, &live))
                },
                |fb| {
                    assert_eq!(live.get(), 2);
                    ids.push(fb);
                    if fail == Some(fb) {
                        return Err(sys::DrmFailure::Refused { operation: "TEST" });
                    }
                    Ok(())
                },
            );
            assert_eq!(ids, [61, 62][..expected]);
            assert_eq!(pair.is_ok(), expected == 2 && fail.is_none());
            drop(pair);
            assert_eq!(live.get(), 0);
        }
    }

    /// A frame changes the primary plane's framebuffer and nothing else
    /// unless it carries a cursor change, including a cursor clear.
    #[test]
    fn a_flip_names_the_primary_framebuffer_and_any_cursor_change() {
        let mut request = sys::AtomicRequest::new();
        controls().flip(&mut request, Some(42), None).unwrap();
        assert_eq!(request.entries().collect::<Vec<_>>(), [(32, 100, 42)]);
        let cursor = CursorState::Shown {
            fb_id: 51,
            x: -3,
            y: 7,
            width: 64,
            height: 64,
            hot_x: 3,
            hot_y: 5,
        };
        let mut request = sys::AtomicRequest::new();
        controls()
            .flip(&mut request, Some(42), Some(cursor))
            .unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [
                (32, 100, 42),
                (34, 400, 51),
                (34, 401, 29),
                (34, 402, 0),
                (34, 403, 0),
                (34, 404, 64 << 16),
                (34, 405, 64 << 16),
                (34, 406, (-3i64).cast_unsigned()),
                (34, 407, 7),
                (34, 408, 64),
                (34, 409, 64),
                (34, 410, 3),
                (34, 411, 5),
            ]
        );
        let mut request = sys::AtomicRequest::new();
        controls()
            .flip(&mut request, None, Some(CursorState::Hidden))
            .unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [(34, 400, 0), (34, 401, 0)]
        );
        // A plane without hotspot properties is placed without them, and a
        // backend without a cursor plane cannot be asked to show one.
        let mut bare = controls();
        bare.cursor = bare.cursor.map(|control| CursorControl {
            hotspot: None,
            ..control
        });
        let mut request = sys::AtomicRequest::new();
        bare.cursor(&mut request, cursor).unwrap();
        assert_eq!(request.entries().count(), 10);
        bare.cursor = None;
        let mut request = sys::AtomicRequest::new();
        assert_eq!(bare.cursor(&mut request, CursorState::Hidden), Ok(()));
        assert_eq!(request.entries().count(), 0);
        assert_eq!(
            bare.cursor(&mut request, cursor),
            Err(sys::DrmFailure::Missing {
                property: "CURSOR_PLANE"
            })
        );
    }

    /// Off: not active, no mode, the connector unrouted, the primary and
    /// cursor planes on nothing.
    #[test]
    fn off_takes_the_crtc_its_connector_and_its_plane_down() {
        let mut request = sys::AtomicRequest::new();
        controls().dark(&mut request).unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [
                (29, 291, 0),
                (29, 292, 0),
                (31, 311, 0),
                (32, 100, 0),
                (32, 101, 0),
                (34, 400, 0),
                (34, 401, 0),
            ]
        );
    }

    /// A replayable saved state is put back as it was read: its mode blob,
    /// its routing in place of the driven connector, and its framebuffer at
    /// its panning offset.
    #[test]
    fn a_restore_replays_the_saved_routing_and_framebuffer() {
        let mut saved = live_crtc(9, 1280, 800, 1);
        saved.x = 16;
        saved.y = 8;
        let mut request = sys::AtomicRequest::new();
        controls().restore(&mut request, &saved, Some(88)).unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [
                (29, 292, 88),
                (29, 291, 1),
                (31, 311, 0),
                (50, 501, 29),
                (32, 100, 9),
                (32, 101, 29),
                (32, 102, 16 << 16),
                (32, 103, 8 << 16),
                (32, 104, 1280 << 16),
                (32, 105, 800 << 16),
                (32, 106, 0),
                (32, 107, 0),
                (32, 108, 1280),
                (32, 109, 800),
                (34, 400, 0),
                (34, 401, 0),
            ]
        );
        // With no blob the restore is off, and every connector the saved
        // state routed is detached with the driven one, and the overlay is
        // turned off.
        let mut request = sys::AtomicRequest::new();
        controls().restore(&mut request, &saved, None).unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [
                (29, 291, 0),
                (29, 292, 0),
                (31, 311, 0),
                (32, 100, 0),
                (32, 101, 0),
                (34, 400, 0),
                (34, 401, 0),
                (50, 501, 0),
                (35, 300, 0),
                (35, 301, 0),
            ]
        );
    }

    /// A negative destination is the signed range's own `i64`, not a large
    /// unsigned position.
    #[test]
    fn a_negative_destination_is_sign_extended() {
        let plane = PlaneControl::from_shape(&placeable(34, PlaneKind::Cursor, 29, 400)).unwrap();
        let mut request = sys::AtomicRequest::new();
        plane
            .place(&mut request, 29, 7, (0, 0, 64, 64), (-6, -1, 64, 64))
            .unwrap();
        let entries: Vec<_> = request.entries().collect();
        assert_eq!(entries[6], (34, 406, (-6i64).cast_unsigned()));
        assert_eq!(entries[7], (34, 407, u64::MAX));
    }

    /// A plane missing a placement property cannot be driven, and says
    /// which.
    #[test]
    fn a_plane_without_a_placement_property_is_refused_by_name() {
        let mut shape = placeable(32, PlaneKind::Primary, 29, 100);
        shape.properties.record(PlaneProperty::SrcW, 0);
        assert_eq!(
            PlaneControl::from_shape(&shape),
            Err(sys::DrmFailure::Missing { property: "SRC_W" })
        );
    }

    /// The primary an atomic commit drives is the one already on the CRTC,
    /// else a free one; a plane another CRTC shows is never taken.
    #[test]
    fn a_plane_is_selected_from_the_crtc_or_the_free_ones() {
        let mut planes = Planes::empty();
        planes
            .add(placeable(40, PlaneKind::Primary, 30, 0))
            .unwrap();
        assert_eq!(select_plane(&planes, PlaneKind::Primary, 29), None);
        planes.add(placeable(41, PlaneKind::Primary, 0, 0)).unwrap();
        assert_eq!(
            select_plane(&planes, PlaneKind::Primary, 29).map(|plane| plane.id),
            Some(41)
        );
        planes
            .add(placeable(42, PlaneKind::Primary, 29, 0))
            .unwrap();
        assert_eq!(
            select_plane(&planes, PlaneKind::Primary, 29).map(|plane| plane.id),
            Some(42)
        );
        assert_eq!(select_plane(&planes, PlaneKind::Cursor, 29), None);
    }

    /// Overlays on the CRTC or on none are turned off; one another CRTC
    /// shows, a primary, and one without the two properties are not.
    #[test]
    fn the_overlays_to_clear_are_this_crtcs_and_the_free_ones() {
        let mut planes = Planes::empty();
        planes
            .add(placeable(32, PlaneKind::Primary, 29, 100))
            .unwrap();
        planes
            .add(placeable(35, PlaneKind::Overlay, 29, 300))
            .unwrap();
        planes
            .add(placeable(36, PlaneKind::Overlay, 30, 320))
            .unwrap();
        planes
            .add(placeable(37, PlaneKind::Overlay, 0, 340))
            .unwrap();
        planes
            .add(PlaneShape {
                id: 38,
                kind: PlaneKind::Overlay,
                ..NO_PLANE
            })
            .unwrap();
        let (overlays, len) = overlays_to_clear(&planes, 29).unwrap();
        assert_eq!(
            overlays[..len],
            [
                OverlayControl {
                    id: 35,
                    fb_id: 300,
                    crtc_id: 301
                },
                OverlayControl {
                    id: 37,
                    fb_id: 340,
                    crtc_id: 341
                },
            ]
        );
    }

    fn mode(width: u16, height: u16, preferred: bool, name: &str) -> sys::DrmModeInfo {
        let mut mode = sys::DrmModeInfo {
            clock: 0,
            hdisplay: width,
            hsync_start: 0,
            hsync_end: 0,
            htotal: 0,
            hskew: 0,
            vdisplay: height,
            vsync_start: 0,
            vsync_end: 0,
            vtotal: 0,
            vscan: 0,
            vrefresh: 60,
            flags: 0,
            mode_type: if preferred {
                sys::DRM_MODE_TYPE_PREFERRED
            } else {
                0
            },
            name: [0; 32],
        };
        for (slot, byte) in mode.name.iter_mut().zip(name.bytes()) {
            *slot = byte;
        }
        mode
    }

    fn resources(crtcs: &[u32]) -> sys::DrmResources {
        sys::DrmResources {
            crtcs: crtcs.to_vec(),
            connectors: Vec::new(),
        }
    }

    fn encoder(possible_crtcs: u32) -> sys::DrmEncoder {
        sys::DrmEncoder {
            id: 7,
            crtc_id: 0,
            possible_crtcs,
        }
    }

    /// The preferred bit wins even when it is not first, because a driver that
    /// set it is naming the mode the sink actually wants.
    #[test]
    fn the_preferred_mode_is_taken_over_the_first_one() {
        let modes = [
            mode(1920, 1080, false, "1920x1080"),
            mode(1024, 768, true, "1024x768"),
        ];
        let chosen = preferred_mode(&modes).expect("a mode is offered");
        assert_eq!(chosen.hdisplay, 1024);
        assert_eq!(chosen.name(), "1024x768");
        assert!(chosen.is_preferred());
    }

    /// With nothing marked, the kernel's own ordering is the recommendation.
    #[test]
    fn with_no_preferred_mode_the_kernels_first_is_taken() {
        let modes = [
            mode(1280, 800, false, "1280x800"),
            mode(1024, 768, false, "1024x768"),
        ];
        let chosen = preferred_mode(&modes).expect("a mode is offered");
        assert_eq!(chosen.hdisplay, 1280);
    }

    #[test]
    fn a_connector_offering_nothing_selects_no_mode() {
        assert!(preferred_mode(&[]).is_none());
        assert!(fitting_mode(&[], usize::MAX).is_none());
    }

    /// A 5K screen on the machines td runs on, and one whose picture the
    /// machine has no memory for.
    #[test]
    fn a_mode_too_large_for_the_machine_falls_back_to_a_smaller_one() {
        let modes = [
            mode(5120, 2880, true, "5120x2880"),
            mode(5120, 2160, false, "5120x2160"),
            mode(2560, 1440, false, "first"),
            mode(3840, 2160, false, "3840x2160"),
            mode(3840, 2160, false, "second"),
        ];
        let whole = 5120 * 2880 * 4;
        let name = |most| {
            let (mode, preferred) = fitting_mode(&modes, most).expect("a mode is offered");
            assert_eq!(preferred.name(), "5120x2880");
            mode.name().to_string()
        };
        assert_eq!(name(crate::MAX_UI_FRAME_BYTES), "5120x2880");
        assert_eq!(name(whole), "5120x2880");
        assert_eq!(name(whole - 1), "5120x2160");
        assert_eq!(name(32 << 20), "3840x2160");
        assert_eq!(why_shown(&modes[3], 32 << 20), "the largest that fits");
        // Nothing fits: a desktop on the preferred one, which is said.
        assert_eq!(name(0), "5120x2880");
        assert_eq!(why_shown(&modes[0], 0), "as the screen has no smaller one");
    }

    /// The mask indexes the CRTC LIST. A mask of 0b10 must select the second
    /// crtc in the list, not the crtc whose id happens to be 2.
    #[test]
    fn possible_crtcs_indexes_the_list_and_is_not_a_set_of_ids() {
        let resources = resources(&[70, 80, 90]);
        assert_eq!(first_possible_crtc(&encoder(0b010), &resources), Some(80));
        assert_eq!(first_possible_crtc(&encoder(0b100), &resources), Some(90));
        // Were the mask read as ids, a mask naming bit 1 would find nothing
        // here and a mask of 0b1010000... would find id 80. Both are wrong in
        // a way that still returns a valid-looking CRTC.
        assert_eq!(first_possible_crtc(&encoder(0b110), &resources), Some(80));
    }

    #[test]
    fn an_encoder_that_reaches_nothing_selects_no_crtc() {
        assert_eq!(first_possible_crtc(&encoder(0), &resources(&[70])), None);
    }

    /// A card may list more CRTCs than the 32-bit mask can name. The extra
    /// ones are unreachable through this encoder, and asking must not shift
    /// by 32.
    #[test]
    fn a_crtc_past_the_masks_width_is_unreachable_rather_than_undefined() {
        let many: Vec<u32> = (0..40).collect();
        assert_eq!(first_possible_crtc(&encoder(0), &resources(&many)), None);
        assert_eq!(
            first_possible_crtc(&encoder(1 << 31), &resources(&many)),
            Some(31)
        );
    }

    /// `Connected` outranks `Unknown`, which is the kernel's own advice and
    /// the reason the enum is ordered rather than matched.
    #[test]
    fn a_connected_sink_outranks_one_the_kernel_could_not_probe() {
        assert!(Confidence::Connected > Confidence::Unknown);
    }

    #[test]
    fn a_scanout_names_its_connector_the_way_the_kernels_tools_do() {
        let scanout = Scanout {
            connector_id: 31,
            connector_type: 15,
            connector_type_id: 1,
            connection: sys::DRM_MODE_CONNECTED,
            encoder_id: 30,
            crtc_id: 29,
            mode: mode(1280, 800, true, "1280x800"),
            mm_width: 0,
            mm_height: 0,
        };
        assert_eq!(scanout.connector_name(), "Virtual-1");
        let output = scanout.dimensions().expect("a sized mode is an output");
        assert_eq!(output.width, 1280);
        assert_eq!(output.height, 800);
    }

    /// A zero-sized mode is refused where it is read rather than dividing by
    /// zero somewhere further away.
    #[test]
    fn a_mode_with_no_pixels_is_not_an_output() {
        let scanout = Scanout {
            connector_id: 31,
            connector_type: 15,
            connector_type_id: 1,
            connection: sys::DRM_MODE_CONNECTED,
            encoder_id: 30,
            crtc_id: 29,
            mode: mode(0, 800, false, "bad"),
            mm_width: 0,
            mm_height: 0,
        };
        let error = scanout
            .dimensions()
            .expect_err("a zero width is not an output");
        assert!(error.contains("zero width"), "{error}");
    }

    /// The mode name is NUL-padded and the kernel does not promise a
    /// terminator in the last byte, so a name filling the field is read whole.
    #[test]
    fn a_mode_name_filling_the_field_is_not_truncated_by_a_missing_nul() {
        let mut full = mode(640, 480, false, "");
        full.name = [b'x'; 32];
        assert_eq!(full.name().len(), 32);
    }
}
