//! What td holds for one committed client image.
//!
//! A surface's contents are a BUFFER, not a pixel array, and there are two
//! kinds: `ShmSnapshot`, the client's bytes copied out of a wl_shm pool, and
//! `DmabufBuffer`, a client's GPU buffer held by descriptor, which td can
//! neither read nor free the way it reads and frees a copy. td never maps
//! one: the copy helper copies it into a memfd and td reads that into the
//! surface's snapshot (`copier.rs`; applications/hardware-rendering.md, "CPU
//! composition of GPU buffers").
//!
//! Every accessor here answers by an exhaustive `match`, so a third kind is a
//! compile error in THIS module at each accessor that has to answer for it.
//! Be exact about the reach of that: consumers see the answer rather than the
//! kind, so it forces the answers to be written, not the callers to be
//! revisited.
//!
//! The callers that genuinely must change are the CEILINGS, which cannot
//! charge a card's memory in CPU bytes, and that seam is here too:
//! `BufferCharge` is what every buffer ledger counts, and `BufferCeiling` is
//! how each ceiling names its limit per kind. A ceiling is where the compile
//! error for a new kind finally lands, after this module has been made to
//! answer for it first.
//!
//! The one question a dmabuf answers only once a copy has landed — give me
//! linear CPU bytes — says so in its return type rather than by convention.

use std::ops::Deref;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use crate::ledger::{LeaseToken, Room};
use crate::limits::HeldDescriptor;
use crate::output::{Fourcc, DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888};

/// wl_shm's `ARGB8888`, whose alpha is honoured when a surface is composited.
pub const SHM_ARGB8888: u32 = 0;
/// wl_shm's `XRGB8888`, whose fourth byte is ignored.
pub const SHM_XRGB8888: u32 = 1;
pub(crate) const SHM_BYTES_PER_PIXEL: usize = 4;

/// Client pixels copied into td's own memory: tightly packed 4-byte rows,
/// `width` of them per row and `height` rows, in the format the client's
/// `wl_shm` buffer declared.
///
/// The fields are private and the constructor is fallible because three
/// things about them are INVARIANTS something else already relies on, rather
/// than descriptions of what happens to be there: the packing, a non-zero
/// dimension, and the format being one of the two. `Scene::render` walks
/// `chunks_exact(width * 4)` and takes `height` of them, so a value whose
/// length disagreed would silently draw a short or sheared image — the kind
/// of wrong that looks like a rendering bug for a week — and
/// `chunks_exact(0)` panics outright. `pixel_is_opaque` is total only over
/// the two formats.
///
/// No derives: the old `Surface` had none either, and the three that look
/// free are not. `Clone` would put a whole-window deep copy behind a `.`
/// in a compositor whose ingestion story is that td owns exactly one copy;
/// `Debug` would let a stray `{:?}` print megabytes; `PartialEq` would hide
/// a multi-megabyte `memcmp`. Add one when a caller needs it.
pub struct ShmSnapshot {
    version: Option<u64>,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    format: u32,
}

/// Shared by both kinds of private snapshot. Exhaustion disables new
/// cache entries. The runtime lock serializes writes and paints.
fn next_version() -> Option<u64> {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Relaxed, Relaxed, |id| id.checked_add(1))
        .ok()
}

impl ShmSnapshot {
    fn pixels_mut(&mut self) -> &mut [u8] {
        self.version = next_version();
        &mut self.pixels
    }

    /// The copy the ingestion point produces, checked against its own
    /// geometry and against the format roster. `Err` rather than a clamp: a
    /// caller that miscounted has a bug, and drawing its best guess would
    /// hide it.
    pub fn new(
        width: usize,
        height: usize,
        pixels: Vec<u8>,
        format: u32,
    ) -> Result<ShmSnapshot, String> {
        // A zero dimension is refused, not merely empty. `Scene::render`
        // walks `chunks_exact(width * 4)`, and `chunks_exact(0)` PANICS —
        // today unreachable only because every crop derives its width from
        // the surface's own dimensions and `visible_span` returns `None`
        // first, which is a property of a different function. `create_buffer`
        // already rejects both, so this costs nothing and takes the panicking
        // shape out of the crate rather than leaving it fenced off elsewhere.
        if width == 0 || height == 0 {
            return Err(format!(
                "shm snapshot {width}x{height} has a zero dimension"
            ));
        }
        // The format roster is this type's too, for the same reason as the
        // packing: `pixel_is_opaque` is total only over these two, and a
        // third value would BLEND rather than being drawn opaque as the old
        // renderer did — a silent change of appearance rather than an error.
        // `server.rs` admits no others either, and that check staying there
        // is what makes a client's bad format a protocol error; this one is
        // what makes the invariant hold at every construction site.
        if !matches!(format, SHM_ARGB8888 | SHM_XRGB8888) {
            return Err(format!("shm snapshot format {format} is not XRGB or ARGB"));
        }
        let row = width
            .checked_mul(SHM_BYTES_PER_PIXEL)
            .ok_or_else(|| "shm snapshot row overflow".to_string())?;
        let total = row
            .checked_mul(height)
            .ok_or_else(|| "shm snapshot size overflow".to_string())?;
        if pixels.len() != total {
            return Err(format!(
                "shm snapshot {width}x{height} needs {total} bytes, not {}",
                pixels.len()
            ));
        }
        Ok(ShmSnapshot {
            version: next_version(),
            width,
            height,
            pixels,
            format,
        })
    }
}

/// `DRM_FORMAT_MOD_LINEAR`: rows laid out one after another at a stride,
/// which is the only layout the CPU composition path can read.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// How many planes `zwp_linux_buffer_params_v1` lets a buffer name. The
/// protocol's limit, so the plane array's length is the invariant.
pub const MAX_DMABUF_PLANES: usize = 4;

/// One plane of a client's dmabuf: its descriptor, where its first row
/// starts, how far apart rows are, and the dmabuf's own size as the
/// importer measured it. td holds the descriptor and never maps it: a
/// client still owns that memory (applications/hardware-rendering.md,
/// "CPU composition of GPU buffers").
pub struct DmabufPlane {
    fd: OwnedFd,
    offset: u32,
    stride: u32,
    size: u64,
    _held: Option<HeldDescriptor>,
}

impl DmabufPlane {
    /// What `zwp_linux_buffer_params_v1`'s import builds (`dmabuf::import`).
    pub fn new(fd: OwnedFd, offset: u32, stride: u32, size: u64) -> DmabufPlane {
        DmabufPlane {
            fd,
            offset,
            stride,
            size,
            _held: None,
        }
    }

    /// Count the descriptor for as long as the plane keeps it open.
    pub(crate) fn counted(mut self, held: HeldDescriptor) -> DmabufPlane {
        self._held = Some(held);
        self
    }
}

/// Why a dmabuf's description was refused. `Copy` and without text, so a
/// refusal allocates nothing (td-alloc/DESIGN.md).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmabufRefusal {
    ZeroDimension,
    /// Not XRGB8888 or ARGB8888, the two formats the opacity rule answers.
    Format,
    /// Not `DRM_FORMAT_MOD_LINEAR`.
    Modifier,
    /// The format's planes, no more and no fewer: one, in the first slot.
    PlaneCount,
    /// A row narrower than the image, or rows reaching past the dmabuf.
    PlaneBounds,
}

/// A client's GPU buffer, held by descriptor: the
/// `Dmabuf { planes, fourcc, modifier, fences }` of
/// applications/hardware-rendering.md, "Accepting GPU buffers". The fence
/// belongs to the commit that waits on it rather than to the buffer, which a
/// client may commit again.
///
/// The constructor checks what the accessors rely on, as `ShmSnapshot::new`
/// does: a non-zero size, a format `pixel_is_opaque` is total over, the one
/// layout CPU composition can read, and planes whose rows lie inside their
/// dmabufs. Advertising a format and failing to composite it is never
/// acceptable, so this roster widens only with a path that composites more.
///
/// No derives, for `ShmSnapshot`'s reasons; `Clone` would also duplicate
/// descriptors behind a `.`.
pub struct DmabufBuffer {
    image: DmabufImage,
    // Read by the placements that consume a tiled dmabuf: a plane and
    // `td-gpu` (applications/hardware-rendering.md).
    #[allow(dead_code)]
    modifier: u64,
    planes: [Option<DmabufPlane>; MAX_DMABUF_PLANES],
}

/// What a dmabuf is without its memory: its size and what holding it costs.
#[derive(Clone, Copy)]
pub struct DmabufImage {
    width: usize,
    height: usize,
    fourcc: Fourcc,
    device_bytes: usize,
    /// The packed `width * 4 * height` copy CPU composition holds.
    packed_bytes: usize,
}

impl DmabufImage {
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// What holding this dmabuf costs: its whole allocation, in device
    /// memory.
    pub fn charge(&self) -> BufferCharge {
        BufferCharge::dmabuf(self.device_bytes)
    }

    /// What CPU composition keeps for this buffer in td's own memory: its
    /// packed snapshot, `width * 4 * height` bytes. The memory a copy is
    /// written to on the way is counted apart (`Runtime::destination_room`).
    pub fn composition_charge(&self) -> BufferCharge {
        BufferCharge::composition(self.packed_bytes)
    }
}

impl Deref for DmabufBuffer {
    type Target = DmabufImage;

    fn deref(&self) -> &DmabufImage {
        &self.image
    }
}

impl DmabufBuffer {
    pub fn new(
        width: usize,
        height: usize,
        fourcc: Fourcc,
        modifier: u64,
        planes: [Option<DmabufPlane>; MAX_DMABUF_PLANES],
    ) -> Result<DmabufBuffer, DmabufRefusal> {
        if width == 0 || height == 0 {
            return Err(DmabufRefusal::ZeroDimension);
        }
        if fourcc != DRM_FORMAT_XRGB8888 && fourcc != DRM_FORMAT_ARGB8888 {
            return Err(DmabufRefusal::Format);
        }
        if modifier != DRM_FORMAT_MOD_LINEAR {
            return Err(DmabufRefusal::Modifier);
        }
        let [Some(plane), None, None, None] = &planes else {
            return Err(DmabufRefusal::PlaneCount);
        };
        let size = usize::try_from(plane.size).map_err(|_| DmabufRefusal::PlaneBounds)?;
        let row = width
            .checked_mul(SHM_BYTES_PER_PIXEL)
            .ok_or(DmabufRefusal::PlaneBounds)?;
        let stride = usize::try_from(plane.stride).map_err(|_| DmabufRefusal::PlaneBounds)?;
        let offset = usize::try_from(plane.offset).map_err(|_| DmabufRefusal::PlaneBounds)?;
        if stride < row {
            return Err(DmabufRefusal::PlaneBounds);
        }
        let end = stride
            .checked_mul(height.saturating_sub(1))
            .and_then(|rows| rows.checked_add(row))
            .and_then(|span| span.checked_add(offset))
            .ok_or(DmabufRefusal::PlaneBounds)?;
        if end > size {
            return Err(DmabufRefusal::PlaneBounds);
        }
        let packed_bytes = row.checked_mul(height).ok_or(DmabufRefusal::PlaneBounds)?;
        Ok(DmabufBuffer {
            image: DmabufImage {
                width,
                height,
                fourcc,
                // The dmabuf's size, not the image's: what the client made td
                // hold is the whole allocation.
                device_bytes: size,
                packed_bytes,
            },
            modifier,
            planes,
        })
    }
}

/// What a set of buffers costs, kept PER KIND rather than as one number.
///
/// applications/hardware-rendering.md's accounting row: counting CPU bytes is
/// the wrong unit the moment a buffer lives on a card. A dmabuf occupies no
/// compositor memory and some quantity of device memory, so a ceiling that
/// added the two would be adding different things, and one that kept counting
/// only compositor bytes would be unbounded in the resource that actually ran
/// out.
///
/// Two quantities per kind, which is the row's "per buffer type and per
/// outstanding lifetime": how much is held, and how many holdings there are.
/// The second is not derivable from the first — a thousand one-pixel cursors
/// and one window can cost the same bytes and are not the same problem.
///
/// A dmabuf td composites on the CPU also holds td's own memory: its
/// snapshot, `composition_bytes`, which are
/// host bytes that are neither a copied buffer of their own nor the
/// dmabuf's device memory.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BufferCharge {
    shm_bytes: usize,
    shm_held: usize,
    dmabuf_bytes: usize,
    dmabuf_held: usize,
    composition_bytes: usize,
}

impl BufferCharge {
    pub fn none() -> BufferCharge {
        BufferCharge::default()
    }

    /// One `wl_shm` holding of a known size, for the reservation a commit
    /// takes BEFORE the copy exists. Naming the kind at the call site is the
    /// point: a caller reserving for a kind whose cost is not host bytes has
    /// to say so rather than passing a number that looks like any other.
    pub fn shm(bytes: usize) -> BufferCharge {
        BufferCharge {
            shm_bytes: bytes,
            shm_held: 1,
            ..BufferCharge::none()
        }
    }

    /// One dmabuf holding: the dmabuf's size, counted once per held buffer.
    pub fn dmabuf(bytes: usize) -> BufferCharge {
        BufferCharge {
            dmabuf_bytes: bytes,
            dmabuf_held: 1,
            ..BufferCharge::none()
        }
    }

    /// What CPU composition of a dmabuf keeps in td's memory, its
    /// snapshot: host bytes, and no holding of its own,
    /// since the dmabuf it copies is the holding.
    pub fn composition(bytes: usize) -> BufferCharge {
        BufferCharge {
            composition_bytes: bytes,
            ..BufferCharge::none()
        }
    }

    /// Bytes of td's OWN address space. Named for the resource rather than
    /// for the kind, because that is what a ceiling on it bounds, and a kind
    /// whose bytes are not td's contributes nothing here BY DESIGN — it needs
    /// a ceiling of its own rather than a share of this one. Copies and what
    /// CPU composition of a dmabuf holds are both td's bytes; saturating, so
    /// a total that cannot be counted refuses.
    pub fn host_bytes(self) -> usize {
        let BufferCharge {
            shm_bytes,
            shm_held: _,
            dmabuf_bytes: _,
            dmabuf_held: _,
            composition_bytes,
        } = self;
        shm_bytes.saturating_add(composition_bytes)
    }

    /// Bytes of client dmabufs td holds, which are none of td's own address
    /// space.
    pub fn device_bytes(self) -> usize {
        let BufferCharge {
            shm_bytes: _,
            shm_held: _,
            dmabuf_bytes,
            dmabuf_held: _,
            composition_bytes: _,
        } = self;
        dmabuf_bytes
    }

    /// How many copies this charge is holding: the readiness evidence's
    /// copied-buffer count, which a dmabuf is not, snapshot or none.
    pub fn copies(self) -> usize {
        let BufferCharge {
            shm_bytes: _,
            shm_held,
            dmabuf_bytes: _,
            dmabuf_held: _,
            composition_bytes: _,
        } = self;
        shm_held
    }

    /// How many buffers this charge is holding, across every kind. The
    /// evidence reports copies alone (`copies`), so only tests ask this.
    #[cfg(test)]
    pub fn held(self) -> usize {
        let BufferCharge {
            shm_bytes: _,
            shm_held,
            dmabuf_bytes: _,
            dmabuf_held,
            composition_bytes: _,
        } = self;
        shm_held.saturating_add(dmabuf_held)
    }

    pub fn checked_add(self, other: BufferCharge) -> Option<BufferCharge> {
        Some(BufferCharge {
            shm_bytes: self.shm_bytes.checked_add(other.shm_bytes)?,
            shm_held: self.shm_held.checked_add(other.shm_held)?,
            dmabuf_bytes: self.dmabuf_bytes.checked_add(other.dmabuf_bytes)?,
            dmabuf_held: self.dmabuf_held.checked_add(other.dmabuf_held)?,
            composition_bytes: self
                .composition_bytes
                .checked_add(other.composition_bytes)?,
        })
    }

    pub fn checked_sub(self, other: BufferCharge) -> Option<BufferCharge> {
        Some(BufferCharge {
            shm_bytes: self.shm_bytes.checked_sub(other.shm_bytes)?,
            shm_held: self.shm_held.checked_sub(other.shm_held)?,
            dmabuf_bytes: self.dmabuf_bytes.checked_sub(other.dmabuf_bytes)?,
            dmabuf_held: self.dmabuf_held.checked_sub(other.dmabuf_held)?,
            composition_bytes: self
                .composition_bytes
                .checked_sub(other.composition_bytes)?,
        })
    }

    /// Never past the maximum. For the running totals that have no caller to
    /// fail to, where an add that silently kept its previous value would
    /// UNDER-count, which is the direction that admits.
    ///
    /// Saturating is the safe direction only where the total is then
    /// compared against a ceiling — `cursor_fits`, which over-estimates and
    /// so refuses. The refund sweeps in `remove_client` accumulate with this
    /// too, and there saturation would over-refund; that is fail-open, and it
    /// is unreachable rather than guarded, because a refund is bounded by the
    /// total it was admitted under and every ceiling is far below `usize`.
    /// `commit_cursor`'s add is neither: it maintains a total nothing admits
    /// on, so saturation there costs a report rather than a decision.
    pub fn saturating_add(self, other: BufferCharge) -> BufferCharge {
        BufferCharge {
            shm_bytes: self.shm_bytes.saturating_add(other.shm_bytes),
            shm_held: self.shm_held.saturating_add(other.shm_held),
            dmabuf_bytes: self.dmabuf_bytes.saturating_add(other.dmabuf_bytes),
            dmabuf_held: self.dmabuf_held.saturating_add(other.dmabuf_held),
            composition_bytes: self
                .composition_bytes
                .saturating_add(other.composition_bytes),
        }
    }

    /// Never below zero. For the teardown sweeps, which must not fail.
    pub fn saturating_sub(self, other: BufferCharge) -> BufferCharge {
        BufferCharge {
            shm_bytes: self.shm_bytes.saturating_sub(other.shm_bytes),
            shm_held: self.shm_held.saturating_sub(other.shm_held),
            dmabuf_bytes: self.dmabuf_bytes.saturating_sub(other.dmabuf_bytes),
            dmabuf_held: self.dmabuf_held.saturating_sub(other.dmabuf_held),
            composition_bytes: self
                .composition_bytes
                .saturating_sub(other.composition_bytes),
        }
    }

    /// Whether this charge fits under `ceiling`, every kind at once.
    ///
    /// Both sides are destructured without `..` deliberately, and that is
    /// what carries applications/hardware-rendering.md's accounting row out
    /// to the callers. A new kind adds a field to the charge, which stops THIS
    /// function compiling; answering for it means giving `BufferCeiling` a
    /// limit of its own, which stops every BUFFER ceiling compiling until its
    /// author says what that ceiling allows of the new resource. Ceilings over
    /// things that are not buffers — a `wl_shm` pool's bytes, a deferred-event
    /// queue's — are unaffected, and should be: they bound one resource that
    /// has no kind.
    ///
    /// An accessor returning one total could not do that: summing the fields
    /// would compile, and would quietly bound a card's memory in CPU bytes at
    /// every ceiling at once.
    ///
    /// The holdings are discarded HERE and nowhere silently. A copy is
    /// released at its commit, so `shm_held` tracks live surfaces, which
    /// `MAX_OBJECTS` already bounds. A dmabuf is held for as long as a
    /// placement may read it, and what bounds those outstanding lifetimes is
    /// their device memory, `dmabuf_bytes`: a count of buffers would admit a
    /// client's few huge ones and refuse its many small ones, which is the
    /// wrong way round for memory.
    ///
    /// A copy and what CPU composition of a dmabuf holds are both td's own
    /// bytes, so both answer to the ceiling's host limit, together.
    pub fn fits(self, ceiling: BufferCeiling) -> bool {
        let BufferCharge {
            shm_bytes,
            shm_held: _,
            dmabuf_bytes,
            dmabuf_held: _,
            composition_bytes,
        } = self;
        let BufferCeiling {
            host_bytes,
            device_bytes,
        } = ceiling;
        shm_bytes.saturating_add(composition_bytes) <= host_bytes && dmabuf_bytes <= device_bytes
    }
}

/// What one ceiling allows, per kind.
///
/// Written as a struct literal at each ceiling rather than passed as a number,
/// so that adding a kind is a question each ceiling has to answer separately.
/// No `BufferCharge` can answer it on a ceiling's behalf: a limit on device
/// memory has nothing to do with how much of td's own address space the same
/// ceiling was protecting, and the two are not exchangeable at any rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BufferCeiling {
    /// Bytes of td's own address space this ceiling allows.
    pub host_bytes: usize,
    /// Bytes of client dmabufs this ceiling lets td hold.
    pub device_bytes: usize,
}

/// One committed client image, by kind. See the module comment.
pub enum SurfaceBuffer {
    /// Client bytes copied out of a `wl_shm` pool. td owns the copy, so the
    /// client's buffer is released at commit and its lifetime ends there.
    Shm(ShmSnapshot, Option<Room>),
    /// A client's GPU buffer, which td holds rather than copies, with the
    /// lease that holds it and the snapshot the copy helper's copies fill.
    /// Nothing constructs one over the wire before `zwp_linux_dmabuf_v1` is
    /// advertised.
    Dmabuf(HeldDmabuf),
    /// No pixels: the window is drawn plain at its size.
    Plain(PlainWindow),
}

/// Why a surface shows the plain window instead of what its client drew.
/// Never the client's end: DESIGN.md, "Picture budgets".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Unshown {
    /// The picture budget has no room for it, until some is given back.
    Pictures,
    /// The budget for held GPU buffers had none when it was committed.
    GpuBuffers,
    /// A side is past the largest td shows.
    Oversized,
}

impl Unshown {
    /// What the title band says before the window's own name.
    pub(crate) fn note(self) -> &'static str {
        match self {
            Unshown::Pictures | Unshown::GpuBuffers => "[not enough memory to show] ",
            Unshown::Oversized => "[too large to show] ",
        }
    }
}

/// A committed image td has no pixels of. The room of the picture
/// it replaced stays its own, to go back to at that size.
pub struct PlainWindow {
    width: usize,
    height: usize,
    why: Unshown,
    waiting: Option<WaitingShm>,
    kept: Option<Room>,
}

/// The shm buffer a plain window reads once there is room, not given back
/// before that, and its place among the surfaces that wait.
pub(crate) struct WaitingShm {
    pub(crate) buffer: crate::server::Buffer,
    /// Gives the buffer back once dropped, as a dmabuf's does.
    pub(crate) _lease: Arc<LeaseToken>,
    pub(crate) since: u64,
}

/// Whether a dmabuf surface may have a picture. Its room is what a picture
/// is kept in, so one that waits can be given none.
pub(crate) enum Place {
    /// Among the surfaces that wait for room, since then, with the room of
    /// the picture it replaced.
    Waits(u64, Option<Room>),
    Has(Room),
}

/// A dmabuf as a surface holds it: the buffer, shared with every other
/// holder of the same client buffer, the lease token, when the runtime
/// leased it, and the last copied pixels — packed `width * 4` rows of the
/// buffer's geometry — once a copy has landed (`Runtime::finish_copy`).
pub struct HeldDmabuf {
    image: DmabufImage,
    /// None once it was given back, copied (`Surface::let_go_copied`).
    buffer: Option<Arc<DmabufBuffer>>,
    lease: Option<Arc<LeaseToken>>,
    place: Place,
    snapshot: Option<Vec<u8>>,
    gpu: Option<crate::drm::Snapshot>,
    version: Option<u64>,
    patch: Option<(u64, DamageRect)>,
}

impl Deref for HeldDmabuf {
    type Target = DmabufImage;

    fn deref(&self) -> &DmabufImage {
        &self.image
    }
}

impl HeldDmabuf {
    /// Use bulk reads from write-combined memory. Skip the largest
    /// incoming rectangle without assuming anything about gaps.
    fn retain_pixels(&self, damage: &[DamageRect]) -> Option<(Vec<u8>, usize)> {
        let source = self.gpu.as_ref()?.pixels().get(..self.packed_bytes)?;
        let admission = crate::allocation::Alloc::UNLIMITED;
        let mut pixels = crate::allocation::filled_vec(&admission, source.len(), 0u8).ok()?;
        let Some(covered) = damage.iter().max_by_key(|r| r.area()) else {
            pixels.copy_from_slice(source);
            return Some((pixels, source.len()));
        };
        let bounds = DamageRect {
            x0: 0,
            y0: 0,
            x1: self.width as i64,
            y1: self.height as i64,
        };
        let restored = if covered.contains(&bounds) {
            0
        } else {
            repair_outside(source, &mut pixels, self.width, bounds, *covered)?
        };
        Some((pixels, restored))
    }
}

/// What a committed buffer became: a surface of its own or an in-place
/// update with damage in buffer pixels. A dmabuf keeping its snapshot
/// has no pixel damage until its copy lands. It lives on the
/// stack for one commit, so the larger variant is held by value.
#[allow(clippy::large_enum_variant)]
pub enum Contents {
    Copied(Surface),
    Refilled(DamageRegion),
}

/// Which pixels of a buffer composite opaque, as `Surface::opacity` answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opacity {
    /// Every pixel, whatever its fourth byte holds.
    Opaque,
    /// Those whose alpha byte is `u8::MAX`.
    Alpha,
}

/// What a surface holds. A newtype over the buffer rather than the buffer
/// itself, so the scene's vocabulary stays "surface" while the thing it holds
/// gains kinds.
pub struct Surface {
    pub(crate) description: Option<String>,
    buffer: SurfaceBuffer,
    /// The surface's opaque region covers the whole buffer
    /// (`wl_surface.set_opaque_region`), which the scene sets whenever the
    /// region or the buffer changes. An opaque region is the client's
    /// promise, so a covered buffer composites as `XRGB8888` does.
    opaque_cover: bool,
}

impl Surface {
    /// The copied-pixel surface.
    pub fn shm(snapshot: ShmSnapshot) -> Surface {
        Surface {
            buffer: SurfaceBuffer::Shm(snapshot, None),
            opaque_cover: false,
            description: None,
        }
    }

    /// The same, its pixels in `room`.
    pub(crate) fn shm_in(room: Room, snapshot: ShmSnapshot) -> Surface {
        Surface {
            buffer: SurfaceBuffer::Shm(snapshot, Some(room)),
            opaque_cover: false,
            description: None,
        }
    }

    /// A copy as a cursor's image, which is no picture: the scene bounds it
    /// (`Scene::commit_cursor`).
    pub(crate) fn leave_room(&mut self) {
        if let SurfaceBuffer::Shm(_, room) = &mut self.buffer {
            *room = None;
        }
    }

    /// A surface holding a client's dmabuf, and the lease's token for as
    /// long as the surface lives. With room it shows `snapshot` until its
    /// own first copy lands: the last copied pixels of a surface it replaced
    /// at the same geometry (applications/hardware-rendering.md, "Unreadable
    /// clients"). A snapshot of any other length is dropped rather than
    /// drawn sheared; with none the renderer draws its placeholder.
    pub(crate) fn dmabuf(
        buffer: Arc<DmabufBuffer>,
        lease: Option<Arc<LeaseToken>>,
        place: Place,
        snapshot: Option<Vec<u8>>,
    ) -> Surface {
        let snapshot = snapshot
            .filter(|pixels| matches!(place, Place::Has(_)) && pixels.len() == buffer.packed_bytes);
        Surface {
            buffer: SurfaceBuffer::Dmabuf(HeldDmabuf {
                image: buffer.image,
                buffer: Some(buffer),
                lease,
                place,
                version: snapshot.as_ref().and_then(|_| next_version()),
                gpu: None,
                patch: None,
                snapshot,
            }),
            opaque_cover: false,
            description: None,
        }
    }

    /// A plain window of this size. Both sides are at least one, as every
    /// buffer's are.
    pub(crate) fn plain(
        width: usize,
        height: usize,
        why: Unshown,
        waiting: Option<WaitingShm>,
    ) -> Surface {
        Surface {
            buffer: SurfaceBuffer::Plain(PlainWindow {
                width,
                height,
                why,
                waiting,
                kept: None,
            }),
            opaque_cover: false,
            description: None,
        }
    }

    /// The surface's place among those waiting for room, if it waits.
    pub(crate) fn waits_since(&self) -> Option<u64> {
        match &self.buffer {
            SurfaceBuffer::Shm(..) => None,
            SurfaceBuffer::Dmabuf(held) => match &held.place {
                Place::Waits(since, _) => Some(*since),
                Place::Has(_) => None,
            },
            SurfaceBuffer::Plain(plain) => plain.waiting.as_ref().map(|waiting| waiting.since),
        }
    }

    /// Why the surface shows the plain window, if that is lasting: a dmabuf
    /// whose first copy is on its way is not.
    pub(crate) fn unshown(&self) -> Option<Unshown> {
        match &self.buffer {
            SurfaceBuffer::Shm(..) => None,
            SurfaceBuffer::Dmabuf(_) => self.waits_since().map(|_| Unshown::Pictures),
            SurfaceBuffer::Plain(plain) => Some(plain.why),
        }
    }

    /// The room its picture has.
    #[cfg(test)]
    pub(crate) fn room(&self) -> usize {
        match &self.buffer {
            SurfaceBuffer::Shm(_, room) => room.as_ref().map_or(0, Room::bytes),
            SurfaceBuffer::Dmabuf(held) => match &held.place {
                Place::Waits(_, kept) => kept.as_ref().map_or(0, Room::bytes),
                Place::Has(room) => room.bytes(),
            },
            SurfaceBuffer::Plain(plain) => plain.kept.as_ref().map_or(0, Room::bytes),
        }
    }

    /// What showing the surface holds of td's own memory.
    pub(crate) fn picture_bytes(&self) -> usize {
        match &self.buffer {
            SurfaceBuffer::Shm(shm, _) => shm.pixels.len(),
            SurfaceBuffer::Dmabuf(held) => held.composition_charge().host_bytes(),
            SurfaceBuffer::Plain(plain) => plain
                .width
                .saturating_mul(plain.height)
                .saturating_mul(SHM_BYTES_PER_PIXEL),
        }
    }

    /// The shm buffer a plain window waits with, to be read now: it waits
    /// no longer, whatever the read says.
    pub(crate) fn take_waiting(&mut self) -> Option<WaitingShm> {
        match &mut self.buffer {
            SurfaceBuffer::Plain(plain) => plain.waiting.take(),
            SurfaceBuffer::Shm(..) | SurfaceBuffer::Dmabuf(_) => None,
        }
    }

    /// Whether the client's shm buffer stays with this surface.
    pub(crate) fn keeps_buffer(&self) -> bool {
        matches!(&self.buffer, SurfaceBuffer::Plain(plain) if plain.waiting.is_some())
    }

    /// A waiting dmabuf surface was given `room`: its picture may be copied.
    pub(crate) fn end_wait(&mut self, room: Room) {
        if let SurfaceBuffer::Dmabuf(held) = &mut self.buffer {
            held.place = Place::Has(room);
        }
    }

    /// The room of the picture this surface shows or kept, for the one that
    /// replaces it at once.
    pub(crate) fn take_room(&mut self) -> Option<Room> {
        match &mut self.buffer {
            SurfaceBuffer::Shm(_, room) => room.take(),
            SurfaceBuffer::Dmabuf(held) => {
                match std::mem::replace(&mut held.place, Place::Waits(0, None)) {
                    Place::Has(room) => Some(room),
                    Place::Waits(_, kept) => kept,
                }
            }
            SurfaceBuffer::Plain(plain) => plain.kept.take(),
        }
    }

    /// A plain window that keeps the room of the picture it replaces.
    pub(crate) fn keeping(mut self, room: Option<Room>) -> Surface {
        if let SurfaceBuffer::Plain(plain) = &mut self.buffer {
            plain.kept = room;
        }
        self
    }

    /// Whether a copy is due however still the program is: it has room for a
    /// picture and no pixels yet, or its buffer is held until it is copied.
    pub(crate) fn waits_for_copy(&self) -> bool {
        matches!(&self.buffer, SurfaceBuffer::Dmabuf(held)
            if matches!(held.place, Place::Has(_))
                && (held.snapshot.is_none() && held.gpu.is_none()
                    || held.lease.as_ref().is_some_and(|lease| lease.until_copied())))
    }

    /// A client's buffer held past the budget goes back now that its pixels
    /// are copied.
    pub(crate) fn let_go_copied(&mut self) {
        if let SurfaceBuffer::Dmabuf(held) = &mut self.buffer {
            if held
                .lease
                .as_ref()
                .is_some_and(|lease| lease.until_copied())
            {
                held.buffer = None;
                held.lease = None;
            }
        }
    }

    /// As it leaves the scene with its role, though its surface keeps it:
    /// nobody copies it now, so a buffer held only until then goes back.
    pub(crate) fn uncopied(mut self) -> Surface {
        if !self.lease().is_some_and(LeaseToken::until_copied) {
            return self;
        }
        if self.has_snapshot() {
            self.let_go_copied();
            return self;
        }
        let room = self.take_room();
        Surface::plain(self.width(), self.height(), Unshown::GpuBuffers, None).keeping(room)
    }

    /// The dmabuf this surface shows and a clone of its lease token, for a
    /// copy that reads it: `None` for a copy's surface, and once it went back.
    pub(crate) fn held_dmabuf(&self) -> Option<(Arc<DmabufBuffer>, Option<Arc<LeaseToken>>)> {
        match &self.buffer {
            SurfaceBuffer::Shm(..) | SurfaceBuffer::Plain(_) => None,
            SurfaceBuffer::Dmabuf(held) => Some((
                Arc::clone(held.buffer.as_ref()?),
                held.lease.as_ref().map(Arc::clone),
            )),
        }
    }

    /// The token of the dmabuf this surface shows.
    pub(crate) fn lease(&self) -> Option<&LeaseToken> {
        match &self.buffer {
            SurfaceBuffer::Shm(..) | SurfaceBuffer::Plain(_) => None,
            SurfaceBuffer::Dmabuf(held) => held.lease.as_deref(),
        }
    }

    /// What holds a client's buffer for this surface, shown or waiting.
    #[cfg(test)]
    pub(crate) fn token(&self) -> Option<*const LeaseToken> {
        match &self.buffer {
            SurfaceBuffer::Shm(..) => None,
            SurfaceBuffer::Dmabuf(held) => held.lease.as_ref().map(Arc::as_ptr),
            SurfaceBuffer::Plain(plain) => plain
                .waiting
                .as_ref()
                .map(|waiting| Arc::as_ptr(&waiting._lease)),
        }
    }

    /// Whether this surface shows a client dmabuf.
    pub(crate) fn is_dmabuf(&self) -> bool {
        matches!(self.buffer, SurfaceBuffer::Dmabuf(_))
    }

    /// Whether this is a dmabuf surface with a landed copy.
    pub(crate) fn has_snapshot(&self) -> bool {
        match &self.buffer {
            SurfaceBuffer::Shm(..) | SurfaceBuffer::Plain(_) => false,
            SurfaceBuffer::Dmabuf(held) => held.snapshot.is_some() || held.gpu.is_some(),
        }
    }

    /// Switch the backing and lease in place only when the scene charge
    /// and the interpretation of the retained snapshot stay the same.
    pub(crate) fn replace_dmabuf(
        &mut self,
        buffer: &Arc<DmabufBuffer>,
        lease: Option<&Arc<LeaseToken>>,
    ) -> bool {
        let SurfaceBuffer::Dmabuf(held) = &mut self.buffer else {
            return false;
        };
        if (held.snapshot.is_none() && held.gpu.is_none())
            || held.width != buffer.width
            || held.height != buffer.height
            || held.fourcc != buffer.fourcc
            || held.device_bytes != buffer.device_bytes
        {
            return false;
        }
        held.buffer = Some(Arc::clone(buffer));
        held.lease = lease.map(Arc::clone);
        true
    }

    /// The pixels a dmabuf of `width` by `height` replacing this surface
    /// may show until its own copy lands: a dmabuf's snapshot, moved out,
    /// since this surface is about to go, or a copy's bytes, duplicated
    /// once, since a copy must keep its own (`ShmSnapshot`'s invariants).
    /// `None` for another geometry, no landed copy, or a duplicate the
    /// allocator refused.
    pub(crate) fn take_pixels_for(&mut self, width: usize, height: usize) -> Option<Vec<u8>> {
        if self.width() != width || self.height() != height {
            return None;
        }
        match &mut self.buffer {
            SurfaceBuffer::Dmabuf(held) => {
                if held.gpu.is_some() {
                    let (pixels, _) = held.retain_pixels(&[])?;
                    held.gpu = None;
                    return Some(pixels);
                }
                held.snapshot.take()
            }
            SurfaceBuffer::Plain(_) => None,
            SurfaceBuffer::Shm(shm, _) => {
                crate::allocation::copy_vec(&crate::allocation::Alloc::UNLIMITED, &shm.pixels).ok()
            }
        }
    }

    pub(crate) fn gpu_snapshot(&self) -> Option<&crate::drm::Snapshot> {
        match &self.buffer {
            SurfaceBuffer::Dmabuf(held) => held.gpu.as_ref(),
            _ => None,
        }
    }

    /// Previous writes a spare lacks, unless the new crop covers them all.
    pub(crate) fn snapshot_repair(
        &self,
        version: Option<u64>,
        written: DamageRect,
    ) -> Option<DamageRect> {
        let repair = version
            .and_then(|v| self.changes_since(v))
            .unwrap_or(DamageRect {
                x0: 0,
                y0: 0,
                x1: self.width() as i64,
                y1: self.height() as i64,
            });
        (!repair.is_empty() && !written.contains(&repair)).then_some(repair)
    }

    /// Publish a completed image. The old front becomes the next spare.
    pub(crate) fn install_snapshot(
        &mut self,
        mut image: crate::drm::Snapshot,
        region: &DamageRegion,
    ) -> Result<(Option<crate::drm::Snapshot>, usize), &'static str> {
        let [rect] = region.rects() else {
            return Err("expected one GPU crop");
        };
        let mut restored = 0;
        if let Some(repair) = self.snapshot_repair(image.version, *rect) {
            let old = self.linear_bytes().ok_or("missing previous GPU snapshot")?;
            restored = repair_outside(old, image.pixels_mut(), self.width(), repair, *rect)
                .ok_or("GPU repair outside snapshot")?;
        }
        let SurfaceBuffer::Dmabuf(
            held @ HeldDmabuf {
                place: Place::Has(_),
                ..
            },
        ) = &mut self.buffer
        else {
            return Err("snapshot target changed");
        };
        let previous = held.version;
        held.version = next_version();
        image.version = held.version;
        held.snapshot = None;
        let spare = held.gpu.take();
        held.gpu = Some(image);
        self.snapshot_landed(previous, region);
        Ok((spare, restored))
    }

    pub(crate) fn gpu_fallback(&self, region: &DamageRegion) -> Option<(Vec<u8>, usize)> {
        let SurfaceBuffer::Dmabuf(held) = &self.buffer else {
            return None;
        };
        held.retain_pixels(region.rects())
    }

    /// Publish only after every read into the replacement has succeeded.
    pub(crate) fn replace_gpu_snapshot(&mut self, pixels: Vec<u8>) -> Result<(), &'static str> {
        let SurfaceBuffer::Dmabuf(
            held @ HeldDmabuf {
                place: Place::Has(_),
                ..
            },
        ) = &mut self.buffer
        else {
            return Err("snapshot target changed");
        };
        if held.gpu.is_none() || pixels.len() != held.packed_bytes {
            return Err("snapshot geometry changed");
        }
        held.snapshot = Some(pixels);
        held.gpu = None;
        held.version = next_version();
        held.patch = None;
        Ok(())
    }

    /// The CPU snapshot slot of a dmabuf with the matching geometry.
    pub(crate) fn snapshot_target(
        &mut self,
        width: usize,
        height: usize,
    ) -> Option<(&mut Option<Vec<u8>>, usize)> {
        match &mut self.buffer {
            SurfaceBuffer::Dmabuf(held)
                if matches!(held.place, Place::Has(_))
                    && held.gpu.is_none()
                    && held.width == width
                    && held.height == height =>
            {
                let bytes = held.packed_bytes;
                held.version = next_version();
                held.patch = None;
                Some((&mut held.snapshot, bytes))
            }
            SurfaceBuffer::Shm(..) | SurfaceBuffer::Dmabuf(_) | SurfaceBuffer::Plain(_) => None,
        }
    }

    /// The same thing the ingestion point builds, in one step, for callers
    /// that have the four pieces and no snapshot to hand.
    pub fn from_shm_pixels(
        width: usize,
        height: usize,
        pixels: Vec<u8>,
        format: u32,
    ) -> Result<Surface, String> {
        Ok(Surface::shm(ShmSnapshot::new(
            width, height, pixels, format,
        )?))
    }

    pub fn width(&self) -> usize {
        match &self.buffer {
            SurfaceBuffer::Shm(shm, _) => shm.width,
            SurfaceBuffer::Plain(plain) => plain.width,
            SurfaceBuffer::Dmabuf(dmabuf) => dmabuf.width,
        }
    }

    pub fn height(&self) -> usize {
        match &self.buffer {
            SurfaceBuffer::Shm(shm, _) => shm.height,
            SurfaceBuffer::Plain(plain) => plain.height,
            SurfaceBuffer::Dmabuf(dmabuf) => dmabuf.height,
        }
    }

    /// What this surface costs, by kind.
    ///
    /// The match is the cost table: a new variant does not compile until it
    /// says what holding one costs. A copy reaches `BufferCharge` through the
    /// same constructor a pre-copy reservation does, which single-sources the
    /// HOLDING; the byte counts agree for a different reason, because
    /// `ShmSnapshot::new` refuses a buffer whose length is not exactly the
    /// geometry the reservation was computed from. A dmabuf costs its whole
    /// allocation in device memory and, since td composites it on the CPU,
    /// its snapshot in td's own: charged whether or
    /// not a copy has landed yet, so a landing never grows a ledger.
    pub fn charge(&self) -> BufferCharge {
        match &self.buffer {
            SurfaceBuffer::Plain(_) => BufferCharge::none(),
            SurfaceBuffer::Shm(shm, _) => BufferCharge::shm(shm.pixels.len()),
            SurfaceBuffer::Dmabuf(dmabuf) if matches!(dmabuf.place, Place::Waits(..)) => {
                BufferCharge::dmabuf(dmabuf.device_bytes)
            }
            SurfaceBuffer::Dmabuf(dmabuf) => BufferCharge::dmabuf(dmabuf.device_bytes)
                .saturating_add(dmabuf.composition_charge()),
        }
    }

    /// The format the client declared, as the number the client named: a
    /// `wl_shm` enumerant or a DRM fourcc, which are different namespaces. It
    /// is for diagnostics. It is NOT the thing to compare when the question
    /// is really about compositing — see `pixel_is_opaque`.
    pub fn format(&self) -> u32 {
        match &self.buffer {
            SurfaceBuffer::Shm(shm, _) => shm.format,
            SurfaceBuffer::Plain(_) => SHM_XRGB8888,
            SurfaceBuffer::Dmabuf(dmabuf) => dmabuf.fourcc.value(),
        }
    }

    /// Whether a pixel carrying this alpha byte is fully opaque.
    ///
    /// The compositing question, asked of the BUFFER rather than answered by
    /// comparing `format()` against `wl_shm` enumerants at the call site.
    /// That distinction is the point: a dmabuf's format is a DRM fourcc, and
    /// a raw comparison against `SHM_ARGB8888` would read a fourcc as a
    /// `wl_shm` number and answer confidently in the wrong namespace — as it
    /// happens, one caller treating every dmabuf as opaque and another
    /// treating none of them so. Here each variant answers in its own
    /// namespace or it does not compile.
    ///
    /// Total by construction: `ShmSnapshot::new` admits only the two formats
    /// a `wl_shm` buffer may declare, and `DmabufBuffer::new` only the two
    /// fourccs with the same layout, so this is not answering for a value it
    /// has not met.
    pub fn pixel_is_opaque(&self, alpha: u8) -> bool {
        if self.opaque_cover {
            return true;
        }
        match &self.buffer {
            SurfaceBuffer::Plain(_) => true,
            SurfaceBuffer::Shm(shm, _) => {
                shm.format == SHM_XRGB8888 || (shm.format == SHM_ARGB8888 && alpha == u8::MAX)
            }
            SurfaceBuffer::Dmabuf(dmabuf) => {
                dmabuf.fourcc == DRM_FORMAT_XRGB8888
                    || (dmabuf.fourcc == DRM_FORMAT_ARGB8888 && alpha == u8::MAX)
            }
        }
    }

    /// `pixel_is_opaque` answered once for the whole buffer, so a renderer
    /// can pick a per-row path without asking per pixel. `Alpha` means a
    /// pixel is opaque exactly when its alpha byte is `u8::MAX`; the test
    /// `opacity_answers_as_pixel_is_opaque_does` holds the two together.
    pub fn opacity(&self) -> Opacity {
        if self.opaque_cover {
            return Opacity::Opaque;
        }
        self.format_opacity()
    }

    /// Whether the format alone makes every pixel opaque, whatever the
    /// opaque region says.
    pub(crate) fn format_is_opaque(&self) -> bool {
        self.format_opacity() == Opacity::Opaque
    }

    fn format_opacity(&self) -> Opacity {
        match &self.buffer {
            SurfaceBuffer::Plain(_) => Opacity::Opaque,
            SurfaceBuffer::Shm(shm, _) if shm.format == SHM_XRGB8888 => Opacity::Opaque,
            SurfaceBuffer::Shm(..) => Opacity::Alpha,
            SurfaceBuffer::Dmabuf(dmabuf) if dmabuf.fourcc == DRM_FORMAT_XRGB8888 => {
                Opacity::Opaque
            }
            SurfaceBuffer::Dmabuf(_) => Opacity::Alpha,
        }
    }

    /// Record whether the surface's opaque region covers this buffer. The
    /// scene's to call, from the region it holds for the surface.
    pub(crate) fn set_opaque_cover(&mut self, covered: bool) {
        self.opaque_cover = covered;
    }

    /// The pixels, tightly packed, if td holds any: a copy's, or the last
    /// copy of a dmabuf the copy helper made. `None` is not an error: it is
    /// a dmabuf whose first copy has not landed, so a caller that only
    /// wanted to blit must take the other path rather than assume.
    pub fn linear_bytes(&self) -> Option<&[u8]> {
        match &self.buffer {
            SurfaceBuffer::Shm(shm, _) => Some(&shm.pixels),
            SurfaceBuffer::Plain(_) => None,
            SurfaceBuffer::Dmabuf(dmabuf) => match &dmabuf.gpu {
                Some(image) => image.pixels().get(..dmabuf.packed_bytes),
                None => dmabuf.snapshot.as_deref(),
            },
        }
    }

    pub(crate) fn snapshot_version(&self) -> Option<u64> {
        match &self.buffer {
            SurfaceBuffer::Shm(shm, _) => shm.version,
            SurfaceBuffer::Plain(_) => None,
            SurfaceBuffer::Dmabuf(held) => held.version,
        }
    }

    /// Record only the writes from a successful landing. A failed read
    /// may already have changed bytes and has no reusable predecessor.
    pub(crate) fn snapshot_landed(&mut self, previous: Option<u64>, region: &DamageRegion) {
        if let SurfaceBuffer::Dmabuf(held) = &mut self.buffer {
            let bounds = region.rects().iter().copied().reduce(|a, b| a.bounding(&b));
            held.patch = previous.zip(bounds);
        }
    }

    /// None requires a full upload. An empty rectangle means no writes.
    pub(crate) fn changes_since(&self, version: u64) -> Option<DamageRect> {
        if self.snapshot_version() == Some(version) {
            return Some(DamageRect::default());
        }
        let SurfaceBuffer::Dmabuf(held) = &self.buffer else {
            return None;
        };
        let (before, damage) = held.patch?;
        (before == version).then_some(damage)
    }

    /// The bytes the next copy of a buffer with this geometry and format
    /// may overwrite in place, so a client's steady stream of same-sized
    /// frames reuses one allocation. `None` for any other shape: the copy
    /// then takes storage of its own. The writer is the ingestion point,
    /// writing what the client committed, so the snapshot's invariants
    /// hold throughout.
    pub(crate) fn refill_target(
        &mut self,
        width: usize,
        height: usize,
        format: u32,
    ) -> Option<&mut [u8]> {
        match &mut self.buffer {
            SurfaceBuffer::Shm(shm, _)
                if shm.width == width && shm.height == height && shm.format == format =>
            {
                Some(shm.pixels_mut())
            }
            SurfaceBuffer::Shm(..) | SurfaceBuffer::Dmabuf(_) | SurfaceBuffer::Plain(_) => None,
        }
    }

    /// The same bytes to write into. Test-only: the compositor edits a
    /// client's image only by refilling it with what the client committed
    /// (`refill_target`); any other write would alter what it committed.
    #[cfg(test)]
    pub fn linear_bytes_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.buffer {
            SurfaceBuffer::Shm(shm, _) => Some(shm.pixels_mut()),
            SurfaceBuffer::Dmabuf(_) | SurfaceBuffer::Plain(_) => None,
        }
    }

    /// A packed XRGB8888 dmabuf surface in an allocation of `device_bytes`,
    /// over `/dev/null`: the descriptor is held and never read.
    #[cfg(test)]
    pub(crate) fn dmabuf_for_test(width: usize, height: usize, device_bytes: usize) -> Surface {
        let buffer = DmabufBuffer::for_test(width, height, device_bytes);
        Surface::dmabuf_of(Arc::new(buffer), None, None)
    }

    /// A dmabuf surface whose picture has room outside every budget.
    #[cfg(test)]
    pub(crate) fn dmabuf_of(
        buffer: Arc<DmabufBuffer>,
        lease: Option<Arc<LeaseToken>>,
        snapshot: Option<Vec<u8>>,
    ) -> Surface {
        let room = Room::for_test(buffer.packed_bytes);
        Surface::dmabuf(buffer, lease, Place::Has(room), snapshot)
    }
}

impl DmabufBuffer {
    /// The one plane's descriptor, the byte offset of its first row and
    /// the distance between rows: what a copy of it reads.
    pub(crate) fn linear_plane(&self) -> Option<(&OwnedFd, u32, u32)> {
        let plane = self.planes.first()?.as_ref()?;
        Some((&plane.fd, plane.offset, plane.stride))
    }

    /// A packed XRGB8888 dmabuf over `file`, a regular file standing in
    /// for its memory: what the test copier reads (`copier::FileCopier`).
    #[cfg(test)]
    pub(crate) fn over_file(width: usize, height: usize, file: std::fs::File) -> DmabufBuffer {
        let size = file.metadata().unwrap().len();
        let stride = u32::try_from(width * SHM_BYTES_PER_PIXEL).unwrap();
        let plane = DmabufPlane::new(OwnedFd::from(file), 0, stride, size);
        DmabufBuffer::new(
            width,
            height,
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_MOD_LINEAR,
            [Some(plane), None, None, None],
        )
        .unwrap()
    }
}

impl DmabufBuffer {
    /// A packed XRGB8888 dmabuf in an allocation of `device_bytes`, over
    /// `/dev/null`: the descriptor is held and never read.
    #[cfg(test)]
    pub(crate) fn for_test(width: usize, height: usize, device_bytes: usize) -> DmabufBuffer {
        let fd = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let stride = u32::try_from(width * SHM_BYTES_PER_PIXEL).unwrap();
        let plane = DmabufPlane::new(fd, 0, stride, u64::try_from(device_bytes).unwrap());
        DmabufBuffer::new(
            width,
            height,
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_MOD_LINEAR,
            [Some(plane), None, None, None],
        )
        .unwrap()
    }

    /// The first plane's descriptor, which carries the buffer's fences:
    /// what a commit exports its sync file from.
    pub fn fence_source(&self) -> Option<&OwnedFd> {
        self.planes.first()?.as_ref().map(|plane| &plane.fd)
    }
}

// The parts of a buffer a commit changed, as a bounded set of rectangles.
// Past `MAX_DAMAGE_RECTS` the set collapses to their bounding box, so
// holding one costs a fixed size whatever a client sends.

/// How many rectangles a region keeps before it collapses to one.
pub const MAX_DAMAGE_RECTS: usize = 16;

/// A half-open rectangle, `x0..x1` by `y0..y1`. Wide enough that a client's
/// `i32` origin plus its `i32` extent cannot overflow.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DamageRect {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
}

/// Restore the previous pixels except for one replacement rectangle.
fn repair_outside(
    old: &[u8],
    spare: &mut [u8],
    width: usize,
    repair: DamageRect,
    written: DamageRect,
) -> Option<usize> {
    let mut copied = 0;
    for y in repair.y0..repair.y1 {
        let split = if (written.y0..written.y1).contains(&y) {
            (
                written.x0.max(repair.x0).min(repair.x1),
                written.x1.max(repair.x0).min(repair.x1),
            )
        } else {
            (repair.x1, repair.x1)
        };
        let row = usize::try_from(y).ok()?.checked_mul(width)?;
        let at = |x| row.checked_add(usize::try_from(x).ok()?)?.checked_mul(4);
        for segment in [repair.x0..split.0, split.1..repair.x1] {
            if !segment.is_empty() {
                let range = at(segment.start)?..at(segment.end)?;
                copied += range.len();
                spare
                    .get_mut(range.start..range.end)?
                    .copy_from_slice(old.get(range)?);
            }
        }
    }
    Some(copied)
}

impl DamageRect {
    /// A request's `x, y, width, height`.
    pub fn from_request(x: i32, y: i32, width: i32, height: i32) -> DamageRect {
        let (x, y) = (i64::from(x), i64::from(y));
        DamageRect {
            x0: x,
            y0: y,
            x1: x.saturating_add(i64::from(width)),
            y1: y.saturating_add(i64::from(height)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    fn contains(&self, other: &DamageRect) -> bool {
        self.x0 <= other.x0 && self.y0 <= other.y0 && other.x1 <= self.x1 && other.y1 <= self.y1
    }

    /// The pixels inside, saturating.
    pub fn area(&self) -> u64 {
        let width = u64::try_from(self.x1.saturating_sub(self.x0)).unwrap_or(0);
        let height = u64::try_from(self.y1.saturating_sub(self.y0)).unwrap_or(0);
        width.saturating_mul(height)
    }

    pub(crate) fn bounding(&self, other: &DamageRect) -> DamageRect {
        DamageRect {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// This rectangle inside `0..width` by `0..height`, if any of it is.
    pub fn clipped(&self, width: usize, height: usize) -> Option<DamageRect> {
        let width = i64::try_from(width).unwrap_or(i64::MAX);
        let height = i64::try_from(height).unwrap_or(i64::MAX);
        let rect = DamageRect {
            x0: self.x0.clamp(0, width),
            y0: self.y0.clamp(0, height),
            x1: self.x1.clamp(0, width),
            y1: self.y1.clamp(0, height),
        };
        (!rect.is_empty()).then_some(rect)
    }
}

/// A bounded union of damage rectangles. Empty rectangles, and rectangles
/// another held one contains, are never held.
#[derive(Clone, Copy, Debug, Default)]
pub struct DamageRegion {
    rects: [DamageRect; MAX_DAMAGE_RECTS],
    count: usize,
}

/// Equal when they hold the same rectangles in the same order; slots past
/// `count` are not part of a region.
impl PartialEq for DamageRegion {
    fn eq(&self, other: &DamageRegion) -> bool {
        self.rects() == other.rects()
    }
}

impl Eq for DamageRegion {}

impl DamageRegion {
    /// None means that the previous contents cannot be trusted.
    pub(crate) fn accrue(owed: &mut Option<Self>, changes: Option<&Self>) {
        match (owed, changes) {
            (Some(region), Some(changes)) => region.union(changes),
            (slot, _) => *slot = None,
        }
    }

    pub fn add(&mut self, rect: DamageRect) {
        if rect.is_empty() || self.rects().iter().any(|held| held.contains(&rect)) {
            return;
        }
        // Drop what the new rectangle contains, keeping the rest in order.
        let mut kept = 0;
        for index in 0..self.count {
            let Some(held) = self.rects.get(index).copied() else {
                break;
            };
            if rect.contains(&held) {
                continue;
            }
            if let Some(slot) = self.rects.get_mut(kept) {
                *slot = held;
            }
            kept = kept.saturating_add(1);
        }
        self.count = kept;
        if let Some(slot) = self.rects.get_mut(self.count) {
            *slot = rect;
            self.count = self.count.saturating_add(1);
            return;
        }
        let bounds = self
            .rects()
            .iter()
            .fold(rect, |all, held| all.bounding(held));
        if let Some(first) = self.rects.first_mut() {
            *first = bounds;
            self.count = 1;
        }
    }

    /// All of a `width` by `height` image.
    pub fn whole(width: usize, height: usize) -> DamageRegion {
        let mut region = DamageRegion::default();
        region.add(DamageRect {
            x0: 0,
            y0: 0,
            x1: i64::try_from(width).unwrap_or(i64::MAX),
            y1: i64::try_from(height).unwrap_or(i64::MAX),
        });
        region
    }

    pub fn union(&mut self, other: &DamageRegion) {
        for rect in other.rects() {
            self.add(*rect);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn rects(&self) -> &[DamageRect] {
        self.rects.get(..self.count).unwrap_or(&[])
    }

    /// The same region inside `0..width` by `0..height`.
    pub fn clipped(&self, width: usize, height: usize) -> DamageRegion {
        let mut clipped = DamageRegion::default();
        for rect in self.rects() {
            if let Some(rect) = rect.clipped(width, height) {
                clipped.add(rect);
            }
        }
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opacity_answers_as_pixel_is_opaque_does() {
        for (format, covered) in [
            (SHM_XRGB8888, false),
            (SHM_ARGB8888, false),
            (SHM_XRGB8888, true),
            (SHM_ARGB8888, true),
        ] {
            let mut surface = Surface::from_shm_pixels(1, 1, vec![0; 4], format).unwrap();
            surface.set_opaque_cover(covered);
            let opacity = surface.opacity();
            // A covered buffer is opaque whatever its format.
            assert_eq!(
                opacity == Opacity::Opaque,
                covered || format == SHM_XRGB8888
            );
            for alpha in 0..=u8::MAX {
                let by_opacity = match opacity {
                    Opacity::Opaque => true,
                    Opacity::Alpha => alpha == u8::MAX,
                };
                assert_eq!(
                    by_opacity,
                    surface.pixel_is_opaque(alpha),
                    "{format} {alpha}"
                );
            }
        }
    }

    #[test]
    fn a_charge_counts_bytes_and_holdings_separately() {
        let big = Surface::from_shm_pixels(4, 4, vec![0; 64], SHM_XRGB8888).unwrap();
        let small = Surface::from_shm_pixels(1, 1, vec![0; 4], SHM_XRGB8888).unwrap();

        let charge = BufferCharge::none()
            .checked_add(big.charge())
            .and_then(|charge| charge.checked_add(small.charge()))
            .unwrap();
        assert_eq!(charge.host_bytes(), 68);
        assert_eq!(charge.held(), 2);

        // Holdings are not derivable from bytes: the same total, twice the
        // buffers, is a different fact about the same client.
        let many = (0..16).fold(BufferCharge::none(), |charge, _| {
            charge.checked_add(small.charge()).unwrap()
        });
        assert_eq!(many.host_bytes(), 64);
        assert_eq!(many.held(), 16);
        assert_eq!(big.charge().host_bytes(), 64);
        assert_eq!(big.charge().held(), 1);
    }

    #[test]
    fn a_charge_returns_to_nothing_when_its_buffers_go() {
        let surface = Surface::from_shm_pixels(2, 2, vec![0; 16], SHM_ARGB8888).unwrap();
        let charge = BufferCharge::none().checked_add(surface.charge()).unwrap();
        assert_ne!(charge, BufferCharge::none());
        assert_eq!(
            charge.checked_sub(surface.charge()),
            Some(BufferCharge::none())
        );
        // And a subtraction that would go negative is refused rather than
        // wrapping into an enormous charge.
        assert_eq!(BufferCharge::none().checked_sub(surface.charge()), None);
        assert_eq!(
            BufferCharge::none().saturating_sub(surface.charge()),
            BufferCharge::none()
        );
    }

    #[test]
    fn a_ledger_that_cannot_add_saturates_rather_than_forgetting() {
        let surface = Surface::from_shm_pixels(1, 1, vec![0; 4], SHM_XRGB8888).unwrap();
        let brim = BufferCharge::shm(usize::MAX);
        // A sweep that cannot represent its own total holds the maximum, so
        // the next ceiling check REFUSES. Keeping the previous total instead
        // would under-count and admit one more — the ledger failing open.
        let over = brim.saturating_add(surface.charge());
        assert_eq!(over.host_bytes(), usize::MAX);
        // The HOLDING still went up: an add that answered the previous total
        // would leave this at one, and that is the fail-open shape.
        assert_eq!(over.held(), 2);
        assert!(!over.fits(BufferCeiling {
            host_bytes: 32 * 1024 * 1024,
            device_bytes: usize::MAX,
        }));
        // Where a caller can answer an error, it gets one instead.
        assert_eq!(brim.checked_add(surface.charge()), None);
        // The same holds for device memory.
        let card = BufferCharge::dmabuf(usize::MAX).saturating_add(BufferCharge::dmabuf(1));
        assert_eq!(card.device_bytes(), usize::MAX);
        assert_eq!(card.held(), 2);
        assert!(!card.fits(BufferCeiling {
            host_bytes: usize::MAX,
            device_bytes: usize::MAX - 1,
        }));
        assert_eq!(
            BufferCharge::dmabuf(usize::MAX).checked_add(BufferCharge::dmabuf(1)),
            None
        );
    }

    #[test]
    fn a_ceiling_bounds_host_memory_rather_than_a_total() {
        let surface = Surface::from_shm_pixels(2, 2, vec![0; 16], SHM_XRGB8888).unwrap();
        let charge = surface.charge();
        let host = |host_bytes| BufferCeiling {
            host_bytes,
            device_bytes: 0,
        };
        assert!(charge.fits(host(16)));
        assert!(!charge.fits(host(15)));
        assert!(BufferCharge::none().fits(host(0)));
    }

    /// A plane over `/dev/null`: the descriptor is held, never read, so any
    /// open file stands in for a dmabuf.
    fn plane(offset: u32, stride: u32, size: u64) -> DmabufPlane {
        let fd = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        DmabufPlane::new(fd, offset, stride, size)
    }

    fn dmabuf(
        width: usize,
        height: usize,
        fourcc: Fourcc,
        modifier: u64,
        planes: [Option<DmabufPlane>; MAX_DMABUF_PLANES],
    ) -> Result<DmabufBuffer, DmabufRefusal> {
        DmabufBuffer::new(width, height, fourcc, modifier, planes)
    }

    fn one(plane: DmabufPlane) -> [Option<DmabufPlane>; MAX_DMABUF_PLANES] {
        [Some(plane), None, None, None]
    }

    #[test]
    fn a_dmabuf_costs_device_memory_and_its_snapshot() {
        // The dmabuf's own size, not the image's: 4x2 at a 32-byte stride in
        // a 4096-byte allocation holds the whole allocation alive. CPU
        // composition holds the packed image, 32 bytes, in td's own memory.
        let buffer = dmabuf(
            4,
            2,
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_MOD_LINEAR,
            one(plane(0, 32, 4096)),
        )
        .unwrap();
        assert_eq!(buffer.charge(), BufferCharge::dmabuf(4096));
        assert_eq!(buffer.composition_charge(), BufferCharge::composition(32));
        let surface = Surface::dmabuf_of(Arc::new(buffer), None, None);
        let charge = surface.charge();
        assert_eq!(
            charge,
            BufferCharge::dmabuf(4096)
                .checked_add(BufferCharge::composition(32))
                .unwrap()
        );
        assert_eq!(charge.host_bytes(), 32);
        assert_eq!(charge.device_bytes(), 4096);
        assert_eq!(charge.held(), 1);
        // Each resource is bounded by its own limit and by no other.
        let ceiling = |host_bytes, device_bytes| BufferCeiling {
            host_bytes,
            device_bytes,
        };
        assert!(charge.fits(ceiling(32, 4096)));
        assert!(!charge.fits(ceiling(31, usize::MAX)));
        assert!(!charge.fits(ceiling(usize::MAX, 4095)));
        let copy = Surface::from_shm_pixels(2, 2, vec![0; 16], SHM_XRGB8888)
            .unwrap()
            .charge();
        let both = charge.checked_add(copy).unwrap();
        // A copy and CPU composition are both td's bytes, against one limit.
        assert_eq!(both.host_bytes(), 48);
        assert_eq!(both.device_bytes(), 4096);
        assert_eq!(both.held(), 2);
        assert!(both.fits(ceiling(48, 4096)));
        assert!(!both.fits(ceiling(47, usize::MAX)));
        assert!(!both.fits(ceiling(usize::MAX, 4095)));
        // The readiness evidence counts copies, which a dmabuf is not, its
        // snapshot included.
        assert_eq!(both.copies(), 1);
        assert_eq!(charge.copies(), 0);
        assert_eq!(both.checked_sub(charge), Some(copy));
        assert_eq!(both.checked_sub(copy), Some(charge));
        assert_eq!(copy.checked_sub(charge), None);
        assert_eq!(copy.saturating_sub(both), BufferCharge::none());
    }

    /// A dmabuf surface's bytes are its landed copy: none until one lands,
    /// then the snapshot, which the dmabuf replacing it at the same
    /// geometry takes over, and one of another size never shows.
    #[test]
    fn a_dmabufs_bytes_are_its_landed_copy() {
        let make = |width, height| {
            Arc::new(
                dmabuf(
                    width,
                    height,
                    DRM_FORMAT_XRGB8888,
                    DRM_FORMAT_MOD_LINEAR,
                    one(plane(0, 8, 64)),
                )
                .unwrap(),
            )
        };
        let mut first = Surface::dmabuf_of(make(2, 2), None, None);
        assert!(first.linear_bytes().is_none());
        assert!(!first.has_snapshot());
        assert!(first.snapshot_target(2, 1).is_none());
        let (slot, bytes) = first.snapshot_target(2, 2).unwrap();
        assert_eq!(bytes, 16);
        *slot = Some(vec![3; 16]);
        assert_eq!(first.linear_bytes(), Some(&[3u8; 16][..]));
        assert!(first.take_pixels_for(2, 1).is_none());
        let carried = first.take_pixels_for(2, 2);
        assert!(first.linear_bytes().is_none(), "moved, not copied");
        let second = Surface::dmabuf_of(make(2, 2), None, carried);
        assert_eq!(second.linear_bytes(), Some(&[3u8; 16][..]));
        let sheared = Surface::dmabuf_of(make(2, 1), None, Some(vec![3; 16]));
        assert!(sheared.linear_bytes().is_none());
        // A copy keeps its own bytes and lends a duplicate.
        let mut copy = Surface::from_shm_pixels(2, 2, vec![5; 16], SHM_XRGB8888).unwrap();
        assert_eq!(copy.take_pixels_for(2, 2), Some(vec![5; 16]));
        assert_eq!(copy.linear_bytes(), Some(&[5u8; 16][..]));
    }

    #[test]
    fn a_dmabuf_swap_preserves_snapshot_interpretation_and_charge() {
        let make = |w, h, format, size| {
            Arc::new(dmabuf(w, h, format, DRM_FORMAT_MOD_LINEAR, one(plane(0, 8, size))).unwrap())
        };
        let first = make(2, 2, DRM_FORMAT_XRGB8888, 64);
        let second = make(2, 2, DRM_FORMAT_XRGB8888, 64);
        let old = Arc::new(LeaseToken::default());
        let new = Arc::new(LeaseToken::default());
        let mut surface = Surface::dmabuf_of(Arc::clone(&first), Some(Arc::clone(&old)), None);
        assert!(!surface.replace_dmabuf(&second, Some(&new)));
        *surface.snapshot_target(2, 2).unwrap().0 = Some(vec![3; 16]);
        for other in [
            make(2, 2, DRM_FORMAT_ARGB8888, 64),
            make(2, 2, DRM_FORMAT_XRGB8888, 128),
            make(1, 2, DRM_FORMAT_XRGB8888, 64),
            make(2, 1, DRM_FORMAT_XRGB8888, 64),
        ] {
            assert!(!surface.replace_dmabuf(&other, Some(&new)));
            let (buffer, lease) = surface.held_dmabuf().unwrap();
            assert!(Arc::ptr_eq(&buffer, &first));
            assert!(Arc::ptr_eq(&lease.unwrap(), &old));
        }
        let charge = surface.charge();
        assert!(surface.replace_dmabuf(&second, Some(&new)));
        let (buffer, lease) = surface.held_dmabuf().unwrap();
        assert!(Arc::ptr_eq(&buffer, &second));
        assert!(Arc::ptr_eq(&lease.unwrap(), &new));
        assert_eq!(surface.charge(), charge);
        assert_eq!(surface.linear_bytes().unwrap(), &[3; 16]);
    }

    #[test]
    fn a_dmabuf_answers_every_accessor_in_its_own_namespace() {
        let opaque = Surface::dmabuf_of(
            dmabuf(
                3,
                2,
                DRM_FORMAT_XRGB8888,
                DRM_FORMAT_MOD_LINEAR,
                one(plane(0, 12, 24)),
            )
            .unwrap()
            .into(),
            None,
            None,
        );
        let mut alpha = Surface::dmabuf_of(
            dmabuf(
                3,
                2,
                DRM_FORMAT_ARGB8888,
                DRM_FORMAT_MOD_LINEAR,
                one(plane(0, 12, 24)),
            )
            .unwrap()
            .into(),
            None,
            None,
        );
        assert_eq!((opaque.width(), opaque.height()), (3, 2));
        assert_eq!(opaque.format(), DRM_FORMAT_XRGB8888.value());
        assert_eq!(alpha.format(), DRM_FORMAT_ARGB8888.value());
        assert_eq!(opaque.opacity(), Opacity::Opaque);
        assert_eq!(alpha.opacity(), Opacity::Alpha);
        for value in 0..=u8::MAX {
            assert!(opaque.pixel_is_opaque(value));
            assert_eq!(alpha.pixel_is_opaque(value), value == u8::MAX);
        }
        // No bytes before a copy lands, and nothing to refill in place — not
        // even for a copy whose wl_shm number happens to equal the fourcc.
        assert!(opaque.linear_bytes().is_none());
        assert!(alpha.linear_bytes_mut().is_none());
        assert!(alpha
            .refill_target(3, 2, DRM_FORMAT_ARGB8888.value())
            .is_none());
        assert!(alpha.refill_target(3, 2, SHM_ARGB8888).is_none());
    }

    #[test]
    fn a_dmabuf_must_be_one_td_can_composite() {
        let fits = |width, height, fourcc, modifier, planes| {
            dmabuf(width, height, fourcc, modifier, planes).map(|_| ())
        };
        let linear = DRM_FORMAT_MOD_LINEAR;
        let xrgb = DRM_FORMAT_XRGB8888;
        // Exactly fitting: two 16-byte rows at a 16-byte stride in 32 bytes.
        assert_eq!(fits(4, 2, xrgb, linear, one(plane(0, 16, 32))), Ok(()));
        assert_eq!(
            fits(4, 2, DRM_FORMAT_ARGB8888, linear, one(plane(0, 16, 32))),
            Ok(())
        );
        assert_eq!(
            fits(4, usize::MAX, xrgb, linear, one(plane(0, 16, u64::MAX))),
            Err(DmabufRefusal::PlaneBounds),
            "rows whose extent cannot be counted"
        );
        assert_eq!(
            fits(
                4,
                2,
                xrgb,
                linear,
                [None, None, Some(plane(0, 16, 32)), None]
            ),
            Err(DmabufRefusal::PlaneCount)
        );
        // A padded stride and an offset, still inside.
        assert_eq!(fits(4, 2, xrgb, linear, one(plane(8, 20, 44))), Ok(()));
        // The last row's padding is not required: 20 + 16 + 8 = 44 above.
        assert_eq!(
            fits(4, 2, xrgb, linear, one(plane(8, 20, 43))),
            Err(DmabufRefusal::PlaneBounds)
        );
        assert_eq!(
            fits(4, 2, xrgb, linear, one(plane(0, 15, 1 << 20))),
            Err(DmabufRefusal::PlaneBounds),
            "a stride narrower than a row"
        );
        assert_eq!(
            fits(4, 2, xrgb, linear, one(plane(u32::MAX, u32::MAX, u64::MAX))),
            Ok(()),
            "a huge allocation is a matter for the ceilings, not the shape"
        );
        assert_eq!(
            fits(usize::MAX, 2, xrgb, linear, one(plane(0, 16, 32))),
            Err(DmabufRefusal::PlaneBounds),
            "a row that cannot be counted"
        );
        assert_eq!(
            fits(0, 2, xrgb, linear, one(plane(0, 16, 32))),
            Err(DmabufRefusal::ZeroDimension)
        );
        assert_eq!(
            fits(4, 0, xrgb, linear, one(plane(0, 16, 32))),
            Err(DmabufRefusal::ZeroDimension)
        );
        // `wl_shm`'s XRGB8888 is 1; read as a fourcc it is nothing td knows.
        assert_eq!(
            fits(
                4,
                2,
                Fourcc::from_value(SHM_XRGB8888),
                linear,
                one(plane(0, 16, 32))
            ),
            Err(DmabufRefusal::Format)
        );
        assert_eq!(
            fits(4, 2, xrgb, 1 << 56, one(plane(0, 16, 32))),
            Err(DmabufRefusal::Modifier),
            "a tiled modifier"
        );
        assert_eq!(
            fits(4, 2, xrgb, linear, [None, None, None, None]),
            Err(DmabufRefusal::PlaneCount)
        );
        assert_eq!(
            fits(
                4,
                2,
                xrgb,
                linear,
                [Some(plane(0, 16, 32)), Some(plane(0, 16, 32)), None, None]
            ),
            Err(DmabufRefusal::PlaneCount)
        );
        assert_eq!(
            fits(
                4,
                2,
                xrgb,
                linear,
                [None, Some(plane(0, 16, 32)), None, None]
            ),
            Err(DmabufRefusal::PlaneCount)
        );
    }

    #[test]
    fn a_snapshot_must_carry_exactly_its_own_geometry() {
        assert!(ShmSnapshot::new(2, 2, vec![0; 16], SHM_XRGB8888).is_ok());
        let short = ShmSnapshot::new(2, 2, vec![0; 12], SHM_XRGB8888);
        assert!(short.is_err(), "a short image was accepted");
        let long = ShmSnapshot::new(2, 2, vec![0; 20], SHM_XRGB8888);
        assert!(long.is_err(), "an oversized image was accepted");
    }

    #[test]
    fn geometry_that_cannot_be_counted_is_refused_rather_than_wrapped() {
        let huge = usize::MAX / 2;
        assert!(ShmSnapshot::new(huge, 1, Vec::new(), SHM_XRGB8888).is_err());
        assert!(ShmSnapshot::new(1, usize::MAX, Vec::new(), SHM_XRGB8888).is_err());
    }

    #[test]
    fn a_zero_dimension_is_refused_because_the_renderer_cannot_walk_it() {
        // `chunks_exact(0)` panics, so a zero-width surface is a panicking
        // shape rather than an empty picture.
        assert!(ShmSnapshot::new(0, 0, Vec::new(), SHM_XRGB8888).is_err());
        assert!(ShmSnapshot::new(0, 4, Vec::new(), SHM_XRGB8888).is_err());
        assert!(ShmSnapshot::new(4, 0, Vec::new(), SHM_XRGB8888).is_err());
        assert!(ShmSnapshot::new(1, 1, vec![0; 4], SHM_XRGB8888).is_ok());
    }

    #[test]
    fn a_format_the_opacity_rule_cannot_answer_for_is_refused() {
        assert!(ShmSnapshot::new(1, 1, vec![0; 4], SHM_XRGB8888).is_ok());
        assert!(ShmSnapshot::new(1, 1, vec![0; 4], SHM_ARGB8888).is_ok());
        assert!(ShmSnapshot::new(1, 1, vec![0; 4], 2).is_err());
        assert!(ShmSnapshot::new(1, 1, vec![0; 4], u32::MAX).is_err());
    }

    #[test]
    fn opacity_is_the_buffers_answer_for_both_admitted_formats() {
        let opaque = |format, alpha| {
            Surface::from_shm_pixels(1, 1, vec![0; 4], format)
                .unwrap()
                .pixel_is_opaque(alpha)
        };
        // XRGB ignores its fourth byte, so every alpha is opaque.
        assert!(opaque(SHM_XRGB8888, 0));
        assert!(opaque(SHM_XRGB8888, 0x7f));
        assert!(opaque(SHM_XRGB8888, u8::MAX));
        // ARGB is opaque only at full alpha; everything below it blends.
        assert!(!opaque(SHM_ARGB8888, 0));
        assert!(!opaque(SHM_ARGB8888, u8::MAX - 1));
        assert!(opaque(SHM_ARGB8888, u8::MAX));
    }

    #[test]
    fn the_accessors_answer_from_the_buffer_rather_than_from_a_copy() {
        let mut surface = Surface::from_shm_pixels(2, 1, vec![9; 8], SHM_ARGB8888).unwrap();
        assert_eq!(surface.width(), 2);
        assert_eq!(surface.height(), 1);
        assert_eq!(surface.format(), SHM_ARGB8888);
        assert_eq!(surface.charge().host_bytes(), 8);
        if let Some(byte) = surface.linear_bytes_mut().and_then(<[u8]>::first_mut) {
            *byte = 1;
        }
        assert_eq!(surface.linear_bytes().and_then(<[u8]>::first), Some(&1));
        assert_eq!(surface.charge().host_bytes(), 8);
    }

    fn covers(region: &DamageRegion, x: i64, y: i64) -> bool {
        region
            .rects()
            .iter()
            .any(|rect| rect.x0 <= x && x < rect.x1 && rect.y0 <= y && y < rect.y1)
    }

    #[test]
    fn a_region_keeps_its_rectangles_until_it_must_collapse() {
        let mut region = DamageRegion::default();
        region.add(DamageRect::from_request(0, 0, 0, 5));
        region.add(DamageRect::from_request(0, 0, 5, -1));
        assert!(region.is_empty(), "an empty request was held");
        for index in 0..MAX_DAMAGE_RECTS {
            let at = i32::try_from(index).unwrap() * 10;
            region.add(DamageRect::from_request(at, at, 2, 2));
        }
        assert_eq!(region.rects().len(), MAX_DAMAGE_RECTS);
        assert!(!covers(&region, 5, 5), "kept rectangles grew");
        region.add(DamageRect::from_request(-3, 400, 1, 1));
        assert_eq!(
            region.rects(),
            &[DamageRect {
                x0: -3,
                y0: 0,
                x1: 152,
                y1: 401,
            }]
        );
    }

    #[test]
    fn a_region_holds_no_rectangle_another_contains() {
        let mut region = DamageRegion::default();
        for _ in 0..MAX_DAMAGE_RECTS * 2 {
            region.add(DamageRect::from_request(0, 0, i32::MAX, i32::MAX));
        }
        assert_eq!(region.rects().len(), 1, "repeated whole damage was kept");
        let mut region = DamageRegion::default();
        region.add(DamageRect::from_request(2, 2, 1, 1));
        region.add(DamageRect::from_request(9, 9, 1, 1));
        region.add(DamageRect::from_request(4, 4, 1, 1));
        region.add(DamageRect::from_request(0, 0, 6, 6));
        assert_eq!(
            region.rects(),
            &[
                DamageRect::from_request(9, 9, 1, 1),
                DamageRect::from_request(0, 0, 6, 6),
            ]
        );
        region.add(DamageRect::from_request(1, 1, 2, 2));
        assert_eq!(region.rects().len(), 2);
    }

    #[test]
    fn a_union_and_a_collapse_never_lose_a_damaged_pixel() {
        let mut seed = 0x853c_49e6_748f_ea9bu64;
        let mut next = |bound: i64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            i64::try_from(seed % u64::try_from(bound).unwrap()).unwrap()
        };
        for _ in 0..200 {
            let mut first = DamageRegion::default();
            let mut second = DamageRegion::default();
            let mut sent = Vec::new();
            for _ in 0..next(40) {
                let rect = DamageRect::from_request(
                    i32::try_from(next(40) - 10).unwrap(),
                    i32::try_from(next(40) - 10).unwrap(),
                    i32::try_from(next(12) - 2).unwrap(),
                    i32::try_from(next(12) - 2).unwrap(),
                );
                sent.push(rect);
                if next(2) == 0 {
                    first.add(rect);
                } else {
                    second.add(rect);
                }
            }
            first.union(&second);
            let clipped = first.clipped(24, 16);
            for y in -12..44 {
                for x in -12..44 {
                    let damaged = sent
                        .iter()
                        .any(|rect| rect.x0 <= x && x < rect.x1 && rect.y0 <= y && y < rect.y1);
                    if damaged {
                        assert!(covers(&first, x, y), "lost {x},{y}");
                    }
                    let inside = (0..24).contains(&x) && (0..16).contains(&y);
                    assert_eq!(covers(&clipped, x, y), inside && covers(&first, x, y));
                }
            }
        }
    }
}
