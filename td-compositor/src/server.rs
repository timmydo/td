use crate::buffer::{
    BufferCeiling, BufferCharge, Contents, DamageRect, DamageRegion, DmabufBuffer, ShmSnapshot,
    Surface, SHM_BYTES_PER_PIXEL,
};
use crate::client_resources::{ClientResourceHighWater, ClientResourceSnapshot};
use crate::commit::{
    Attached, AttachedBuffer, CommitEffect, CommitStep, SubsurfaceStep, SurfaceAction, SurfaceStep,
    Target,
};
use crate::configure::{Configure, ConfigureTracker, ToplevelState, ViewStatus};
use crate::keyboard::{KeyboardEvent, KeyboardSnapshot, XKB_KEYMAP};
use crate::layout::ViewLayout;
use crate::output::{Output, OutputDimensions};
use crate::pointer::{PointerEvent, PointerSnapshot, RoutedPointerFrame};
use crate::positioner::{Anchor, Gravity, Positioner, Rect as PositionerRect};
use crate::runtime::{
    ApplicationCursorEvidence, ApplicationEvidence, ChoiceAnswer, ChoiceRequest, ClientMail,
    DataSourceIdentity, ForeignImportIdentity, KeyboardDelivery, KeyboardSubscriptionStop,
    PopupRegistration, PopupRegistrations, PortalChoiceIdentity, PortalDialogNotice,
    PortalManagerIdentity, Runtime, SelectionSource, SelectionUpdate, SubscriptionStop,
    ToplevelParentError, MAX_APPLICATION_PIXEL_SCAN, MIN_APPLICATION_CONTENT_PIXELS,
};
use crate::scene::{
    CursorRequest, InputRegion, PopupPlacement, SharedInputRegion, SurfaceKey, WindowGeometry,
    MAX_CURSOR_DIMENSION, MAX_INPUT_REGION_OPERATIONS, MAX_SUBSURFACE_DEPTH, SHM_ARGB8888,
    SHM_XRGB8888,
};
use crate::session::SocketPolicy;
use crate::{socket, sys, wire, MAX_UI_DIMENSION, MAX_UI_FRAME_BYTES};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::net::Shutdown;
#[cfg(test)]
use std::os::fd::IntoRawFd;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const GLOBAL_COMPOSITOR: u32 = 1;
const GLOBAL_SHM: u32 = 2;
const GLOBAL_OUTPUT: u32 = 3;
const GLOBAL_XDG_WM_BASE: u32 = 4;
const GLOBAL_SEAT: u32 = 5;
const GLOBAL_DECORATION: u32 = 6;
const GLOBAL_SUBCOMPOSITOR: u32 = 7;
const GLOBAL_DATA_DEVICE_MANAGER: u32 = 8;
const GLOBAL_XDG_EXPORTER: u32 = 9;
const GLOBAL_XDG_IMPORTER: u32 = 10;
const GLOBAL_PORTAL_MANAGER: u32 = 11;
const WL_DISPLAY_ERROR_IMPLEMENTATION: u32 = 3;
/// Three of `xdg_surface.error`, each named by the protocol for exactly the
/// mistake it is raised for: a request to an xdg_surface that has no role
/// object yet, a second role object on one that already has one, and a
/// `set_window_geometry` whose width or height is not positive.
/// Raised in place of the `implementation` code every other refusal here
/// carries, because these are mistakes the protocol has words for — and the
/// word is what tells a toolkit author which of them it made. The enum
/// carries no `since`, so neither code is gated on the `xdg_wm_base` version a
/// client bound; a client that does not recognise the number still reads the
/// message beside it, which spells the same thing out.
const XDG_SURFACE_ERROR_NOT_CONSTRUCTED: u32 = 1;
const XDG_SURFACE_ERROR_ALREADY_CONSTRUCTED: u32 = 2;
const XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER: u32 = 3;
const XDG_SURFACE_ERROR_INVALID_SIZE: u32 = 5;
const XDG_TOPLEVEL_ERROR_INVALID_PARENT: u32 = 1;
/// `invalid_input` is the positioner's own error and is raised ON the
/// positioner, since that is the object the client got wrong. The six
/// `xdg_wm_base` codes belong to the SHELL object and are raised on it
/// even when the offending request arrives on another object.
const XDG_POSITIONER_ERROR_INVALID_INPUT: u32 = 0;
const XDG_WM_BASE_ERROR_ROLE: u32 = 0;
const XDG_WM_BASE_ERROR_DEFUNCT_SURFACES: u32 = 1;
const XDG_WM_BASE_ERROR_NOT_THE_TOPMOST_POPUP: u32 = 2;
const XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT: u32 = 3;
const XDG_WM_BASE_ERROR_INVALID_SURFACE_STATE: u32 = 4;
const XDG_WM_BASE_ERROR_INVALID_POSITIONER: u32 = 5;
/// The `xdg_wm_base` td advertises, and the only one it binds. Named rather
/// than spelled `1` at both sites because `XdgPopup::configure_sent` turns on
/// it: version 3 makes a popup's configure repeatable and would make sending
/// it once WRONG, so a bump has to be read against that.
const XDG_WM_BASE_VERSION: u32 = 1;
const XDG_SURFACE_CONFIGURE: u16 = 0;
const XDG_TOPLEVEL_CLOSE: u16 = 1;
const WL_BUFFER_RELEASE: u16 = 0;
const WL_CALLBACK_DONE: u16 = 0;
const XDG_POPUP_CONFIGURE: u16 = 0;
const XDG_POPUP_POPUP_DONE: u16 = 1;
/// How far `grab_parent` walks before it gives up. The scene bounds its own
/// popup walk at the same depth and for the same reason.
const MAX_POPUP_CHAIN: usize = 32;
/// `xdg_popup`'s only error: "tried to grab after being mapped".
const XDG_POPUP_ERROR_INVALID_GRAB: u32 = 0;
const WL_SEAT_ERROR_MISSING_CAPABILITY: u32 = 0;
const WL_POINTER_ERROR_ROLE: u32 = 0;
const WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE: u32 = 0;
const WL_SUBSURFACE_ERROR_BAD_SURFACE: u32 = 0;
const WL_DATA_DEVICE_ERROR_ROLE: u32 = 0;
const WL_DATA_DEVICE_ERROR_USED_SOURCE: u32 = 1;
const WL_DATA_SOURCE_ERROR_INVALID_ACTION_MASK: u32 = 0;
const WL_DATA_SOURCE_ERROR_INVALID_SOURCE: u32 = 1;
const WL_DATA_OFFER_ERROR_INVALID_FINISH: u32 = 0;
const WL_DATA_OFFER_ERROR_INVALID_OFFER: u32 = 3;
const WL_DATA_SOURCE_SEND: u16 = 1;
const WL_DATA_SOURCE_CANCELLED: u16 = 2;
const WL_DATA_DEVICE_DATA_OFFER: u16 = 0;
const WL_DATA_DEVICE_SELECTION: u16 = 5;
const WL_DATA_OFFER_OFFER: u16 = 0;
const XDG_FOREIGN_ERROR_INVALID_SURFACE: u32 = 0;
const XDG_EXPORTED_HANDLE: u16 = 0;
const XDG_IMPORTED_DESTROYED: u16 = 0;
const PORTAL_MANAGER_ERROR_INVALID_SURFACE: u32 = 0;
const PORTAL_MANAGER_ERROR_INVALID_PARENT: u32 = 1;
const PORTAL_MANAGER_ERROR_INVALID_FLAGS: u32 = 2;
const PORTAL_MANAGER_ERROR_INVALID_CHOICE: u32 = 3;
const PORTAL_CHOICE_CHOSEN: u16 = 0;
const PORTAL_CHOICE_CANCELLED: u16 = 1;
const PORTAL_CHOICE_REFUSED: u16 = 2;
const PORTAL_DIALOG_STATE: u16 = 0;
const PORTAL_DIALOG_STANDALONE: u32 = 0;
const PORTAL_DIALOG_PARENTED: u32 = 1;
const PORTAL_DIALOG_DISMISSED: u32 = 2;
/// `wl_pointer.axis_source`'s `wheel`. The other three sources — finger,
/// continuous, wheel tilt — describe devices this compositor does not read,
/// and naming one it cannot tell apart would be worse than the silence a
/// version-4 client gets: a client uses the source to decide whether to
/// kinetic-scroll, and a wheel that claimed to be a finger would coast.
const WL_POINTER_AXIS_SOURCE_WHEEL: u32 = 0;
/// `axis_source` and `axis_discrete`, both since version 5. Sent WITH the
/// axis event rather than instead of it: `axis` is the one every version
/// understands, and the other two only qualify it.
const WL_POINTER_AXIS_SOURCE: u16 = 6;
const WL_POINTER_AXIS_DISCRETE: u16 = 8;
const WL_POINTER_AXIS_EVENTS_SINCE: u32 = 5;
/// `axis_discrete` is DEPRECATED at version 8: the protocol says it is not
/// sent to a client supporting 8 or later, which gets `axis_value120` instead.
/// Unreachable while `wl_seat` is advertised at 7 — and that is exactly why it
/// is pinned rather than left as a `>= 5`. A version bump would otherwise
/// start sending a version-8 client an event the protocol forbids it, with
/// nothing in the tree saying the two numbers were related;
/// `the_seat_version_stays_inside_what_axis_discrete_may_be_sent_to` is what
/// makes that bump red instead.
const WL_POINTER_AXIS_DISCRETE_LAST: u32 = 7;
/// The highest `wl_seat` this advertises, and so the highest `wl_pointer` a
/// client can bind — the two are one number in this protocol. Named because
/// `WL_POINTER_AXIS_DISCRETE_LAST` is a claim ABOUT it: a bare 7 in three
/// places is three places to change and nothing relating them.
const SEAT_VERSION: u32 = 7;
/// Checked where it CANNOT be skipped. Both numbers are constants, so this is
/// a compile-time relation and a test asserting it would only ever be true —
/// clippy says as much. Raising `SEAT_VERSION` past the deprecation now fails
/// the build rather than quietly sending a version-8 client an event the
/// protocol forbids it.
const _: () = assert!(SEAT_VERSION <= WL_POINTER_AXIS_DISCRETE_LAST);
/// `zxdg_toplevel_decoration_v1.mode`. td answers `server_side` and never the
/// other one: a tile already carries a title band the compositor draws, so a
/// client drawing its own would be a second title over the same window, inside
/// the geometry the layout gave it.
const DECORATION_MODE_SERVER_SIDE: u32 = 2;
/// The client's own spelling of the mode it would prefer. Read so the request
/// is validated on the wire and so a `set_mode(server_side)` is not mistaken
/// for a client asking for something td refuses; the ANSWER does not depend on
/// it, which is what the protocol allows and what tiling requires.
const DECORATION_MODE_CLIENT_SIDE: u32 = 1;
/// `zxdg_toplevel_decoration_v1.error`. Every one is a CLIENT mistake — none
/// reports anything about the compositor — so each is raised against the
/// object that made it rather than turned into a disconnect with no code.
const DECORATION_ERROR_UNCONFIGURED_BUFFER: u32 = 0;
const DECORATION_ERROR_ALREADY_CONSTRUCTED: u32 = 1;
const DECORATION_ERROR_ORPHANED: u32 = 2;
/// `configure`, the interface's only event.
const DECORATION_CONFIGURE: u16 = 0;
const MAX_POOL_BYTES: usize = 64 * 1024 * 1024;
const MAX_CLIENT_SHM_POOLS: usize = 16;
const MAX_CLIENT_SHM_BYTES: usize = 256 * 1024 * 1024;
const MAX_CLIENT_SURFACE_BYTES: usize = 2 * MAX_UI_FRAME_BYTES;
const MAX_CLIENT_BUFFER: usize = 256 * 1024;
const MAX_PENDING_FDS: usize = 64;
const MAX_OBJECTS: usize = 512;
const MAX_PUBLIC_CLIENTS: usize = 30;
const MAX_PORTAL_CLIENTS: usize = 2;
const PORTAL_UID: u32 = 991;
const PORTAL_CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one event may stay unwritten once a public client's socket has
/// stopped taking bytes. The portal keeps `PORTAL_CLIENT_IO_TIMEOUT`.
const CLIENT_WRITE_DEADLINE: Duration = Duration::from_secs(5);
/// The kernel send timeout on every client socket. It is how often a stalled
/// write looks at its deadline. The clock starts at the first stall a slice
/// reveals, so a stalled event fails within the budget plus about two slices.
const CLIENT_WRITE_SLICE: Duration = Duration::from_millis(250);
/// The most one send call offers the kernel. A Unix stream send re-arms its
/// timeout for every buffer it allocates, so a call spanning several could
/// wait several slices on a reader that frees space just in time; one this
/// size needs one buffer. Nearly every Wayland event is smaller.
const CLIENT_WRITE_CHUNK: usize = 4096;
const MAX_CACHED_SUBSURFACE_COMMITS: usize = 128;
const MAX_PENDING_FRAME_CALLBACKS: usize = 256;
pub(crate) const MAX_SURFACE_OUTPUT_MULTIPLIER: usize = 2;
const MAX_DEFERRED_BUFFER_RELEASES: usize = 512;
const MAX_DEFERRED_EVENTS: usize = 2_048;
const MAX_DEFERRED_EVENT_BYTES: usize = 256 * 1024;
const MAX_CLIENT_INPUT_REGION_OPERATIONS: usize = 4_096;
/// Server-created data offers use the range the Wayland core reserves for
/// them. Client-created ids are refused from this boundary upwards, so the two
/// allocators cannot race into the same object number.
const WL_SERVER_ID_START: u32 = 0xff00_0000;
const MAX_DATA_OFFERS: usize = 64;
const MAX_DATA_SOURCE_MIME_TYPES: usize = 64;
const MAX_DATA_SOURCE_MIME_BYTES: usize = 16 * 1024;
const MAX_MIME_TYPE_BYTES: usize = 256;
const DATA_DEVICE_MANAGER_VERSION: u32 = 3;
const XDG_FOREIGN_VERSION: u32 = 1;
const PUBLIC_GLOBALS: [(u32, &str, u32); 10] = [
    (GLOBAL_COMPOSITOR, "wl_compositor", 4),
    (GLOBAL_SUBCOMPOSITOR, "wl_subcompositor", 1),
    (GLOBAL_SHM, "wl_shm", 1),
    (GLOBAL_OUTPUT, "wl_output", 4),
    (GLOBAL_XDG_WM_BASE, "xdg_wm_base", XDG_WM_BASE_VERSION),
    (GLOBAL_DECORATION, "zxdg_decoration_manager_v1", 1),
    (
        GLOBAL_DATA_DEVICE_MANAGER,
        "wl_data_device_manager",
        DATA_DEVICE_MANAGER_VERSION,
    ),
    (GLOBAL_XDG_EXPORTER, "zxdg_exporter_v2", XDG_FOREIGN_VERSION),
    (GLOBAL_XDG_IMPORTER, "zxdg_importer_v2", XDG_FOREIGN_VERSION),
    (GLOBAL_SEAT, "wl_seat", SEAT_VERSION),
];
const PORTAL_MANAGER_GLOBAL: (u32, &str, u32) = (GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1", 2);
const MAX_FOREIGN_HANDLE_BYTES: usize = 128;
const DND_ACTION_MASK: u32 = 1 | 2 | 4;

static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);

fn allocate_client_id(next: &AtomicU64) -> Result<u64, String> {
    let mut value = next.load(Ordering::Relaxed);
    loop {
        let successor = value
            .checked_add(1)
            .ok_or("Wayland client identity exhausted")?;
        match next.compare_exchange_weak(value, successor, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(value) => return Ok(value),
            Err(current) => value = current,
        }
    }
}
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);
static NEXT_BUFFER_SERIAL: AtomicU64 = AtomicU64::new(1);
static NEXT_KEYMAP_FILE: AtomicU64 = AtomicU64::new(1);
static NEXT_DATA_SOURCE: AtomicU64 = AtomicU64::new(1);
static NEXT_FOREIGN_IMPORT: AtomicU64 = AtomicU64::new(1);
static NEXT_PORTAL_MANAGER: AtomicU64 = AtomicU64::new(1);
static NEXT_PORTAL_DIALOG_REVISION: AtomicU64 = AtomicU64::new(1);
static ACTIVE_PUBLIC_CLIENTS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_PORTAL_CLIENTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct Pool {
    file: Arc<File>,
    /// Monotonic declared high-water shared with every buffer from this pool.
    /// Destroying the pool object must not refund a later resize while any
    /// older buffer still retains the same resource.
    charge: Arc<AtomicUsize>,
    size: usize,
}

#[derive(Clone)]
pub(crate) struct Buffer {
    serial: u64,
    file: Arc<File>,
    pool_charge: Arc<AtomicUsize>,
    offset: usize,
    width: usize,
    height: usize,
    stride: usize,
    format: u32,
}

impl Buffer {
    /// What tells this buffer apart from a later one given the same object
    /// id, which a release has to be addressed by.
    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    pub(crate) fn width(&self) -> usize {
        self.width
    }

    pub(crate) fn height(&self) -> usize {
        self.height
    }

    /// What holding a copy of this buffer would cost, from the geometry the
    /// client declared and BEFORE the copy exists — the reservation has to be
    /// refusable without first allocating what it would refuse.
    ///
    /// `wl_shm` is the only kind a client can attach, so this names `shm`
    /// outright. A dmabuf has its own path, `BufferCharge::dmabuf`, rather than
    /// borrowing this one's arithmetic, which is the point of charging by
    /// kind.
    fn declared_charge(&self) -> Result<BufferCharge, String> {
        let bytes = self
            .width
            .checked_mul(self.height)
            .and_then(|pixels| pixels.checked_mul(SHM_BYTES_PER_PIXEL))
            .ok_or_else(|| "client surface byte count overflow".to_string())?;
        Ok(BufferCharge::shm(bytes))
    }
}

/// An `attach` that no commit has applied yet. The OFFSET rides in here rather
/// than beside it because that is where the protocol puts it: at the version td
/// advertises there is no way to send one without an attach, and a second field
/// on the surface would be a second place for it to go stale.
#[derive(Clone)]
enum PendingBuffer {
    Detach {
        offset: (i32, i32),
    },
    Buffer {
        object: u32,
        buffer: Buffer,
        offset: (i32, i32),
    },
    Dmabuf {
        object: u32,
        buffer: DmabufObject,
        offset: (i32, i32),
        /// Taken when a synchronized child caches the commit, so a parent
        /// commit later waits on what the buffer carried when the child
        /// committed it.
        fence: Option<Arc<File>>,
    },
}

impl PendingBuffer {
    /// Whether this attaches a buffer, of either kind, rather than detaching.
    fn attaches(&self) -> bool {
        !matches!(self, PendingBuffer::Detach { .. })
    }

    /// The attached buffer's width and height.
    fn dimensions(&self) -> Option<(usize, usize)> {
        match self {
            PendingBuffer::Detach { .. } => None,
            PendingBuffer::Buffer { buffer, .. } => Some((buffer.width, buffer.height)),
            PendingBuffer::Dmabuf { buffer, .. } => {
                Some((buffer.buffer.width(), buffer.buffer.height()))
            }
        }
    }

    /// The buffer a commit would have to give back, as its object and serial.
    fn attached_buffer(&self) -> Option<(u32, u64)> {
        match self {
            PendingBuffer::Detach { .. } => None,
            PendingBuffer::Buffer { object, buffer, .. } => Some((*object, buffer.serial)),
            PendingBuffer::Dmabuf { object, buffer, .. } => Some((*object, buffer.serial)),
        }
    }
}

/// A client's dmabuf `wl_buffer`: the buffer, shared by every commit and
/// surface that holds it, and the serial a release is addressed by.
/// Nothing creates one over the wire while `zwp_linux_dmabuf_v1` is not
/// advertised.
#[derive(Clone)]
pub(crate) struct DmabufObject {
    serial: u64,
    buffer: Arc<DmabufBuffer>,
}

impl DmabufObject {
    #[cfg(test)]
    fn new(buffer: DmabufBuffer) -> DmabufObject {
        DmabufObject {
            serial: NEXT_BUFFER_SERIAL.fetch_add(1, Ordering::Relaxed),
            buffer: Arc::new(buffer),
        }
    }
}

/// The role object an xdg_surface has been given. It is the whole of what
/// "constructed" means for one — the protocol refuses every other request
/// until a role is assigned — and the two arms are placed by entirely
/// different rules: a toplevel is tiled by td, a popup is placed by the
/// client's own positioner. One field rather than two `Option`s, so "has a
/// role object" is one question with one answer.
#[derive(Clone, Copy, Eq, PartialEq)]
enum RoleObject {
    Toplevel(u32),
    Popup(u32),
}

/// Whether a grab may hang off a surface, which is a question about the whole
/// CHAIN above it rather than about one node.
///
/// The protocol's rule reads one level — "an xdg_toplevel surface or another
/// xdg_popup with an explicit grab" — but it is inductive: the popup being
/// nested under is itself only grabbing while the thing IT hangs off can still
/// hold one. Checking a single level lets a menu whose window has gone keep
/// handing out grabs to submenus opened under it afterwards.
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum GrabParent {
    /// A toplevel, reached directly or through grabbing popups.
    Holdable,
    /// A popup in the chain took no explicit grab. The protocol's one error.
    NotGrabbed,
    /// Nothing up there can hold a grab: dismissed, unplaceable, or gone.
    Gone,
}

/// WHICH role an xdg_surface was given, without the object that carried it.
/// A role is permanent — the protocol says so of a wl_surface's — and the role
/// object is not: destroying an xdg_toplevel hands the xdg_surface back, and a
/// client may build another. What it may not do is build a DIFFERENT one, so
/// this outlives the object and `role_object` cannot answer it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoleKind {
    Toplevel,
    Popup,
}

impl RoleKind {
    fn interface(self) -> &'static str {
        match self {
            RoleKind::Toplevel => "xdg_toplevel",
            RoleKind::Popup => "xdg_popup",
        }
    }
}

impl RoleObject {
    /// What a diagnostic calls it. The protocol names the interface in its own
    /// errors, and a client told "before its xdg_toplevel" when it destroyed a
    /// popup has been told about the wrong object.
    fn interface(self) -> &'static str {
        self.kind().interface()
    }

    fn kind(self) -> RoleKind {
        match self {
            RoleObject::Toplevel(_) => RoleKind::Toplevel,
            RoleObject::Popup(_) => RoleKind::Popup,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SurfaceRole {
    Xdg(u32),
    /// The xdg_surface this role named is destroyed. The ROLE stays, since a
    /// wl_surface takes one ever; the ID does not, because the client has that
    /// number back and may put anything behind it.
    XdgRetired,
    Cursor,
    Subsurface(u32),
    /// The wl_subsurface object, placement, and association are gone, but
    /// wl_surface roles are permanent: only another wl_subsurface may
    /// make this surface play its existing role again.
    SubsurfaceRetired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DataSourceUse {
    Fresh,
    Selection,
    Drag,
}

#[derive(Clone, Copy)]
struct DataDeviceRegistration {
    version: u32,
    after_revision: u64,
    active_offer: Option<u32>,
}

#[derive(Clone)]
struct DataOffer {
    version: u32,
    source: DataSourceIdentity,
    mime_types: Arc<Vec<String>>,
    valid: bool,
}

struct DataObjects {
    devices: BTreeMap<u32, DataDeviceRegistration>,
    sources: BTreeMap<u32, u64>,
    offers: BTreeMap<u32, DataOffer>,
    next_server_id: u32,
}

impl Default for DataObjects {
    fn default() -> DataObjects {
        DataObjects {
            devices: BTreeMap::new(),
            sources: BTreeMap::new(),
            offers: BTreeMap::new(),
            next_server_id: WL_SERVER_ID_START,
        }
    }
}

struct DataObjectState {
    objects: Mutex<DataObjects>,
    /// Serializes seat-thread data delivery with device registration. A
    /// stalled peer may hold this gate, so registration takes it before the
    /// global runtime lock.
    delivery: Mutex<()>,
}

impl DataObjectState {
    fn new(objects: DataObjects) -> DataObjectState {
        DataObjectState {
            objects: Mutex::new(objects),
            delivery: Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, DataObjects>> {
        self.objects.lock()
    }

    fn lock_delivery(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, ()>> {
        self.delivery.lock()
    }
}

type SharedDataObjects = Arc<DataObjectState>;
type SharedForeignImports = Arc<Mutex<BTreeMap<u32, u64>>>;
#[derive(Default)]
struct PortalManagerState {
    managers: BTreeMap<u32, PortalManagerIdentity>,
    dialogs: BTreeMap<u32, (PortalManagerIdentity, u64)>,
    /// The open-with choice object whose answer is awaited: one at a time,
    /// a request while it lives being refused on its own object.
    choice: Option<PortalChoiceIdentity>,
}

type SharedPortalManagers = Arc<Mutex<PortalManagerState>>;

#[derive(Clone, Default)]
struct SurfaceState {
    pending_buffer: Option<PendingBuffer>,
    pending_input_region: Option<Option<SharedInputRegion>>,
    input_region: Option<SharedInputRegion>,
    /// `set_opaque_region` since the last commit; `Some(None)` is the
    /// empty region.
    pending_opaque_region: Option<Option<SharedInputRegion>>,
    /// The region the last commit applied, which the scene holds too; kept
    /// here for the region quota.
    opaque_region: Option<SharedInputRegion>,
    frame_callbacks: Vec<u32>,
    role: Option<SurfaceRole>,
    /// Current pixels before a role exists, or while a permanent subsurface
    /// role has no live object. Charged to the scene but never tiled.
    inactive_contents: Option<Arc<Surface>>,
    /// The wl_compositor version the surface was created through.
    version: u32,
    /// `damage` and `damage_buffer` since the last commit, in buffer
    /// pixels: with scale 1 and no transform the two spaces coincide.
    pending_damage: DamageRegion,
}

#[derive(Clone, Default)]
struct CachedSurfaceCommit {
    /// A state application exists even when it carries no changed fields: an
    /// empty child commit is still the boundary that applies that child's own
    /// pending subsurface positions and stack.
    committed: bool,
    /// Every cached commit's damage, so a buffer that replaced one never
    /// read still names what changed since the scene's snapshot.
    pending_damage: DamageRegion,
    /// A cached commit detached or attached a buffer naming no damage, so
    /// the buffer applied is read whole whatever damage the others named.
    read_whole: bool,
    pending_buffer: Option<PendingBuffer>,
    pending_input_region: Option<Option<SharedInputRegion>>,
    pending_opaque_region: Option<Option<SharedInputRegion>>,
    frame_callbacks: Vec<u32>,
}

/// The pending state one commit applies to a surface: the surface's own,
/// or a synchronized child's cache when its parent's commit applies it.
struct PendingCommit {
    buffer: Option<PendingBuffer>,
    input_region: Option<Option<SharedInputRegion>>,
    opaque_region: Option<Option<SharedInputRegion>>,
    frame_callbacks: Vec<u32>,
    /// An empty region reads the whole buffer.
    damage: DamageRegion,
}

#[derive(Clone)]
enum Object {
    Display,
    Registry,
    Compositor {
        version: u32,
    },
    Region(SharedInputRegion),
    Shm,
    Pool(Pool),
    Buffer(Buffer),
    /// A dmabuf `wl_buffer`, which only tests construct.
    #[allow(dead_code)]
    Dmabuf(DmabufObject),
    Surface(SurfaceState),
    Callback,
    Output {
        version: u32,
    },
    Seat {
        version: u32,
    },
    Keyboard {
        version: u32,
    },
    Pointer {
        version: u32,
    },
    Subcompositor,
    Subsurface {
        surface: Option<u32>,
        parent: Option<u32>,
        position: (i32, i32),
        pending_position: Option<(i32, i32)>,
        synchronized: bool,
        cached: CachedSurfaceCommit,
    },
    DataDeviceManager {
        version: u32,
    },
    DataSource {
        version: u32,
        identity: DataSourceIdentity,
        mime_types: Arc<Vec<String>>,
        actions_set: bool,
        used: DataSourceUse,
    },
    DataDevice {
        version: u32,
    },
    XdgExporter,
    XdgExported {
        handle: String,
    },
    XdgImporter,
    XdgImported {
        identity: ForeignImportIdentity,
    },
    XdgWmBase,
    XdgSurface {
        surface: u32,
        /// The `xdg_wm_base` this came from. Carried because two of the
        /// protocol errors an xdg_surface request can raise are the SHELL
        /// object's, and an error is posted against an object: codes 3 and 5
        /// on an xdg_surface are `unconfigured_buffer` and `invalid_size`, so
        /// a client decoding one against the object it arrived on is told
        /// something else entirely.
        wm_base: u32,
        role_object: Option<RoleObject>,
        /// Which role this xdg_surface has EVER been given. A role object may
        /// be destroyed and replaced by another of the same kind — a client
        /// reusing a window it already measured — but the role itself is
        /// permanent, so a surface that was a popup may not come back as a
        /// toplevel and be tiled.
        assigned: Option<RoleKind>,
        configure: Arc<Mutex<ConfigureTracker>>,
        /// The window geometry a client has asked for and no commit has applied
        /// yet. Double-buffered because the protocol says so, and held on the
        /// xdg_surface for the decoration's reason: this is the object whose
        /// state it is, so it dies with the right one and there is no second
        /// place to leave it stale. Only the PENDING half lives here — what
        /// took effect is the scene's, which is what draws and hit-tests with
        /// it.
        pending_geometry: Option<WindowGeometry>,
    },
    /// The rules for a popup that has not been placed yet. Plain data: the
    /// protocol says a compositor COPIES them at `get_popup`, so this object is
    /// free to be reused or destroyed straight afterwards and nothing that has
    /// already been placed may look at it again.
    Positioner(Positioner),
    XdgPopup {
        xdg_surface: u32,
        /// The PARENT's wl_surface, which is what the scene needs — a placement
        /// is measured from that surface's window geometry, and the parent's
        /// own xdg_surface is only how the client named it.
        ///
        /// `None` once that surface is destroyed, and the option is the whole
        /// point rather than tidiness: an id is not an identity. Wayland
        /// recycles them — td retires them with `wl_display.delete_id`
        /// precisely so a client may — so an edge left holding the number
        /// would come to name whatever took it next, which is a menu placed
        /// on a window that never opened it.
        parent: Option<u32>,
        /// The positioner's copied rules and the first placement derived from
        /// them. Resolution waits until the popup's initial configure so the
        /// parent has reached the scene and the usable output is current. The
        /// answer is then retained because version 1 cannot reposition it.
        rules: Positioner,
        rect: Option<PositionerRect>,
        /// Whether this popup OBJECT has been sent its `xdg_popup.configure`.
        /// Per object rather than per mapping, which is the scope the protocol
        /// uses: "for version 2 or older, the configure event for an xdg_popup
        /// is only ever sent once for the initial configuration", and td
        /// advertises `xdg_wm_base` version 1. A surface that unmaps and maps
        /// again is answered with the `xdg_surface` half alone.
        ///
        /// Never cleared. `xdg_popup.destroy` takes the object with it, so the
        /// next popup starts false — which is what makes "once per object" the
        /// property rather than "once per xdg_surface".
        configure_sent: bool,
        /// Whether this popup asked for an explicit grab and got one.
        ///
        /// Recorded because the protocol reads the CHAIN through it: a
        /// grabbing popup may only hang off a toplevel or off another
        /// grabbing popup, so the answer for one popup is a precondition for
        /// the next.
        ///
        /// This flag answers ONLY that question. What the seat does with a
        /// grab — which menu holds the keyboard, and which menus a press
        /// outside closes — is answered from the scene's own set, since both
        /// are questions about the whole desktop rather than about one popup.
        grabbed: bool,
        /// Whether this popup has EVER had pixels up.
        ///
        /// `invalid_grab` is "tried to grab after being mapped", which is a
        /// fact about the popup's life rather than its state now: the
        /// charge ledger is cleared on unmap, so a popup that mapped, took
        /// itself down with a null attach, and then grabbed would slip past
        /// a check on that. A real menu does not: a toolkit destroys the
        /// popup and makes another rather than re-mapping one, and a fresh
        /// object starts false.
        mapped_once: bool,
    },
    XdgToplevel {
        xdg_surface: u32,
        /// The decoration object made for this toplevel, if one has been. Held
        /// here rather than in a map beside the objects for `XdgSurface`'s
        /// reason: the pairing is the toplevel's own state, and a second place
        /// to record it is a second place to leave it stale. It is what makes
        /// a repeat `get_toplevel_decoration` `already_constructed` and a
        /// toplevel destroyed under a live decoration `orphaned`.
        decoration: Option<u32>,
    },
    DecorationManager,
    ToplevelDecoration {
        toplevel: u32,
    },
    PortalManager {
        generation: u64,
    },
    PortalChoice {
        generation: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClientAccess {
    Public,
    Portal,
}

#[derive(Clone)]
struct ConfigureRegistration {
    xdg_surface: u32,
    toplevel: u32,
    tracker: Arc<Mutex<ConfigureTracker>>,
}

#[derive(Clone, Copy)]
struct KeyboardRegistration {
    after_revision: u64,
}

#[derive(Clone, Copy)]
struct PointerRegistration {
    after_revision: u64,
    version: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PointerEnterAuthority {
    serial: u32,
    surface: u32,
    after_revision: u64,
}

type DeleteReservation = Arc<Mutex<()>>;
type PendingDeletes = Arc<Mutex<BTreeMap<u32, DeleteReservation>>>;
type PointerAuthority = Arc<Mutex<Option<PointerEnterAuthority>>>;

struct KeymapFile {
    file: Arc<File>,
    size: u32,
}

impl KeymapFile {
    fn shared(&self) -> Self {
        Self {
            file: Arc::clone(&self.file),
            size: self.size,
        }
    }
}

/// Per-connection write policy: how long one event may stall, how often a
/// stalled write wakes to ask, and the clock it asks. The clock is injected so
/// a test can expire a deadline without waiting for it.
#[derive(Clone)]
struct WriteDeadline {
    budget: Duration,
    slice: Duration,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl WriteDeadline {
    fn for_access(access: ClientAccess) -> WriteDeadline {
        let budget = match access {
            ClientAccess::Public => CLIENT_WRITE_DEADLINE,
            ClientAccess::Portal => PORTAL_CLIENT_IO_TIMEOUT,
        };
        WriteDeadline {
            budget,
            slice: CLIENT_WRITE_SLICE,
            now: Arc::new(Instant::now),
        }
    }

    /// Records a stall and says whether this event has now been stalled for
    /// the whole budget. The first stall starts the clock, so an event that
    /// never stalls never reads it.
    fn expired(&self, stalled_since: &mut Option<Instant>) -> bool {
        let now = (self.now)();
        let since = *stalled_since.get_or_insert(now);
        now.saturating_duration_since(since) >= self.budget
    }
}

enum WriteFailure {
    Stalled,
    Io(std::io::Error),
}

/// The send timeout expiring is a stall observation, not a failure: the loop
/// that sees it asks the deadline whether to keep waiting.
fn send_slice_expired(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

struct Outbound {
    stream: UnixStream,
    deadline: WriteDeadline,
    disconnected: bool,
}

#[derive(Default)]
struct DeferredOutbound {
    messages: Vec<Vec<u8>>,
    bytes: usize,
    buffer_releases: usize,
}

impl Outbound {
    fn new(stream: UnixStream, deadline: WriteDeadline) -> Result<Outbound, String> {
        // The socket is shared with the dispatch thread's reader, but a send
        // timeout touches only sends, and every send to a client is made here.
        stream
            .set_write_timeout(Some(deadline.slice))
            .map_err(|error| format!("set Wayland client send timeout: {error}"))?;
        Ok(Outbound {
            stream,
            deadline,
            disconnected: false,
        })
    }

    fn send(&mut self, message: &[u8]) -> Result<(), String> {
        if self.disconnected {
            return Ok(());
        }
        let result = self.write_from(message, 0, &mut None);
        self.settle(result, "write Wayland event")
    }

    fn send_with_fd(&mut self, message: &[u8], fd: RawFd) -> Result<(), String> {
        if self.disconnected {
            return Ok(());
        }
        let mut stalled_since = None;
        let result = loop {
            let head = message.get(..CLIENT_WRITE_CHUNK).unwrap_or(message);
            match sys::send_prefix_with_fd(&self.stream, head, fd) {
                // A short count is a slice that expired partway, as in
                // `write_from`, and starts the clock the same way.
                Ok(sent) if sent < head.len() && self.deadline.expired(&mut stalled_since) => {
                    break Err(WriteFailure::Stalled)
                }
                Ok(sent) => break self.write_from(message, sent, &mut stalled_since),
                // Nothing left, the descriptor included, so asking again is
                // not a second copy of it.
                Err(error) if send_slice_expired(&error) => {
                    if self.deadline.expired(&mut stalled_since) {
                        break Err(WriteFailure::Stalled);
                    }
                }
                Err(error) => break Err(WriteFailure::Io(error)),
            }
        };
        self.settle(result, "send Wayland descriptor event")
    }

    /// Writes `message[written..]`, waking every slice to ask the deadline.
    /// The deadline is per event and absolute: a client that drains a few
    /// bytes each slice still has only the budget to take the whole event.
    fn write_from(
        &self,
        message: &[u8],
        mut written: usize,
        stalled_since: &mut Option<Instant>,
    ) -> Result<(), WriteFailure> {
        loop {
            let Some(rest) = message.get(written..) else {
                return Err(WriteFailure::Io(std::io::Error::other(
                    "Wayland event write escaped its message",
                )));
            };
            if rest.is_empty() {
                return Ok(());
            }
            let chunk = rest.get(..CLIENT_WRITE_CHUNK).unwrap_or(rest);
            // Stalled means this call took less than it was offered. A full
            // chunk of a longer event is progress, not a stall.
            let stalled = match (&self.stream).write(chunk) {
                Ok(0) => return Err(WriteFailure::Io(std::io::ErrorKind::WriteZero.into())),
                Ok(count) => {
                    written = written.saturating_add(count);
                    count < chunk.len()
                }
                // A send is interrupted only while it waits for space, so a
                // signal is a stall observation too and cannot extend the wait.
                Err(error)
                    if error.kind() == std::io::ErrorKind::Interrupted
                        || send_slice_expired(&error) =>
                {
                    true
                }
                Err(error) => return Err(WriteFailure::Io(error)),
            };
            if stalled && self.deadline.expired(stalled_since) {
                return Err(WriteFailure::Stalled);
            }
        }
    }

    fn settle(&mut self, result: Result<(), WriteFailure>, what: &str) -> Result<(), String> {
        match result {
            Ok(()) => Ok(()),
            Err(WriteFailure::Io(error)) if sys::write_peer_disconnected(&error) => {
                self.disconnected = true;
                Ok(())
            }
            Err(WriteFailure::Io(error)) => {
                // A prefix may already have left. No later event may be
                // appended to a stream whose framing is now unknown.
                self.disconnected = true;
                Err(format!("{what}: {error}"))
            }
            Err(WriteFailure::Stalled) => {
                // Shutting the socket is what frees the slot: the dispatch
                // thread's read returns and it tears the connection down.
                self.disconnect();
                Err(format!(
                    "{what}: client left the event stalled for {}ms",
                    self.deadline.budget.as_millis()
                ))
            }
        }
    }

    fn disconnect(&mut self) {
        self.disconnected = true;
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

struct Client {
    id: u64,
    access: ClientAccess,
    stream: UnixStream,
    outbound: Arc<Mutex<Outbound>>,
    configurations: Arc<Mutex<BTreeMap<SurfaceKey, ConfigureRegistration>>>,
    keyboards: Arc<Mutex<BTreeMap<u32, KeyboardRegistration>>>,
    pointers: Arc<Mutex<BTreeMap<u32, PointerRegistration>>>,
    popups: PopupRegistrations,
    pointer_authority: PointerAuthority,
    keyboard_active: Arc<AtomicBool>,
    pointer_active: Arc<AtomicBool>,
    data_device_active: Arc<AtomicBool>,
    data_objects: SharedDataObjects,
    foreign_imports: SharedForeignImports,
    portal_managers: SharedPortalManagers,
    pending_deletes: PendingDeletes,
    objects: BTreeMap<u32, Object>,
    /// Events produced while the runtime lock is held for one compound commit.
    /// They leave only after the scene has settled, so a stalled client cannot
    /// hold the global runtime lock in a blocking socket write.
    deferred_outbound: Option<DeferredOutbound>,
    /// Frame callbacks of the transaction in progress, removed from
    /// `objects` and reserved for delete_id. The runtime decides at its end
    /// whether each is answered now or held for its paint.
    committed_callbacks: Vec<u32>,
    /// Storage for the commit transaction being decided and applied,
    /// empty between commits and kept for the next.
    commit_steps: Vec<CommitStep>,
    /// This client's live `wl_buffer`s, for its configure worker's releases.
    buffers: BufferRegistrations,
    /// Sync files a test stands in for the next dmabufs' fences.
    #[cfg(test)]
    test_fences: VecDeque<File>,
    /// Pending stack per parent surface, bottom to top. `None` is the parent
    /// itself; child entries name wl_surface objects rather than protocol ids.
    subsurface_stacks: BTreeMap<u32, Vec<Option<u32>>>,
    runtime: Arc<Mutex<Runtime>>,
    keymap: KeymapFile,
    protocol_error_code: u32,
    /// The object an error names, when that is not the one whose request
    /// raised it. Wayland scopes an error CODE to the INTERFACE of the object
    /// it is reported against, so a code borrowed from another interface is
    /// read as whatever that number means on this one — `orphaned` (2) against
    /// the xdg_toplevel whose destroy raised it is `xdg_toplevel.invalid_size`,
    /// a different fault on a different object. Cleared per dispatch beside the
    /// code, so it can only ever describe the request that set it.
    protocol_error_object: Option<u32>,
    mapped_charges: BTreeMap<u32, BufferCharge>,
    mapped_total: BufferCharge,
    resources: Arc<ClientResourceHighWater>,
}

struct ClientPermit {
    access: ClientAccess,
}

impl ClientPermit {
    fn acquire(access: ClientAccess) -> Result<ClientPermit, String> {
        let (active, limit, label) = match access {
            ClientAccess::Public => (&ACTIVE_PUBLIC_CLIENTS, MAX_PUBLIC_CLIENTS, "public"),
            ClientAccess::Portal => (&ACTIVE_PORTAL_CLIENTS, MAX_PORTAL_CLIENTS, "portal"),
        };
        let mut current = active.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return Err(format!(
                    "refusing {label} Wayland client: {current} connections already active"
                ));
            }
            match active.compare_exchange_weak(
                current,
                current.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(ClientPermit { access }),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for ClientPermit {
    fn drop(&mut self) {
        match self.access {
            ClientAccess::Public => ACTIVE_PUBLIC_CLIENTS.fetch_sub(1, Ordering::AcqRel),
            ClientAccess::Portal => ACTIVE_PORTAL_CLIENTS.fetch_sub(1, Ordering::AcqRel),
        };
    }
}

fn next_serial() -> u32 {
    let value = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
    let folded = value % u64::from(u32::MAX);
    u32::try_from(folded).unwrap_or(1).max(1)
}

fn foreign_handle() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|error| format!("read xdg-foreign handle randomness: {error}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn configure_state_bytes(state: ToplevelState) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8);
    if state.fullscreen {
        bytes.extend_from_slice(&2u32.to_ne_bytes());
    }
    if state.activated {
        bytes.extend_from_slice(&4u32.to_ne_bytes());
    }
    bytes
}

fn send_configure(
    outbound: &Arc<Mutex<Outbound>>,
    registration: &ConfigureRegistration,
    configure: Configure,
) -> Result<(), String> {
    let states = configure_state_bytes(configure.state);
    let mut toplevel = wire::Builder::new();
    toplevel.i32(configure.state.width);
    toplevel.i32(configure.state.height);
    toplevel.array(&states)?;
    let toplevel = toplevel.message(registration.toplevel, 0)?;

    let mut surface = wire::Builder::new();
    surface.u32(configure.serial);
    let surface = surface.message(registration.xdg_surface, XDG_SURFACE_CONFIGURE)?;

    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    outbound.send(&toplevel)?;
    outbound.send(&surface)
}

fn send_toplevel_close(
    outbound: &Arc<Mutex<Outbound>>,
    registration: &ConfigureRegistration,
) -> Result<(), String> {
    let close = wire::Builder::new().message(registration.toplevel, XDG_TOPLEVEL_CLOSE)?;
    outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?
        .send(&close)
}

fn view_status(
    snapshot: &BTreeMap<SurfaceKey, ViewLayout>,
    key: SurfaceKey,
) -> Result<ViewStatus, String> {
    let Some(view) = snapshot.get(&key) else {
        return Ok(ViewStatus::Unmapped);
    };
    let width = i32::try_from(view.rect.width.max(1))
        .map_err(|_| "tile width exceeds XDG i32".to_string())?;
    let height = i32::try_from(view.rect.height.max(1))
        .map_err(|_| "tile height exceeds XDG i32".to_string())?;
    let state = ToplevelState {
        width,
        height,
        activated: view.activated,
        fullscreen: view.fullscreen,
    };
    Ok(if view.visible {
        ViewStatus::Visible(state)
    } else {
        ViewStatus::Hidden(state)
    })
}

fn update_configure(
    outbound: &Arc<Mutex<Outbound>>,
    registration: &ConfigureRegistration,
    status: ViewStatus,
) -> Result<(), String> {
    let mut tracker = registration
        .tracker
        .lock()
        .map_err(|_| "XDG configure tracker lock poisoned".to_string())?;
    let configure = tracker.update(status, next_serial())?;
    if let Some(configure) = configure {
        let sent = send_configure(outbound, registration, configure);
        drop(tracker);
        sent?;
    }
    Ok(())
}

fn configure_worker(
    receiver: Receiver<()>,
    stop: SubscriptionStop,
    runtime: Arc<Mutex<Runtime>>,
    configurations: Arc<Mutex<BTreeMap<SurfaceKey, ConfigureRegistration>>>,
    outbound: Arc<Mutex<Outbound>>,
    client: u64,
    pending_deletes: PendingDeletes,
    buffers: BufferRegistrations,
) -> Result<(), String> {
    let mut deadline: Option<Instant> = None;
    loop {
        let disconnected = match deadline {
            Some(at) => matches!(
                receiver.recv_timeout(at.saturating_duration_since(Instant::now())),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            None => receiver.recv().is_err(),
        };
        if disconnected || stop.is_stopped() {
            return Ok(());
        }
        let (snapshot, (shown, next_deadline), closing, released, disconnect) = {
            let mut runtime = runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?;
            (
                runtime.layout_snapshot(),
                runtime.take_presented_callbacks(client, Instant::now()),
                runtime.close_requested(client),
                runtime.take_lease_releases(client),
                runtime.take_disconnect(client),
            )
        };
        // The runtime ended this client: fences it let pass their bound, or
        // a held commit that failed. Shutting the socket ends its dispatch
        // thread, which tears the connection down.
        if disconnect {
            outbound
                .lock()
                .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                .disconnect();
            return Ok(());
        }
        // The buffers whose leases ended, given back outside the lock.
        for (object, serial) in released {
            give_back_from_worker(&outbound, &buffers, object, serial)?;
        }
        deadline = next_deadline;
        let configurations = configurations
            .lock()
            .map_err(|_| "configure registration lock poisoned".to_string())?;
        for (key, registration) in configurations.iter() {
            update_configure(&outbound, registration, view_status(&snapshot, *key)?)?;
        }
        // `Super+q`'s request, after the configures it may follow. Taken
        // with the registrations held, so a toplevel destroyed meanwhile has
        // already taken its request with it and one created after cannot be
        // found in its place. Nesting is deadlock-free because no thread
        // takes the registrations while holding the runtime lock. A surface
        // that no longer wears a toplevel has nothing to close, and a
        // request queued after the check above brings its own wake.
        let closes = if closing {
            runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?
                .take_close_requests(client)
        } else {
            Vec::new()
        };
        for surface in closes {
            let key = SurfaceKey {
                client,
                object: surface,
            };
            if let Some(registration) = configurations.get(&key) {
                send_toplevel_close(&outbound, registration)?;
            }
        }
        // After the configures: a client drawing on `done` then draws at
        // the size it was just told.
        for callback in &shown {
            send_frame_done(&outbound, &pending_deletes, *callback)?;
        }
        if !shown.is_empty() {
            runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?
                .presented_callbacks_sent(client, shown.len());
        }
        if outbound
            .lock()
            .map_err(|_| "Wayland outbound lock poisoned".to_string())?
            .disconnected
        {
            return Ok(());
        }
    }
}

fn keymap_file(directory: &Path) -> Result<KeymapFile, String> {
    let mut bytes = Vec::with_capacity(XKB_KEYMAP.len().saturating_add(1));
    bytes.extend_from_slice(XKB_KEYMAP.as_bytes());
    bytes.push(0);
    let size = u32::try_from(bytes.len()).map_err(|_| "XKB keymap exceeds u32".to_string())?;
    for _ in 0..32 {
        let sequence = NEXT_KEYMAP_FILE.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".td-keymap-{}-{sequence}", std::process::id()));
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("create XKB keymap {}: {error}", path.display())),
        };
        let read_only = (|| {
            // Restore owner access that an unusual umask may remove.
            file.set_permissions(Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod XKB keymap {}: {e}", path.display()))?;
            file.write_all_at(&bytes, 0)
                .map_err(|e| format!("write XKB keymap: {e}"))?;
            File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
                .map_err(|e| format!("reopen XKB keymap read-only: {e}"))
        })();
        let unlink = fs::remove_file(&path)
            .map_err(|e| format!("unlink XKB keymap {}: {e}", path.display()));
        return match (read_only, unlink) {
            (Ok(read_only), Ok(())) => Ok(KeymapFile {
                file: Arc::new(read_only),
                size,
            }),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(unlink_error)) => Err(format!("{error}; {unlink_error}")),
        };
    }
    Err("could not reserve a unique XKB keymap file".into())
}

fn keyboard_message(object: u32, serial: u32, event: &KeyboardEvent) -> Result<Vec<u8>, String> {
    let (opcode, builder) = match event {
        KeyboardEvent::Enter { surface, keys } => {
            let mut bytes = Vec::with_capacity(keys.len().saturating_mul(4));
            for key in keys {
                bytes.extend_from_slice(&key.to_ne_bytes());
            }
            let mut builder = wire::Builder::new();
            builder.u32(serial);
            builder.u32(surface.object);
            builder.array(&bytes)?;
            (1, builder)
        }
        KeyboardEvent::Leave { surface } => {
            let mut builder = wire::Builder::new();
            builder.u32(serial);
            builder.u32(surface.object);
            (2, builder)
        }
        KeyboardEvent::Key { input, .. } => {
            let mut builder = wire::Builder::new();
            builder.u32(serial);
            builder.u32(input.time);
            builder.u32(input.key);
            builder.u32(input.state.wire());
            (3, builder)
        }
        KeyboardEvent::Modifiers { state, .. } => {
            let mut builder = wire::Builder::new();
            builder.u32(serial);
            builder.u32(state.depressed);
            builder.u32(state.latched);
            builder.u32(state.locked);
            builder.u32(state.group);
            (4, builder)
        }
    };
    builder.message(object, opcode)
}

fn send_keyboard_event(
    outbound: &Arc<Mutex<Outbound>>,
    object: u32,
    serial: u32,
    event: &KeyboardEvent,
) -> Result<(), String> {
    let message = keyboard_message(object, serial, event)?;
    outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?
        .send(&message)
}

fn send_keyboard_initial(
    outbound: &Arc<Mutex<Outbound>>,
    object: u32,
    version: u32,
    client: u64,
    snapshot: &KeyboardSnapshot,
    file: &File,
    size: u32,
) -> Result<(), String> {
    let mut keymap = wire::Builder::new();
    keymap.u32(1);
    keymap.u32(size);
    let keymap = keymap.message(object, 0)?;
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    outbound.send_with_fd(&keymap, file.as_raw_fd())?;
    if version >= 4 {
        let mut repeat = wire::Builder::new();
        repeat.i32(25);
        repeat.i32(600);
        outbound.send(&repeat.message(object, 5)?)?;
    }
    if let Some(surface) = snapshot.focus.filter(|surface| surface.client == client) {
        outbound.send(&keyboard_message(
            object,
            next_serial(),
            &KeyboardEvent::Enter {
                surface,
                keys: snapshot.keys.clone(),
            },
        )?)?;
        outbound.send(&keyboard_message(
            object,
            next_serial(),
            &KeyboardEvent::Modifiers {
                surface,
                state: snapshot.modifiers,
            },
        )?)?;
    }
    Ok(())
}

fn pointer_fixed(value: i32) -> Result<i32, String> {
    value
        .checked_mul(256)
        .ok_or_else(|| format!("pointer coordinate {value} exceeds wl_fixed"))
}

fn pointer_message(
    object: u32,
    serial: Option<u32>,
    event: &PointerEvent,
) -> Result<Vec<u8>, String> {
    let (opcode, builder) = match event {
        PointerEvent::Enter { target } => {
            let mut builder = wire::Builder::new();
            builder.u32(serial.ok_or_else(|| "pointer enter lacks serial".to_string())?);
            builder.u32(target.surface.object);
            builder.i32(pointer_fixed(target.x)?);
            builder.i32(pointer_fixed(target.y)?);
            (0, builder)
        }
        PointerEvent::Leave { surface } => {
            let mut builder = wire::Builder::new();
            builder.u32(serial.ok_or_else(|| "pointer leave lacks serial".to_string())?);
            builder.u32(surface.object);
            (1, builder)
        }
        PointerEvent::Motion { time, target } => {
            let mut builder = wire::Builder::new();
            builder.u32(*time);
            builder.i32(pointer_fixed(target.x)?);
            builder.i32(pointer_fixed(target.y)?);
            (2, builder)
        }
        PointerEvent::Button { input, .. } => {
            let mut builder = wire::Builder::new();
            builder.u32(serial.ok_or_else(|| "pointer button lacks serial".to_string())?);
            builder.u32(input.time);
            builder.u32(input.button);
            builder.u32(input.state.wire());
            (3, builder)
        }
        PointerEvent::Axis { time, step, .. } => {
            let mut builder = wire::Builder::new();
            builder.u32(*time);
            builder.u32(step.axis.wire());
            builder.i32(pointer_fixed(step.value)?);
            (4, builder)
        }
    };
    builder.message(object, opcode)
}

/// The messages one routed event becomes for a client at `version`. Only an
/// axis is ever more than one, and only from version 5: the notch count is a
/// separate event qualifying the axis it accompanies, and it precedes it
/// because a client reading the frame in order should know what kind of
/// scroll it is before it is handed a distance.
///
/// `carries_source` is the frame's answer rather than this event's. The
/// protocol says `axis_source` "carries the source information for all events
/// within that frame", so it belongs to the FRAME — and a tilting wheel, which
/// reports both axes at once, is two axis events under one frame. Passed in
/// rather than decided here so this stays a function of one event.
fn pointer_messages(
    object: u32,
    version: u32,
    serial: Option<u32>,
    event: &PointerEvent,
    carries_source: bool,
) -> Result<Vec<Vec<u8>>, String> {
    let mut messages = Vec::new();
    if let PointerEvent::Axis { step, .. } = event {
        if version >= WL_POINTER_AXIS_EVENTS_SINCE {
            if carries_source {
                let mut source = wire::Builder::new();
                source.u32(WL_POINTER_AXIS_SOURCE_WHEEL);
                messages.push(source.message(object, WL_POINTER_AXIS_SOURCE)?);
            }
            if version <= WL_POINTER_AXIS_DISCRETE_LAST {
                let mut discrete = wire::Builder::new();
                discrete.u32(step.axis.wire());
                discrete.i32(step.detents);
                messages.push(discrete.message(object, WL_POINTER_AXIS_DISCRETE)?);
            }
        }
    }
    messages.push(pointer_message(object, serial, event)?);
    Ok(messages)
}

fn pointer_event_serial(
    event: &PointerEvent,
    authority: Option<PointerEnterAuthority>,
) -> Option<u32> {
    match event {
        PointerEvent::Enter { target } => Some(
            authority
                .filter(|candidate| candidate.surface == target.surface.object)
                .map_or_else(next_serial, |candidate| candidate.serial),
        ),
        PointerEvent::Leave { .. } | PointerEvent::Button { .. } => Some(next_serial()),
        // Neither carries one: the protocol gives a serial to the events a
        // client may quote back as authority for a request — a grab, a
        // cursor set — and neither a move nor a notch is one of those.
        PointerEvent::Motion { .. } | PointerEvent::Axis { .. } => None,
    }
}

fn send_pointer_initial(
    outbound: &Arc<Mutex<Outbound>>,
    object: u32,
    version: u32,
    client: u64,
    snapshot: PointerSnapshot,
    serial: Option<u32>,
) -> Result<(), String> {
    let Some(target) = snapshot
        .focus
        .filter(|target| target.surface.client == client)
    else {
        return Ok(());
    };
    let serial = serial.ok_or_else(|| "pointer enter lacks an authority serial".to_string())?;
    let enter = pointer_message(object, Some(serial), &PointerEvent::Enter { target })?;
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    outbound.send(&enter)?;
    if version >= 5 {
        outbound.send(&wire::Builder::new().message(object, 5)?)?;
    }
    Ok(())
}

fn send_pointer_frame(
    outbound: &Arc<Mutex<Outbound>>,
    pointers: &BTreeMap<u32, PointerRegistration>,
    authority: &mut Option<PointerEnterAuthority>,
    frame: &RoutedPointerFrame,
) -> Result<(), String> {
    let serials: Vec<Option<u32>> = frame
        .events
        .iter()
        .map(|event| pointer_event_serial(event, *authority))
        .collect();
    // One per FRAME, so the first axis carries the source and a second — a
    // tilting wheel reports both — carries none. Computed once here rather
    // than per pointer object, because which axis is first is a property of
    // the frame and not of who is being sent it.
    let mut seen_axis = false;
    let sources: Vec<bool> = frame
        .events
        .iter()
        .map(|event| {
            let axis = matches!(event, PointerEvent::Axis { .. });
            let first = axis && !seen_axis;
            seen_axis |= axis;
            first
        })
        .collect();
    let mut sent = false;
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    for (object, registration) in pointers {
        if frame.revision <= registration.after_revision {
            continue;
        }
        sent = true;
        for ((event, serial), source) in frame.events.iter().zip(&serials).zip(&sources) {
            for message in pointer_messages(*object, registration.version, *serial, event, *source)?
            {
                outbound.send(&message)?;
            }
        }
        if registration.version >= 5 {
            outbound.send(&wire::Builder::new().message(*object, 5)?)?;
        }
    }
    if sent
        && authority
            .as_ref()
            .is_none_or(|current| frame.revision > current.after_revision)
    {
        for (event, serial) in frame.events.iter().zip(&serials) {
            match event {
                PointerEvent::Enter { target } => {
                    let serial =
                        serial.ok_or_else(|| "pointer enter lacks generated serial".to_string())?;
                    *authority = Some(PointerEnterAuthority {
                        serial,
                        surface: target.surface.object,
                        after_revision: frame.revision,
                    });
                }
                PointerEvent::Leave { .. } => *authority = None,
                _ => {}
            }
        }
    }
    Ok(())
}

/// `wl_callback.done` for a frame callback, then the delete_id its
/// reservation waits on. Sent by the client's own thread when the paint was
/// already on glass, and by its configure worker when the paint lands.
fn send_frame_done(
    outbound: &Arc<Mutex<Outbound>>,
    pending_deletes: &PendingDeletes,
    callback: u32,
) -> Result<(), String> {
    static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
    let mut done = wire::Builder::new();
    // Wayland frame time wraps modulo 2^32 milliseconds.
    done.u32(ORIGIN.elapsed().as_millis() as u32);
    let message = done.message(callback, WL_CALLBACK_DONE)?;
    outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?
        .send(&message)?;
    send_reserved_delete_id(outbound, pending_deletes, callback)
}

fn send_reserved_delete_id(
    outbound: &Arc<Mutex<Outbound>>,
    pending_deletes: &PendingDeletes,
    id: u32,
) -> Result<(), String> {
    let reservation = pending_deletes
        .lock()
        .map_err(|_| "pending object deletion lock poisoned".to_string())?
        .get(&id)
        .cloned()
        .ok_or_else(|| format!("object {id} has no pending deletion"))?;
    let _reservation = reservation
        .lock()
        .map_err(|_| format!("object {id} deletion lock poisoned"))?;
    let mut event = wire::Builder::new();
    event.u32(id);
    let message = event.message(1, 1)?;
    outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?
        .send(&message)?;
    let removed = pending_deletes
        .lock()
        .map_err(|_| "pending object deletion lock poisoned".to_string())?
        .remove(&id);
    if removed.is_some() {
        Ok(())
    } else {
        Err(format!("object {id} deletion reservation disappeared"))
    }
}

/// Each live `wl_buffer` object of a client, by id, with the serial of the
/// buffer it names: what lets a thread other than the dispatch thread
/// address a release. The dispatch thread drops an entry before it
/// retires the id.
type BufferRegistrations = Arc<Mutex<BTreeMap<u32, u64>>>;

/// `wl_buffer.release` from the configure worker, for a buffer whose lease
/// ended: `give_back_buffer`'s serial check, against the registrations.
///
/// OUTBOUND FIRST, then the registrations, for `dismiss_from_seat`'s
/// reason: `remove_object` drops the registration and then sends
/// `delete_id` through this same outbound, so while this hold lasts no id
/// can be retired, and a registration still naming the serial proves the
/// id still names the buffer. The registrations are never held across a
/// lock that waits on them.
fn give_back_from_worker(
    outbound: &Arc<Mutex<Outbound>>,
    buffers: &BufferRegistrations,
    object: u32,
    serial: u64,
) -> Result<(), String> {
    let message = wire::Builder::new().message(object, WL_BUFFER_RELEASE)?;
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    let current = buffers
        .lock()
        .map_err(|_| "buffer registration lock poisoned".to_string())?
        .get(&object)
        .copied();
    if current != Some(serial) {
        return Ok(());
    }
    outbound.send(&message)
}

/// Tell a client one of its menus is over, on the SEAT's thread — the only
/// thread a press the compositor saw can reach it from, since the dispatch
/// thread may be blocked on a client that is sending nothing.
///
/// The WIRE and nothing else. The pixels left the scene and the dismissal was
/// recorded when the runtime read the press, both in one call on one thread, so
/// no commit can land between them and paint the menu back. What is left is the
/// event, which cannot be sent there because addressing it needs this client's
/// own registrations.
///
/// What no thread here can do is REFUND the client's ceiling:
/// `mapped_charges` is the dispatch thread's own field, and the refund arrives
/// when the client destroys the menu it has just been told about. A client that
/// never destroys keeps its own quota spent, which is its ceiling and nobody
/// else's.
///
/// Silent for a surface with no popup registered, and for one that has since
/// been given a different menu: the client destroyed the one this was about,
/// which is the outcome the event asks for anyway.
fn dismiss_from_seat(
    surface: u32,
    popup: u32,
    popups: &PopupRegistrations,
    outbound: &Arc<Mutex<Outbound>>,
) -> Result<(), String> {
    // OUTBOUND FIRST, then the registrations, and the order is the whole of
    // the reasoning here.
    //
    // What has to hold is that `popup_done` precedes `wl_display.delete_id` on
    // the wire, because an id is not an identity: the dispatch thread answers
    // `xdg_popup.destroy` by dropping the registration and then retiring the
    // id, after which the client may bind that number to something else, and an
    // event aimed at a number read a moment ago would land on whatever now
    // wears it. Taking `outbound` before the lookup gets that: `remove_object`
    // sends `delete_id` through this same `outbound`, so while this hold lasts
    // no id can be retired, and a registration still naming this popup proves
    // none has been.
    //
    // Holding the REGISTRATIONS across the send would get it too, and that is
    // what td did until review built the interleaving. `Outbound::send`
    // waits out its write deadline on a client that stops reading, seconds
    // rather than a frame — and `Runtime::record_dismissal` takes
    // this same registration lock with the RUNTIME lock held. One client going
    // quiet mid-dismissal would leave the seat thread holding the
    // registrations inside a blocked write while the input thread waits for
    // them holding the runtime lock, and every other client's input, commits
    // and repaints wait behind that. The registrations must never be held
    // across the write; `outbound` may be, since blocking on it is the
    // client's own thread waiting on the client's own socket.
    let message = wire::Builder::new().message(popup, XDG_POPUP_POPUP_DONE)?;
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    {
        let registrations = popups
            .lock()
            .map_err(|_| "popup registration lock poisoned".to_string())?;
        let Some(entry) = registrations.get(&surface) else {
            return Ok(());
        };
        if entry.popup != popup {
            return Ok(());
        }
    }
    outbound.send(&message)
}

fn allocate_data_offer(data: &mut DataObjects) -> Result<u32, String> {
    if data.offers.len() >= MAX_DATA_OFFERS {
        return Err(format!(
            "client retained more than {MAX_DATA_OFFERS} wl_data_offer objects"
        ));
    }
    let id = data.next_server_id;
    data.next_server_id = id
        .checked_add(1)
        .ok_or_else(|| "server-created Wayland object ids exhausted".to_string())?;
    Ok(id)
}

/// Build one selection update while holding the client-local data-object
/// state. The caller sends only after this returns, so no global runtime lock
/// can be held across a socket write. A device's revision is advanced with its
/// offer creation, which also makes a registration racing an already-queued
/// focus event see exactly one of the initial or queued update.
fn data_selection_messages(
    data: &mut DataObjects,
    update: &SelectionUpdate,
    only: Option<u32>,
) -> Result<Vec<Vec<u8>>, String> {
    let targets: Vec<u32> = data
        .devices
        .iter()
        .filter_map(|(id, registration)| {
            (only.is_none_or(|wanted| wanted == *id)
                && update.revision > registration.after_revision)
                .then_some(*id)
        })
        .collect();
    if update.source.is_some() && data.offers.len().saturating_add(targets.len()) > MAX_DATA_OFFERS
    {
        return Err(format!(
            "selection would exceed the {MAX_DATA_OFFERS}-offer client limit"
        ));
    }
    let mut messages = Vec::new();
    for device in targets {
        let (version, old_offer) = {
            let registration = data
                .devices
                .get_mut(&device)
                .ok_or_else(|| format!("data device {device} disappeared during update"))?;
            registration.after_revision = update.revision;
            (registration.version, registration.active_offer.take())
        };
        if let Some(old_offer) = old_offer {
            if let Some(offer) = data.offers.get_mut(&old_offer) {
                offer.valid = false;
            }
        }
        let Some(source) = &update.source else {
            let mut selection = wire::Builder::new();
            selection.u32(0);
            messages.push(selection.message(device, WL_DATA_DEVICE_SELECTION)?);
            continue;
        };
        let offer_id = allocate_data_offer(data)?;
        data.offers.insert(
            offer_id,
            DataOffer {
                version,
                source: source.identity,
                mime_types: Arc::clone(&source.mime_types),
                valid: true,
            },
        );
        let registration = data
            .devices
            .get_mut(&device)
            .ok_or_else(|| format!("data device {device} disappeared during offer creation"))?;
        registration.active_offer = Some(offer_id);

        let mut introduced = wire::Builder::new();
        introduced.u32(offer_id);
        messages.push(introduced.message(device, WL_DATA_DEVICE_DATA_OFFER)?);
        for mime_type in source.mime_types.iter() {
            let mut offered = wire::Builder::new();
            offered.string(mime_type)?;
            messages.push(offered.message(offer_id, WL_DATA_OFFER_OFFER)?);
        }
        let mut selection = wire::Builder::new();
        selection.u32(offer_id);
        messages.push(selection.message(device, WL_DATA_DEVICE_SELECTION)?);
    }
    Ok(messages)
}

fn send_data_selection(
    data: &SharedDataObjects,
    outbound: &Arc<Mutex<Outbound>>,
    update: &SelectionUpdate,
    only: Option<u32>,
) -> Result<(), String> {
    let mut data = data
        .lock()
        .map_err(|_| "data-object registration lock poisoned".to_string())?;
    let messages = data_selection_messages(&mut data, update, only)?;
    if messages.is_empty() {
        return Ok(());
    }
    // The client-local data lock spans this client's outbound write. It is
    // never taken by the runtime or an input thread, so a stalled peer can
    // block only its own dispatch. In exchange, wl_data_device.release and
    // wl_data_offer.destroy cannot retire an object between creation in the
    // registration map and the event that introduces it on the wire.
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    for message in messages {
        outbound.send(&message)?;
    }
    Ok(())
}

fn invalidate_data_selection(data: &SharedDataObjects, revision: u64) -> Result<(), String> {
    let mut data = data
        .lock()
        .map_err(|_| "data-object registration lock poisoned".to_string())?;
    let devices: Vec<u32> = data
        .devices
        .iter()
        .filter_map(|(id, registration)| (revision > registration.after_revision).then_some(*id))
        .collect();
    for device in devices {
        let old_offer = {
            let registration = data
                .devices
                .get_mut(&device)
                .ok_or_else(|| format!("data device {device} disappeared during focus loss"))?;
            registration.after_revision = revision;
            registration.active_offer.take()
        };
        if let Some(old_offer) = old_offer {
            if let Some(offer) = data.offers.get_mut(&old_offer) {
                offer.valid = false;
            }
        }
    }
    Ok(())
}

fn data_source_is_live(data: &DataObjects, source: DataSourceIdentity) -> bool {
    data.sources.get(&source.object).copied() == Some(source.generation)
}

/// An exact, owned selection endpoint whose raw descriptor stays confined to
/// the protocol server. The runtime may route this opaque capability between
/// clients, but only this module can attach it to a Wayland event.
pub(crate) struct TransferEndpoint(std::fs::File);

impl TransferEndpoint {
    pub(crate) fn from_file(file: std::fs::File) -> Self {
        Self(file)
    }
    pub(crate) fn into_file(self) -> std::fs::File {
        self.0
    }

    fn adopt(fd: RawFd) -> Result<TransferEndpoint, String> {
        sys::ReceivedFd::adopt(fd).map(|fd| TransferEndpoint(sys::ReceivedFd::into_file(fd)))
    }
}

fn send_data_source_cancelled(
    data: &SharedDataObjects,
    outbound: &Arc<Mutex<Outbound>>,
    source: DataSourceIdentity,
) -> Result<(), String> {
    let data = data
        .lock()
        .map_err(|_| "data-object registration lock poisoned".to_string())?;
    if !data_source_is_live(&data, source) {
        return Ok(());
    }
    let message = wire::Builder::new().message(source.object, WL_DATA_SOURCE_CANCELLED)?;
    outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?
        .send(&message)
}

fn send_data_source_data(
    data: &SharedDataObjects,
    outbound: &Arc<Mutex<Outbound>>,
    source: DataSourceIdentity,
    mime_type: &str,
    file: &TransferEndpoint,
) -> Result<(), String> {
    let data = data
        .lock()
        .map_err(|_| "data-object registration lock poisoned".to_string())?;
    if !data_source_is_live(&data, source) {
        return Ok(());
    }
    let mut event = wire::Builder::new();
    event.string(mime_type)?;
    let message = event.message(source.object, WL_DATA_SOURCE_SEND)?;
    outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?
        .send_with_fd(&message, file.0.as_raw_fd())
}

fn send_foreign_destroyed(
    imports: &SharedForeignImports,
    outbound: &Arc<Mutex<Outbound>>,
    identities: &[ForeignImportIdentity],
) -> Result<(), String> {
    let mut imports = imports
        .lock()
        .map_err(|_| "xdg-foreign import registration lock poisoned".to_string())?;
    let mut messages = Vec::new();
    for identity in identities {
        if imports.get(&identity.object).copied() != Some(identity.generation) {
            continue;
        }
        imports.remove(&identity.object);
        messages.push(wire::Builder::new().message(identity.object, XDG_IMPORTED_DESTROYED)?);
    }
    if messages.is_empty() {
        return Ok(());
    }
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    for message in messages {
        outbound.send(&message)?;
    }
    Ok(())
}

/// A poisoned lock's error, `what` naming the lock.
fn poisoned<T>(what: &'static str) -> impl FnOnce(std::sync::PoisonError<T>) -> String {
    move |_| what.into()
}

/// One open-with request's answer, sent only while its choice object is the
/// one the answer is for and still unanswered: an id destroyed and reused
/// before delivery receives nothing.
fn send_portal_choice(
    managers: &SharedPortalManagers,
    outbound: &Arc<Mutex<Outbound>>,
    identity: PortalChoiceIdentity,
    answer: &ChoiceAnswer,
) -> Result<(), String> {
    let mut managers = managers
        .lock()
        .map_err(poisoned("portal-manager registration lock poisoned"))?;
    if managers.choice != Some(identity) {
        return Ok(());
    }
    managers.choice = None;
    let mut event = wire::Builder::new();
    let opcode = match answer {
        ChoiceAnswer::Chosen(name) => {
            event.string(name)?;
            PORTAL_CHOICE_CHOSEN
        }
        ChoiceAnswer::Cancelled => PORTAL_CHOICE_CANCELLED,
        ChoiceAnswer::Refused => PORTAL_CHOICE_REFUSED,
    };
    let message = event.message(identity.object, opcode)?;
    // Under the registration gate, as a dialog's revocation is, so a
    // concurrent destroy cannot interleave.
    outbound
        .lock()
        .map_err(poisoned("Wayland outbound lock poisoned"))?
        .send(&message)
}

fn send_portal_dialogs_standalone(
    managers: &SharedPortalManagers,
    outbound: &Arc<Mutex<Outbound>>,
    notices: &[PortalDialogNotice],
) -> Result<(), String> {
    let mut managers = managers
        .lock()
        .map_err(|_| "portal-manager registration lock poisoned".to_string())?;
    let mut messages = Vec::new();
    for notice in notices {
        if managers.managers.get(&notice.manager.object).copied() != Some(notice.manager)
            || managers.dialogs.get(&notice.surface).copied()
                != Some((notice.manager, notice.revision))
        {
            continue;
        }
        managers.dialogs.remove(&notice.surface);
        let mut event = wire::Builder::new();
        event.u32(notice.surface);
        event.u32(PORTAL_DIALOG_STANDALONE);
        messages.push(event.message(notice.manager.object, PORTAL_DIALOG_STATE)?);
    }
    if messages.is_empty() {
        return Ok(());
    }
    // Keep the client-local registration gate through delivery. A concurrent
    // get/dismiss records its newer revision and acknowledgement under this
    // same gate, so a queued revocation can neither follow that newer answer
    // nor resurrect a recycled manager id. No Runtime lock is held here, and
    // the private socket has a finite write timeout.
    let mut outbound = outbound
        .lock()
        .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
    for message in messages {
        outbound.send(&message)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn seat_worker(
    receiver: Receiver<KeyboardDelivery>,
    stop: KeyboardSubscriptionStop,
    keyboards: Arc<Mutex<BTreeMap<u32, KeyboardRegistration>>>,
    pointers: Arc<Mutex<BTreeMap<u32, PointerRegistration>>>,
    popups: PopupRegistrations,
    pointer_authority: PointerAuthority,
    pending_deletes: PendingDeletes,
    data: SharedDataObjects,
    foreign_imports: SharedForeignImports,
    portal_managers: SharedPortalManagers,
    outbound: Arc<Mutex<Outbound>>,
) -> Result<(), String> {
    while let Ok(delivery) = receiver.recv() {
        if stop.is_stopped() {
            let mut pending = pending_deletes
                .lock()
                .map_err(|_| "pending object deletion lock poisoned".to_string())?;
            for delivery in std::iter::once(delivery).chain(receiver.try_iter()) {
                if let KeyboardDelivery::DeleteId(id) = delivery {
                    pending.remove(&id);
                }
            }
            return Ok(());
        }
        let event = match delivery {
            KeyboardDelivery::Event(event) => Some(event),
            KeyboardDelivery::Pointer(frame) => {
                let pointers = pointers
                    .lock()
                    .map_err(|_| "pointer registration lock poisoned".to_string())?;
                let mut authority = pointer_authority
                    .lock()
                    .map_err(|_| "pointer authority lock poisoned".to_string())?;
                send_pointer_frame(&outbound, &pointers, &mut authority, &frame)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                None
            }
            KeyboardDelivery::DeleteId(id) => {
                send_reserved_delete_id(&outbound, &pending_deletes, id)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::Selection(update) => {
                let _delivery = data
                    .lock_delivery()
                    .map_err(|_| "data delivery lock poisoned".to_string())?;
                send_data_selection(&data, &outbound, &update, None)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::SelectionFocusLost(revision) => {
                let _delivery = data
                    .lock_delivery()
                    .map_err(|_| "data delivery lock poisoned".to_string())?;
                invalidate_data_selection(&data, revision)?;
                continue;
            }
            KeyboardDelivery::DataSourceCancelled(source) => {
                let _delivery = data
                    .lock_delivery()
                    .map_err(|_| "data delivery lock poisoned".to_string())?;
                send_data_source_cancelled(&data, &outbound, source)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::DataSourceSend {
                source,
                mime_type,
                file,
            } => {
                let _delivery = data
                    .lock_delivery()
                    .map_err(|_| "data delivery lock poisoned".to_string())?;
                send_data_source_data(&data, &outbound, source, &mime_type, &file)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::ForeignDestroyed(identities) => {
                send_foreign_destroyed(&foreign_imports, &outbound, &identities)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::PortalChoice(identity, answer) => {
                send_portal_choice(&portal_managers, &outbound, identity, &answer)?;
                if outbound
                    .lock()
                    .map_err(poisoned("Wayland outbound lock poisoned"))?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::PortalDialogsStandalone(notices) => {
                send_portal_dialogs_standalone(&portal_managers, &outbound, &notices)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
            KeyboardDelivery::PopupDone { surface, popup } => {
                dismiss_from_seat(surface, popup, &popups, &outbound)?;
                if outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .disconnected
                {
                    return Ok(());
                }
                continue;
            }
        };
        let Some(event) = event else {
            continue;
        };
        let keyboards = keyboards
            .lock()
            .map_err(|_| "keyboard registration lock poisoned".to_string())?;
        let serial = next_serial();
        for (object, registration) in keyboards.iter() {
            if event.revision > registration.after_revision {
                send_keyboard_event(&outbound, *object, serial, &event.event)?;
            }
        }
        if outbound
            .lock()
            .map_err(|_| "Wayland outbound lock poisoned".to_string())?
            .disconnected
        {
            return Ok(());
        }
    }
    if stop.is_stopped() {
        Ok(())
    } else {
        Err("seat event queue closed before client teardown".into())
    }
}

#[allow(clippy::too_many_arguments)]
fn supervise_seat_worker(
    client: u64,
    receiver: Receiver<KeyboardDelivery>,
    stop: KeyboardSubscriptionStop,
    keyboards: Arc<Mutex<BTreeMap<u32, KeyboardRegistration>>>,
    pointers: Arc<Mutex<BTreeMap<u32, PointerRegistration>>>,
    popups: PopupRegistrations,
    pointer_authority: PointerAuthority,
    pending_deletes: PendingDeletes,
    data: SharedDataObjects,
    foreign_imports: SharedForeignImports,
    portal_managers: SharedPortalManagers,
    outbound: Arc<Mutex<Outbound>>,
) -> Result<(), String> {
    let result = seat_worker(
        receiver,
        stop,
        keyboards,
        pointers,
        popups,
        pointer_authority,
        pending_deletes,
        data,
        foreign_imports,
        portal_managers,
        Arc::clone(&outbound),
    );
    if let Err(error) = &result {
        eprintln!("td-compositor: client {client} seat: {error}");
        if let Ok(mut outbound) = outbound.lock() {
            outbound.disconnect();
        }
    }
    result
}

/// Leave room for an output-sized surface alongside the client's other pixels.
fn client_surface_limit(output: OutputDimensions) -> usize {
    let frame_bytes = output
        .width
        .saturating_mul(output.height)
        .saturating_mul(SHM_BYTES_PER_PIXEL)
        .min(MAX_UI_FRAME_BYTES);
    MAX_UI_FRAME_BYTES + frame_bytes
}

/// Output-sized dmabufs one client may make td hold at once. The lease rule
/// (applications/hardware-rendering.md, "Accepting GPU buffers") holds a
/// dmabuf while it is a surface's current buffer, while its commit awaits
/// its fence or is queued behind that one, and after it is replaced until
/// the flip that replaced it completes: four, so a fullscreen client's swap
/// chain fits with one buffer in each of those states.
const CLIENT_OUTPUT_DMABUFS: usize = 4;

/// The device memory one client may make td hold: its swap chain at the
/// output's size beside the same allowance the copied limit leaves for
/// smaller surfaces, which also absorbs a driver's pitch, height and page
/// padding, since a dmabuf is charged its whole allocation.
fn client_device_limit(output: OutputDimensions) -> usize {
    let frame_bytes = output
        .width
        .saturating_mul(output.height)
        .saturating_mul(SHM_BYTES_PER_PIXEL)
        .min(MAX_UI_FRAME_BYTES);
    MAX_UI_FRAME_BYTES.saturating_add(frame_bytes.saturating_mul(CLIENT_OUTPUT_DMABUFS))
}

/// What one client's surfaces may hold, per kind, at this output's size.
/// The per-client buffer ceiling, written here as the one literal that
/// names it, so a new kind stops this compiling until its limit is stated.
fn client_surface_ceiling(output: OutputDimensions) -> BufferCeiling {
    BufferCeiling {
        host_bytes: client_surface_limit(output),
        device_bytes: client_device_limit(output),
    }
}

/// This client's buffer total after replacing one surface's charge, refused
/// if it would exceed `ceiling`.
///
/// The ceiling names its limit PER KIND rather than passing a number, so a
/// kind whose bytes are a card's cannot be admitted or refused by a bound on
/// this process's address space.
fn client_surface_total(
    current: BufferCharge,
    prior: BufferCharge,
    proposed: BufferCharge,
    ceiling: BufferCeiling,
) -> Result<BufferCharge, String> {
    let retained = current
        .checked_sub(prior)
        .ok_or_else(|| "client surface charge accounting underflow".to_string())?;
    let next = retained
        .checked_add(proposed)
        .ok_or_else(|| "client surface charge accounting overflow".to_string())?;
    if !next.fits(ceiling) {
        let (needed, kind, limit) = next.exceeded(ceiling);
        return Err(format!(
            "client surfaces need {needed}{kind} bytes, exceeding {limit}"
        ));
    }
    Ok(next)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ShmUsage {
    pools: usize,
    bytes: usize,
}

fn retain_shm_reference(pools: &mut BTreeMap<usize, usize>, file: &Arc<File>, size: usize) {
    let identity = Arc::as_ptr(file) as usize;
    pools
        .entry(identity)
        .and_modify(|retained| *retained = (*retained).max(size))
        .or_insert(size);
}

fn retain_pending_buffer(pools: &mut BTreeMap<usize, usize>, pending: &Option<PendingBuffer>) {
    if let Some(PendingBuffer::Buffer { buffer, .. }) = pending {
        retain_shm_reference(
            pools,
            &buffer.file,
            buffer.pool_charge.load(Ordering::Relaxed),
        );
    }
}

fn retain_object_shm(pools: &mut BTreeMap<usize, usize>, object: &Object) {
    match object {
        Object::Pool(pool) => retain_shm_reference(
            pools,
            &pool.file,
            pool.size.max(pool.charge.load(Ordering::Relaxed)),
        ),
        Object::Buffer(buffer) => {
            retain_shm_reference(
                pools,
                &buffer.file,
                buffer.pool_charge.load(Ordering::Relaxed),
            );
        }
        Object::Surface(surface) => retain_pending_buffer(pools, &surface.pending_buffer),
        Object::Subsurface { cached, .. } => {
            retain_pending_buffer(pools, &cached.pending_buffer);
        }
        _ => {}
    }
}

fn object_retains_shm(object: &Object) -> bool {
    match object {
        Object::Pool(_) | Object::Buffer(_) => true,
        Object::Surface(surface) => {
            matches!(&surface.pending_buffer, Some(PendingBuffer::Buffer { .. }))
        }
        Object::Subsurface { cached, .. } => {
            matches!(&cached.pending_buffer, Some(PendingBuffer::Buffer { .. }))
        }
        _ => false,
    }
}

fn shm_usage(pools: BTreeMap<usize, usize>) -> Result<ShmUsage, String> {
    let mut bytes = 0usize;
    for size in pools.values() {
        bytes = bytes
            .checked_add(*size)
            .ok_or_else(|| "retained wl_shm byte accounting overflow".to_string())?;
    }
    Ok(ShmUsage {
        pools: pools.len(),
        bytes,
    })
}

fn require_shm_usage(usage: ShmUsage) -> Result<(), String> {
    if usage.pools > MAX_CLIENT_SHM_POOLS {
        return Err(format!(
            "client retains {} wl_shm pools, exceeding {MAX_CLIENT_SHM_POOLS}",
            usage.pools
        ));
    }
    if usage.bytes > MAX_CLIENT_SHM_BYTES {
        return Err(format!(
            "client retains {} declared wl_shm bytes, exceeding {MAX_CLIENT_SHM_BYTES}",
            usage.bytes
        ));
    }
    Ok(())
}

fn require_surface_dimensions(
    width: usize,
    height: usize,
    output_width: usize,
    output_height: usize,
) -> Result<(), String> {
    let maximum_width = output_width.saturating_mul(MAX_SURFACE_OUTPUT_MULTIPLIER);
    let maximum_height = output_height.saturating_mul(MAX_SURFACE_OUTPUT_MULTIPLIER);
    if width > maximum_width || height > maximum_height {
        return Err(format!(
            "committed surface {}x{} exceeds the {}x scale-1 output bound {}x{}",
            width, height, MAX_SURFACE_OUTPUT_MULTIPLIER, maximum_width, maximum_height
        ));
    }
    Ok(())
}

/// Where one damage rectangle's bytes lie in a pool and in the packed
/// snapshot: `reads` reads of `bytes` each, stepping by a stride. A
/// rectangle whose rows are contiguous in both — full width, with the
/// stride a row — is a single read.
struct ReadSpan {
    source: usize,
    target: usize,
    bytes: usize,
    reads: usize,
    source_step: usize,
    target_step: usize,
}

impl ReadSpan {
    /// `None` for a rectangle outside the buffer or arithmetic that
    /// overflows.
    fn of(buffer: &Buffer, rect: &DamageRect) -> Option<ReadSpan> {
        let x0 = usize::try_from(rect.x0).ok()?;
        let y0 = usize::try_from(rect.y0).ok()?;
        let x1 = usize::try_from(rect.x1).ok()?;
        let y1 = usize::try_from(rect.y1).ok()?;
        if x1 > buffer.width || y1 > buffer.height {
            return None;
        }
        let row = buffer.width.checked_mul(SHM_BYTES_PER_PIXEL)?;
        let left = x0.checked_mul(SHM_BYTES_PER_PIXEL)?;
        let bytes = x1.checked_sub(x0)?.checked_mul(SHM_BYTES_PER_PIXEL)?;
        let rows = y1.checked_sub(y0)?;
        let source = buffer
            .offset
            .checked_add(y0.checked_mul(buffer.stride)?)?
            .checked_add(left)?;
        let target = y0.checked_mul(row)?.checked_add(left)?;
        if bytes == row && buffer.stride == row {
            return Some(ReadSpan {
                source,
                target,
                bytes: bytes.checked_mul(rows)?,
                reads: 1,
                source_step: 0,
                target_step: 0,
            });
        }
        Some(ReadSpan {
            source,
            target,
            bytes,
            reads: rows,
            source_step: buffer.stride,
            target_step: row,
        })
    }

    /// The pool offset and snapshot range of read `index`.
    fn read(&self, index: usize) -> Option<(u64, std::ops::Range<usize>)> {
        let source = self
            .source
            .checked_add(index.checked_mul(self.source_step)?)?;
        let target = self
            .target
            .checked_add(index.checked_mul(self.target_step)?)?;
        Some((
            u64::try_from(source).ok()?,
            target..target.checked_add(self.bytes)?,
        ))
    }
}

/// The single buffer-ingestion point, for the surfaces the scene shows.
/// A buffer of the surface's current geometry and format is read into
/// the bytes the scene already holds (`Runtime::refill_surface`); any
/// other is copied into storage of its own by `copy_new`, which the
/// cursor and role-less surfaces, held outside the scene, use alone.
/// Only the rectangles the commit damaged are read into a refilled
/// snapshot, which holds the frame they were drawn against; a commit
/// that named no damage is read whole.
pub(crate) fn copy_buffer(
    buffer: &Buffer,
    damage: &DamageRegion,
    runtime: &mut Runtime,
    key: SurfaceKey,
) -> Result<Contents, String> {
    let clipped = damage.clipped(buffer.width, buffer.height);
    // Rectangles that overlap would be read twice; past the buffer's
    // own area, one whole read costs less.
    let area = u64::try_from(buffer.width)
        .unwrap_or(u64::MAX)
        .saturating_mul(u64::try_from(buffer.height).unwrap_or(u64::MAX));
    let damaged = clipped
        .rects()
        .iter()
        .fold(0u64, |sum, rect| sum.saturating_add(rect.area()));
    // An expired fence left the surface showing a frame this damage was
    // not drawn against.
    let whole = runtime.take_read_whole(key);
    let region = if whole || damage.is_empty() || damaged >= area {
        DamageRegion::whole(buffer.width, buffer.height)
    } else {
        clipped
    };
    let read = runtime.refill_surface(key, buffer.width, buffer.height, buffer.format, |pixels| {
        read_buffer(buffer, pixels, &region)
    });
    if let Some(read) = read {
        read?;
        return Ok(Contents::Refilled(region));
    }
    copy_new(buffer).map(Contents::Copied)
}

pub(crate) fn copy_new(buffer: &Buffer) -> Result<Surface, String> {
    let total = buffer
        .width
        .checked_mul(SHM_BYTES_PER_PIXEL)
        .and_then(|row| row.checked_mul(buffer.height))
        .ok_or_else(|| "surface size overflow".to_string())?;
    let mut pixels = vec![0; total];
    let whole = DamageRegion::whole(buffer.width, buffer.height);
    read_buffer(buffer, &mut pixels, &whole)?;
    // Not the only place a snapshot is built — `selftest` builds a
    // one-pixel one — which is exactly why the constructor re-checks the
    // packing this read just produced rather than this site being
    // trusted to have got it right.
    Ok(Surface::shm(ShmSnapshot::new(
        buffer.width,
        buffer.height,
        pixels,
        buffer.format,
    )?))
}

/// `region`'s pixels of the buffer, into the same places in `pixels`,
/// which holds the buffer's rows tightly packed and which its callers
/// size to the buffer exactly. The compositor's one read of client
/// memory.
fn read_buffer(buffer: &Buffer, pixels: &mut [u8], region: &DamageRegion) -> Result<(), String> {
    for rect in region.rects() {
        let span = ReadSpan::of(buffer, rect)
            .ok_or_else(|| "wl_shm damage escapes its buffer".to_string())?;
        for index in 0..span.reads {
            let read = span
                .read(index)
                .and_then(|(source, target)| Some((source, pixels.get_mut(target)?)));
            let (source, destination) =
                read.ok_or_else(|| "wl_shm read escapes its surface".to_string())?;
            buffer
                .file
                .read_exact_at(destination, source)
                .map_err(|e| format!("read wl_shm at {source}: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn request(object: u32, opcode: u16, builder: wire::Builder) -> Result<wire::Message, String> {
    let mut encoded = builder.message(object, opcode)?;
    wire::take(&mut encoded)?.ok_or_else(|| "request builder emitted no message".to_string())
}

impl Client {
    #[cfg(test)]
    fn new(
        id: u64,
        stream: UnixStream,
        runtime: Arc<Mutex<Runtime>>,
        keymap: KeymapFile,
    ) -> Result<Client, String> {
        let deadline = WriteDeadline::for_access(ClientAccess::Public);
        Self::new_with_access(id, stream, runtime, keymap, ClientAccess::Public, deadline)
    }

    #[cfg(test)]
    fn new_portal(
        id: u64,
        stream: UnixStream,
        runtime: Arc<Mutex<Runtime>>,
        keymap: KeymapFile,
    ) -> Result<Client, String> {
        let deadline = WriteDeadline::for_access(ClientAccess::Portal);
        Self::new_with_access(id, stream, runtime, keymap, ClientAccess::Portal, deadline)
    }

    fn new_with_access(
        id: u64,
        stream: UnixStream,
        runtime: Arc<Mutex<Runtime>>,
        keymap: KeymapFile,
        access: ClientAccess,
        deadline: WriteDeadline,
    ) -> Result<Client, String> {
        let mut objects = BTreeMap::new();
        objects.insert(1, Object::Display);
        let writer = stream
            .try_clone()
            .map_err(|e| format!("clone Wayland client stream: {e}"))?;
        // Before registration: every later failure path unregisters, and
        // this one would not.
        let outbound = Outbound::new(writer, deadline)?;
        let resources = Arc::new(ClientResourceHighWater::default());
        resources.observe_objects(objects.len());
        {
            let target = (access == ClientAccess::Public)
                .then(|| crate::quit_target::Target::capture(&stream))
                .flatten();
            let mut runtime = runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?;
            runtime.register_client_resources(id, Arc::clone(&resources))?;
            if let Some(target) = target {
                runtime.set_quit_target(id, target);
            }
        }
        Ok(Client {
            id,
            access,
            stream,
            outbound: Arc::new(Mutex::new(outbound)),
            configurations: Arc::new(Mutex::new(BTreeMap::new())),
            keyboards: Arc::new(Mutex::new(BTreeMap::new())),
            pointers: Arc::new(Mutex::new(BTreeMap::new())),
            popups: Arc::new(Mutex::new(BTreeMap::new())),
            pointer_authority: Arc::new(Mutex::new(None)),
            keyboard_active: Arc::new(AtomicBool::new(false)),
            pointer_active: Arc::new(AtomicBool::new(false)),
            data_device_active: Arc::new(AtomicBool::new(false)),
            data_objects: Arc::new(DataObjectState::new(DataObjects::default())),
            foreign_imports: Arc::new(Mutex::new(BTreeMap::new())),
            portal_managers: Arc::new(Mutex::new(PortalManagerState::default())),
            pending_deletes: Arc::new(Mutex::new(BTreeMap::new())),
            objects,
            deferred_outbound: None,
            committed_callbacks: Vec::new(),
            commit_steps: Vec::new(),
            buffers: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(test)]
            test_fences: VecDeque::new(),
            subsurface_stacks: BTreeMap::new(),
            runtime,
            keymap,
            protocol_error_code: WL_DISPLAY_ERROR_IMPLEMENTATION,
            protocol_error_object: None,
            mapped_charges: BTreeMap::new(),
            mapped_total: BufferCharge::none(),
            resources,
        })
    }

    fn clear_surface_charge(&mut self, surface: u32) {
        if let Some(charge) = self.mapped_charges.remove(&surface) {
            self.mapped_total = self.mapped_total.saturating_sub(charge);
        }
    }

    fn retained_shm_usage_replacing(
        &self,
        replaced: Option<u32>,
        candidate: Option<&Object>,
    ) -> Result<ShmUsage, String> {
        let mut pools = BTreeMap::new();
        for (id, object) in &self.objects {
            if replaced == Some(*id) {
                continue;
            }
            retain_object_shm(&mut pools, object);
        }
        if let Some(candidate) = candidate {
            retain_object_shm(&mut pools, candidate);
        }
        shm_usage(pools)
    }

    fn pending_frame_callbacks(&self) -> Result<usize, String> {
        let mut callbacks = 0usize;
        for object in self.objects.values() {
            let retained = match object {
                Object::Surface(surface) => surface.frame_callbacks.len(),
                Object::Subsurface { cached, .. } => cached.frame_callbacks.len(),
                _ => 0,
            };
            callbacks = callbacks
                .checked_add(retained)
                .ok_or_else(|| "frame callback accounting overflow".to_string())?;
        }
        // Committed but held for their paint, or inside a held commit:
        // still this client's to bound.
        let held = {
            let runtime = self
                .runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?;
            runtime
                .paced_frame_callbacks(self.id)
                .saturating_add(runtime.held_frame_callbacks(self.id))
        };
        callbacks
            .checked_add(held)
            .ok_or_else(|| "frame callback accounting overflow".to_string())
    }

    fn cached_subsurface_commits(&self) -> usize {
        self.objects
            .values()
            .filter(|object| {
                matches!(
                    object,
                    Object::Subsurface {
                        cached: CachedSurfaceCommit {
                            committed: true,
                            ..
                        },
                        ..
                    }
                )
            })
            .count()
    }

    /// Unmap a surface whose role object went. A commit decided for that
    /// role applies nothing after this.
    fn unmap_surface(&mut self, surface: u32) -> Result<(), String> {
        let runtime = Arc::clone(&self.runtime);
        let mut runtime = runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?;
        runtime.retire_surface(SurfaceKey {
            client: self.id,
            object: surface,
        });
        self.unmap_surface_with_runtime(surface, &mut runtime)
    }

    fn unmap_surface_with_runtime(
        &mut self,
        surface: u32,
        runtime: &mut Runtime,
    ) -> Result<(), String> {
        self.clear_surface_charge(surface);
        let dropped = runtime.unmap(SurfaceKey {
            client: self.id,
            object: surface,
        })?;
        self.release_dropped(&dropped)?;
        Ok(())
    }

    fn remove_surface_with_runtime(
        &mut self,
        surface: u32,
        runtime: &mut Runtime,
    ) -> Result<(), String> {
        self.clear_surface_charge(surface);
        let dropped = runtime.remove(SurfaceKey {
            client: self.id,
            object: surface,
        })?;
        // Reached by a menu repainted after its window's role object went: the
        // popup object outlives that, so its placement goes back into the
        // scene and only this gives the bytes back.
        self.release_dropped(&dropped)?;
        Ok(())
    }

    /// Everything owed to the menus a take-down cascaded over: their bytes
    /// back, and their clients TOLD. One call rather than two beside each
    /// other at three sites, because they are one event seen twice — a
    /// take-down that refunded and forgot to dismiss is the shape of bug the
    /// refund itself was.
    ///
    /// The scene names them, since its cascade is what decides how far a
    /// take-down reaches; this side only has to agree with it.
    ///
    /// The client check is not ceremony, though nothing today can fail it:
    /// both halves are spelled by OBJECT id, and object ids are per
    /// connection, so a key from another client would refund — and send an
    /// event to — whichever object of this one happens to share its number.
    ///
    /// A take-down whose paint fails never reaches this, and does not have to:
    /// the error ends the connection, so the ledger it would correct is the
    /// departing `Client`'s own field and the events would go to a socket
    /// being shut down.
    fn release_dropped(&mut self, dropped: &[SurfaceKey]) -> Result<(), String> {
        for key in dropped {
            if key.client == self.id {
                self.clear_surface_charge(key.object);
            }
        }
        // BACKWARDS, which is the whole of the ordering requirement: the
        // protocol dismisses nested popups in the order it makes a client
        // destroy them, topmost first, and the cascade is breadth-first from
        // the surface that went — so a parent is always at a lower index than
        // its submenus and reversing puts every child ahead of its parent.
        //
        // The refund above is a SEPARATE loop that has already run to
        // completion, which is what stops a send failing part way down here
        // from costing a client bytes. Its own direction is immaterial.
        for key in dropped.iter().rev() {
            if key.client != self.id {
                continue;
            }
            self.dismiss_popup(key.object)?;
        }
        Ok(())
    }

    /// Whether a grab may hang off this surface: the chain walked up to a
    /// toplevel, or to the first thing that cannot hold one.
    ///
    /// Each step goes FORWARDS along the two edges the surface keeps, for
    /// `popup_dismissal_of`'s reason — asking the surface which role object
    /// is current answers with the current one, where a scan for whatever
    /// names it answers with whichever the map yields first.
    ///
    /// A popup that grabbed still fails the walk once it is DISMISSED or its
    /// own parent edge is broken, and both matter: a client may open a
    /// submenu under a menu whose window went, and neither the menu's grab
    /// nor its role object goes away when that happens.
    ///
    /// BOUNDED rather than trusted to end, for the reason the renderer's walk
    /// is: the edge rules should make a cycle impossible, but that is an
    /// argument across modules and what it protects here is a compositor that
    /// stops answering. Running out says `Gone`, which dismisses a menu that
    /// should not have existed.
    fn grab_parent(&self, surface: u32) -> GrabParent {
        let mut at = surface;
        for _ in 0..MAX_POPUP_CHAIN {
            let Some(Object::Surface(state)) = self.objects.get(&at) else {
                return GrabParent::Gone;
            };
            let Some(SurfaceRole::Xdg(role)) = state.role else {
                return GrabParent::Gone;
            };
            let Some(Object::XdgSurface {
                role_object: Some(role_object),
                ..
            }) = self.objects.get(&role)
            else {
                return GrabParent::Gone;
            };
            let popup = match role_object {
                RoleObject::Toplevel(_) => return GrabParent::Holdable,
                RoleObject::Popup(popup) => popup,
            };
            let Some(Object::XdgPopup {
                grabbed, parent, ..
            }) = self.objects.get(popup)
            else {
                return GrabParent::Gone;
            };
            if !*grabbed {
                return GrabParent::NotGrabbed;
            }
            if self.popup_dismissed(at) {
                return GrabParent::Gone;
            }
            let Some(next) = *parent else {
                return GrabParent::Gone;
            };
            at = next;
        }
        GrabParent::Gone
    }

    /// What dismissing a wl_surface's popup needs: the `xdg_popup` to tell,
    /// and the configure tracker that has to be reset. Both come off ONE walk
    /// because a dismissal needs both — telling a client its menu is gone
    /// while leaving the surface able to take a buffer is half a dismissal,
    /// and which half you get would depend on which helper a caller reached
    /// for.
    ///
    /// Walked FORWARDS along the two edges the surface already keeps, which is
    /// the pair `commit_surface` follows to reach the same object. Asking the
    /// surface which role object is current answers with the current one; a
    /// scan for any popup that happens to name the surface answers with
    /// whichever the object map yields first, and the two agree only while
    /// nothing has been replaced.
    fn popup_dismissal_of(&self, surface: u32) -> Option<(u32, Arc<Mutex<ConfigureTracker>>)> {
        let Some(Object::Surface(state)) = self.objects.get(&surface) else {
            return None;
        };
        let Some(SurfaceRole::Xdg(role)) = state.role else {
            return None;
        };
        match self.objects.get(&role) {
            Some(Object::XdgSurface {
                role_object: Some(RoleObject::Popup(popup)),
                configure,
                ..
            }) => Some((*popup, Arc::clone(configure))),
            _ => None,
        }
    }

    /// Take one popup down as the PROTOCOL means it: the surface unmapped and
    /// the client told, which xdg-shell describes as one act rather than two.
    ///
    /// The reset goes first. If the send then fails the connection is ending
    /// anyway, and a surface left unmapped-and-untold is the safe half to be
    /// holding; the reverse would leave a client told its menu was dismissed
    /// by a compositor still willing to show it.
    ///
    /// The RESET can fail too — a poisoned lock, or a tracker at its retired
    /// ceiling — and then this popup gets neither half and the cascade above
    /// stops, leaving the ancestors behind it in the walk untold as well.
    /// That is not an argument for the other order, which fails the same way
    /// with the halves swapped; it is why neither order makes the pair
    /// atomic, and both failures end the connection.
    fn dismiss_popup(&mut self, surface: u32) -> Result<(), String> {
        let Some((popup, configure)) = self.popup_dismissal_of(surface) else {
            return Ok(());
        };
        configure
            .lock()
            .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
            .unmap()?;
        // Marked before the send, which is the reset's ordering and for the
        // reset's reason: a failed send ends the connection, and a popup
        // recorded as dismissed but untold is the safe half to be holding.
        if let Some(registration) = self
            .popups
            .lock()
            .map_err(|_| "popup registration lock poisoned".to_string())?
            .get_mut(&surface)
        {
            registration.dismissed = true;
        }
        self.send(popup, XDG_POPUP_POPUP_DONE, wire::Builder::new())
    }

    /// Whether td has told the popup on this surface that it is over. A
    /// surface with no popup on it answers false: nothing was told anything.
    ///
    /// A POISONED lock answers true, which is the safe direction rather than
    /// the convenient one. The only caller refuses a nested grab under a
    /// dismissed parent, and the read this replaced could not fail at all — so
    /// answering "not dismissed" on a lock nobody can trust would accept a
    /// grab the protocol says to turn away.
    fn popup_dismissed(&self, surface: u32) -> bool {
        self.popups.lock().map_or(true, |popups| {
            popups.get(&surface).is_some_and(|entry| entry.dismissed)
        })
    }

    /// Invite a dismissed popup back. Silent for a surface with no popup, as
    /// the write it replaces was.
    fn undismiss_popup(&mut self, surface: u32) -> Result<(), String> {
        if let Some(registration) = self
            .popups
            .lock()
            .map_err(|_| "popup registration lock poisoned".to_string())?
            .get_mut(&surface)
        {
            registration.dismissed = false;
        }
        Ok(())
    }

    fn send(&mut self, object: u32, opcode: u16, builder: wire::Builder) -> Result<(), String> {
        let message = builder.message(object, opcode)?;
        if let Some(deferred) = self.deferred_outbound.as_mut() {
            let buffer_release = opcode == WL_BUFFER_RELEASE
                && matches!(
                    self.objects.get(&object),
                    Some(Object::Buffer(_) | Object::Dmabuf(_))
                );
            let next_events = deferred
                .messages
                .len()
                .checked_add(1)
                .ok_or_else(|| "deferred Wayland event accounting overflow".to_string())?;
            let next_bytes = deferred
                .bytes
                .checked_add(message.len())
                .ok_or_else(|| "deferred Wayland byte accounting overflow".to_string())?;
            let next_releases = deferred
                .buffer_releases
                .checked_add(usize::from(buffer_release))
                .ok_or_else(|| "deferred buffer release accounting overflow".to_string())?;
            if next_events > MAX_DEFERRED_EVENTS
                || next_bytes > MAX_DEFERRED_EVENT_BYTES
                || next_releases > MAX_DEFERRED_BUFFER_RELEASES
            {
                return Err(format!(
                    "compound commit exceeds deferred event bounds: events={next_events} bytes={next_bytes} releases={next_releases}"
                ));
            }
            deferred.messages.push(message);
            deferred.bytes = next_bytes;
            deferred.buffer_releases = next_releases;
            self.resources.observe_deferred(next_events, next_bytes);
            return Ok(());
        }
        self.outbound
            .lock()
            .map_err(|_| "Wayland outbound lock poisoned".to_string())?
            .send(&message)
    }

    fn begin_deferred_outbound(&mut self) -> Result<(), String> {
        if self.deferred_outbound.is_some() {
            return Err("nested deferred Wayland output".to_string());
        }
        self.deferred_outbound = Some(DeferredOutbound::default());
        Ok(())
    }

    /// Hand the transaction's frame callbacks to the runtime, which holds
    /// those whose paint is not yet on glass for this client's configure
    /// worker, and send the rest. The epoch is read after the transaction's
    /// lock is released, so a paint queued in between can only lengthen the
    /// wait, never shorten it.
    fn release_committed_callbacks(&mut self) -> Result<(), String> {
        if self.committed_callbacks.is_empty() {
            return Ok(());
        }
        let callbacks = std::mem::take(&mut self.committed_callbacks);
        let shown = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .pace_frame_callbacks(self.id, callbacks, Instant::now());
        for callback in shown {
            send_frame_done(&self.outbound, &self.pending_deletes, callback)?;
        }
        Ok(())
    }

    fn discard_deferred_outbound(&mut self) {
        self.deferred_outbound = None;
    }

    fn flush_deferred_outbound(&mut self) -> Result<(), String> {
        let messages = self
            .deferred_outbound
            .take()
            .ok_or_else(|| "deferred Wayland output was not started".to_string())?;
        let mut outbound = self
            .outbound
            .lock()
            .map_err(|_| "Wayland outbound lock poisoned".to_string())?;
        for message in messages.messages {
            outbound.send(&message)?;
        }
        Ok(())
    }

    fn send_initial_configure(
        &mut self,
        registration: &ConfigureRegistration,
    ) -> Result<(), String> {
        let configure = registration
            .tracker
            .lock()
            .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
            .initial(next_serial())?;
        let states = configure_state_bytes(configure.state);
        let mut toplevel = wire::Builder::new();
        toplevel.i32(configure.state.width);
        toplevel.i32(configure.state.height);
        toplevel.array(&states)?;
        self.send(registration.toplevel, 0, toplevel)?;
        let mut surface = wire::Builder::new();
        surface.u32(configure.serial);
        self.send(registration.xdg_surface, XDG_SURFACE_CONFIGURE, surface)
    }

    fn send_popup_configure(
        &mut self,
        xdg_surface: u32,
        popup: u32,
        placement: Option<PositionerRect>,
        tracker: &Arc<Mutex<ConfigureTracker>>,
    ) -> Result<(), String> {
        let configure = tracker
            .lock()
            .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
            .initial(next_serial())?;
        if let Some(rect) = placement {
            let mut placed = wire::Builder::new();
            placed.i32(rect.x);
            placed.i32(rect.y);
            placed.i32(rect.width);
            placed.i32(rect.height);
            self.send(popup, XDG_POPUP_CONFIGURE, placed)?;
        }
        let mut surface = wire::Builder::new();
        surface.u32(configure.serial);
        self.send(xdg_surface, XDG_SURFACE_CONFIGURE, surface)
    }

    fn create_keyboard(&mut self, id: u32, version: u32) -> Result<(), String> {
        self.insert(id, Object::Keyboard { version })?;
        let mut keyboards = self
            .keyboards
            .lock()
            .map_err(|_| "keyboard registration lock poisoned".to_string())?;
        self.keyboard_active.store(true, Ordering::Release);
        let snapshot = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .keyboard_snapshot();
        // This guard orders initial state against worker events for this object.
        if keyboards
            .insert(
                id,
                KeyboardRegistration {
                    after_revision: snapshot.revision,
                },
            )
            .is_some()
        {
            return Err(format!("keyboard object {id} was already registered"));
        }
        send_keyboard_initial(
            &self.outbound,
            id,
            version,
            self.id,
            &snapshot,
            &self.keymap.file,
            self.keymap.size,
        )
    }

    fn remove_keyboard(&mut self, id: u32) -> Result<(), String> {
        let mut keyboards = self
            .keyboards
            .lock()
            .map_err(|_| "keyboard registration lock poisoned".to_string())?;
        keyboards.remove(&id);
        if keyboards.is_empty() {
            self.keyboard_active.store(false, Ordering::Release);
        }
        drop(keyboards);
        self.remove_object(id)
    }

    fn create_pointer(&mut self, id: u32, version: u32) -> Result<(), String> {
        self.insert(id, Object::Pointer { version })?;
        let mut pointers = self
            .pointers
            .lock()
            .map_err(|_| "pointer registration lock poisoned".to_string())?;
        self.pointer_active.store(true, Ordering::Release);
        let snapshot = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .pointer_snapshot();
        let target = snapshot
            .focus
            .filter(|target| target.surface.client == self.id);
        let mut authority = self
            .pointer_authority
            .lock()
            .map_err(|_| "pointer authority lock poisoned".to_string())?;
        let serial = target.map(|target| {
            authority
                .filter(|candidate| candidate.surface == target.surface.object)
                .map_or_else(next_serial, |candidate| candidate.serial)
        });
        let registration = PointerRegistration {
            after_revision: snapshot.revision,
            version,
        };
        send_pointer_initial(&self.outbound, id, version, self.id, snapshot, serial)?;
        if let (Some(target), Some(serial)) = (target, serial) {
            *authority = Some(PointerEnterAuthority {
                serial,
                surface: target.surface.object,
                after_revision: snapshot.revision,
            });
        }
        if pointers.insert(id, registration).is_some() {
            return Err(format!("pointer object {id} was already registered"));
        }
        Ok(())
    }

    fn remove_pointer(&mut self, id: u32) -> Result<(), String> {
        let mut pointers = self
            .pointers
            .lock()
            .map_err(|_| "pointer registration lock poisoned".to_string())?;
        pointers.remove(&id);
        if pointers.is_empty() {
            self.pointer_active.store(false, Ordering::Release);
        }
        drop(pointers);
        self.remove_object(id)
    }

    fn create_data_source(&mut self, id: u32, version: u32) -> Result<(), String> {
        let identity = DataSourceIdentity {
            client: self.id,
            object: id,
            generation: NEXT_DATA_SOURCE.fetch_add(1, Ordering::Relaxed),
        };
        self.insert(
            id,
            Object::DataSource {
                version,
                identity,
                mime_types: Arc::new(Vec::new()),
                actions_set: false,
                used: DataSourceUse::Fresh,
            },
        )?;
        let replaced = self
            .data_objects
            .lock()
            .map_err(|_| "data-object registration lock poisoned".to_string())?
            .sources
            .insert(id, identity.generation);
        if replaced.is_some() {
            return Err(format!("data source object {id} was already registered"));
        }
        Ok(())
    }

    fn retained_data_mime_bytes(&self) -> usize {
        self.objects
            .values()
            .filter_map(|object| match object {
                Object::DataSource { mime_types, .. } => {
                    Some(mime_types.iter().fold(0usize, |total, mime_type| {
                        total.saturating_add(mime_type.len())
                    }))
                }
                _ => None,
            })
            .fold(0usize, usize::saturating_add)
    }

    fn offer_data_source(&mut self, id: u32, mime_type: String) -> Result<(), String> {
        if mime_type.is_empty() || mime_type.contains('\0') {
            return Err(format!(
                "wl_data_source {id} offered an invalid empty MIME type"
            ));
        }
        if mime_type.len() > MAX_MIME_TYPE_BYTES {
            return Err(format!(
                "wl_data_source {id} MIME type needs {} bytes, exceeding {MAX_MIME_TYPE_BYTES}",
                mime_type.len()
            ));
        }
        let Some(Object::DataSource {
            mime_types, used, ..
        }) = self.objects.get(&id)
        else {
            return Err(format!("request for non-data-source object {id}"));
        };
        if *used != DataSourceUse::Fresh {
            // Core permits offer more than once and assigns no used-source
            // error to it. This selection-only implementation snapshots MIME
            // types at set_selection, so a legal late offer is ignored.
            return Ok(());
        }
        if mime_types.iter().any(|offered| offered == &mime_type) {
            return Ok(());
        }
        if mime_types.len() >= MAX_DATA_SOURCE_MIME_TYPES {
            return Err(format!(
                "wl_data_source {id} exceeded {MAX_DATA_SOURCE_MIME_TYPES} MIME types"
            ));
        }
        if self
            .retained_data_mime_bytes()
            .saturating_add(mime_type.len())
            > MAX_DATA_SOURCE_MIME_BYTES
        {
            return Err(format!(
                "client data-source MIME types exceed {MAX_DATA_SOURCE_MIME_BYTES} bytes"
            ));
        }
        let Some(Object::DataSource { mime_types, .. }) = self.objects.get_mut(&id) else {
            return Err(format!("data source object {id} disappeared"));
        };
        Arc::make_mut(mime_types).push(mime_type);
        Ok(())
    }

    fn set_data_source_actions(&mut self, id: u32, actions: u32) -> Result<(), String> {
        if actions & !DND_ACTION_MASK != 0 {
            return self.fail_protocol_on(
                id,
                WL_DATA_SOURCE_ERROR_INVALID_ACTION_MASK,
                &format!("wl_data_source {id} used invalid action mask {actions:#x}"),
            );
        }
        let Some(Object::DataSource {
            actions_set, used, ..
        }) = self.objects.get_mut(&id)
        else {
            return Err(format!("request for non-data-source object {id}"));
        };
        if *actions_set || *used != DataSourceUse::Fresh {
            return self.fail_protocol_on(
                id,
                WL_DATA_SOURCE_ERROR_INVALID_SOURCE,
                &format!("wl_data_source {id} cannot set drag actions now"),
            );
        }
        *actions_set = true;
        Ok(())
    }

    fn destroy_data_source(&mut self, id: u32, source: DataSourceIdentity) -> Result<(), String> {
        let update = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .clear_selection(source, Some(self.id))?;
        if let Some(update) = update {
            send_data_selection(&self.data_objects, &self.outbound, &update, None)?;
        }
        let removed = self
            .data_objects
            .lock()
            .map_err(|_| "data-object registration lock poisoned".to_string())?
            .sources
            .remove(&id);
        if removed != Some(source.generation) {
            return Err(format!("data source object {id} lost its registration"));
        }
        self.remove_object(id)
    }

    fn create_data_device(&mut self, id: u32, seat: u32, version: u32) -> Result<(), String> {
        if !matches!(self.objects.get(&seat), Some(Object::Seat { .. })) {
            return Err(format!(
                "wl_data_device_manager references non-seat object {seat}"
            ));
        }
        self.insert(id, Object::DataDevice { version })?;
        // The seat worker takes this gate before touching data-object state.
        // Wait for a stalled local delivery BEFORE taking the global runtime
        // lock; once admitted, runtime + data can close the registration/focus
        // race without letting that stalled peer freeze any other client.
        let _delivery = self
            .data_objects
            .lock_delivery()
            .map_err(|_| "data delivery lock poisoned".to_string())?;
        let (focused, revision, selection) = {
            let runtime = self
                .runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?;
            let snapshot = runtime.selection_for_client(self.id);
            let mut data = self
                .data_objects
                .lock()
                .map_err(|_| "data-object registration lock poisoned".to_string())?;
            let after_revision = if snapshot.0 {
                snapshot.1.saturating_sub(1)
            } else {
                snapshot.1
            };
            if data
                .devices
                .insert(
                    id,
                    DataDeviceRegistration {
                        version,
                        after_revision,
                        active_offer: None,
                    },
                )
                .is_some()
            {
                return Err(format!("data device object {id} was already registered"));
            }
            self.data_device_active.store(true, Ordering::Release);
            drop(data);
            drop(runtime);
            snapshot
        };
        if focused {
            send_data_selection(
                &self.data_objects,
                &self.outbound,
                &SelectionUpdate {
                    revision,
                    source: selection,
                },
                Some(id),
            )?;
        }
        Ok(())
    }

    fn remove_data_device(&mut self, id: u32) -> Result<(), String> {
        let mut data = self
            .data_objects
            .lock()
            .map_err(|_| "data-object registration lock poisoned".to_string())?;
        let registration = data
            .devices
            .remove(&id)
            .ok_or_else(|| format!("data device object {id} lost its registration"))?;
        if let Some(offer) = registration.active_offer {
            if let Some(offer) = data.offers.get_mut(&offer) {
                offer.valid = false;
            }
        }
        if data.devices.is_empty() {
            self.data_device_active.store(false, Ordering::Release);
        }
        drop(data);
        self.remove_object(id)
    }

    fn set_data_device_selection(&mut self, source: u32) -> Result<(), String> {
        let selection = if source == 0 {
            None
        } else {
            let Some(Object::DataSource {
                identity,
                mime_types,
                actions_set,
                used,
                ..
            }) = self.objects.get(&source)
            else {
                return Err(format!("selection references non-data-source {source}"));
            };
            // GTK 3 sets a source again after offering it SAVE_TARGETS. Core
            // says reuse MAY raise used_source; a source already given as a
            // selection is still the selection, or was sent or queued
            // `cancelled` when it was replaced, cleared or refused, so the
            // repeat changes nothing.
            if *used == DataSourceUse::Selection {
                return Ok(());
            }
            if *used != DataSourceUse::Fresh {
                return self.fail_protocol(
                    WL_DATA_DEVICE_ERROR_USED_SOURCE,
                    &format!("wl_data_source {source} was already used"),
                );
            }
            if *actions_set {
                return self.fail_protocol_on(
                    source,
                    WL_DATA_SOURCE_ERROR_INVALID_SOURCE,
                    &format!("drag source {source} cannot become a selection source"),
                );
            }
            Some(SelectionSource {
                identity: *identity,
                mime_types: Arc::clone(mime_types),
            })
        };
        if source != 0 {
            let Some(Object::DataSource { used, .. }) = self.objects.get_mut(&source) else {
                return Err(format!("data source object {source} disappeared"));
            };
            *used = DataSourceUse::Selection;
        }
        let ignored_source = selection.as_ref().map(|selection| selection.identity);
        let change = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .set_selection(self.id, selection)?;
        let Some(change) = change else {
            if let Some(source) = ignored_source {
                send_data_source_cancelled(&self.data_objects, &self.outbound, source)?;
            }
            return Ok(());
        };
        if let Some(source) = change.local_cancel {
            send_data_source_cancelled(&self.data_objects, &self.outbound, source)?;
        }
        send_data_selection(&self.data_objects, &self.outbound, &change.update, None)
    }

    fn start_cancelled_drag(&mut self, source: u32, origin: u32, icon: u32) -> Result<(), String> {
        if !matches!(self.objects.get(&origin), Some(Object::Surface(_))) {
            return Err(format!("drag origin {origin} is no wl_surface"));
        }
        if icon != 0 {
            let Some(Object::Surface(state)) = self.objects.get(&icon) else {
                return Err(format!("drag icon {icon} is no wl_surface"));
            };
            if state.role.is_some() {
                return self.fail_protocol(
                    WL_DATA_DEVICE_ERROR_ROLE,
                    &format!("drag icon surface {icon} already has a role"),
                );
            }
        }
        if source == 0 {
            return Ok(());
        }
        let Some(Object::DataSource {
            version,
            actions_set,
            used,
            ..
        }) = self.objects.get(&source)
        else {
            return Err(format!("drag references non-data-source {source}"));
        };
        if *used != DataSourceUse::Fresh {
            return self.fail_protocol(
                WL_DATA_DEVICE_ERROR_USED_SOURCE,
                &format!("wl_data_source {source} was already used"),
            );
        }
        if *version >= 3 && !*actions_set {
            return self.fail_protocol_on(
                source,
                WL_DATA_SOURCE_ERROR_INVALID_SOURCE,
                &format!("wl_data_source {source} started a version-3 drag without actions"),
            );
        }
        let version = *version;
        let Some(Object::DataSource { used, .. }) = self.objects.get_mut(&source) else {
            return Err(format!("data source object {source} disappeared"));
        };
        *used = DataSourceUse::Drag;
        // Drag-and-drop is deliberately not part of this increment. Version 3
        // has a general cancellation event; versions 1 and 2 permit it only
        // when a source is replaced, so their consumed request ends quietly.
        if version >= 3 {
            self.send(source, WL_DATA_SOURCE_CANCELLED, wire::Builder::new())
        } else {
            Ok(())
        }
    }

    fn dispatch_data_offer(
        &mut self,
        message: &wire::Message,
        fds: &mut VecDeque<RawFd>,
    ) -> Result<(), String> {
        let offer = self
            .data_objects
            .lock()
            .map_err(|_| "data-object registration lock poisoned".to_string())?
            .offers
            .get(&message.object)
            .cloned()
            .ok_or_else(|| format!("request for unknown data offer {}", message.object))?;
        let mut args = wire::Cursor::new(&message.payload);
        match message.opcode {
            0 => {
                args.u32()?;
                let accepted = args.optional_string()?;
                args.finish()?;
                if !offer.valid {
                    return Ok(());
                }
                if accepted
                    .as_ref()
                    .is_some_and(|mime_type| !offer.mime_types.contains(mime_type))
                {
                    return self.fail_protocol(
                        WL_DATA_OFFER_ERROR_INVALID_OFFER,
                        &format!(
                            "wl_data_offer {} accepted an unoffered MIME type",
                            message.object
                        ),
                    );
                }
                Ok(())
            }
            1 => {
                let mime_type = args.string()?;
                args.finish()?;
                let fd = fds.pop_front().ok_or_else(|| {
                    format!(
                        "wl_data_offer {} receive lacked a descriptor",
                        message.object
                    )
                })?;
                let file = TransferEndpoint::adopt(fd)?;
                if !offer.valid {
                    return Ok(());
                }
                if !offer.mime_types.contains(&mime_type) {
                    return self.fail_protocol(
                        WL_DATA_OFFER_ERROR_INVALID_OFFER,
                        &format!("wl_data_offer {} lacks {mime_type}", message.object),
                    );
                }
                self.runtime
                    .lock()
                    .map_err(|_| "runtime lock poisoned".to_string())?
                    .send_selection_data(self.id, offer.source, mime_type, file)?;
                Ok(())
            }
            2 => {
                args.finish()?;
                let mut data = self
                    .data_objects
                    .lock()
                    .map_err(|_| "data-object registration lock poisoned".to_string())?;
                if data.offers.remove(&message.object).is_none() {
                    return Err(format!("data offer {} disappeared", message.object));
                }
                for registration in data.devices.values_mut() {
                    if registration.active_offer == Some(message.object) {
                        registration.active_offer = None;
                    }
                }
                Ok(())
            }
            3 if offer.version >= 3 => {
                args.finish()?;
                self.fail_protocol(
                    WL_DATA_OFFER_ERROR_INVALID_FINISH,
                    &format!(
                        "selection offer {} cannot be finished as a drag",
                        message.object
                    ),
                )
            }
            4 if offer.version >= 3 => {
                args.u32()?;
                args.u32()?;
                args.finish()?;
                self.fail_protocol(
                    WL_DATA_OFFER_ERROR_INVALID_OFFER,
                    &format!("selection offer {} has no drag actions", message.object),
                )
            }
            _ => Err(format!(
                "unsupported wl_data_offer request {}",
                message.opcode
            )),
        }
    }

    fn disconnected(&self) -> Result<bool, String> {
        self.outbound
            .lock()
            .map(|outbound| outbound.disconnected)
            .map_err(|_| "Wayland outbound lock poisoned".to_string())
    }

    fn unregister_surface(&mut self, surface: u32) -> Result<(), String> {
        self.configurations
            .lock()
            .map_err(|_| "configure registration lock poisoned".to_string())?
            .remove(&SurfaceKey {
                client: self.id,
                object: surface,
            });
        Ok(())
    }

    fn delete_id(&mut self, id: u32) -> Result<(), String> {
        let mut event = wire::Builder::new();
        event.u32(id);
        self.send(1, 1, event)
    }

    /// Hold `id` out of reuse until whichever thread sends its delete_id.
    fn reserve_delete(&self, id: u32) -> Result<(), String> {
        let mut pending = self
            .pending_deletes
            .lock()
            .map_err(|_| "pending object deletion lock poisoned".to_string())?;
        if pending.contains_key(&id) {
            return Err(format!("object {id} already has a pending deletion"));
        }
        pending.insert(id, Arc::new(Mutex::new(())));
        Ok(())
    }

    fn remove_surface_object(&mut self, id: u32) -> Result<(), String> {
        if id <= 1 {
            return Err(format!("refusing to delete reserved object {id}"));
        }
        if self.objects.remove(&id).is_none() {
            return Err(format!("object {id} does not exist"));
        }
        self.reserve_delete(id)?;
        let queued = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .queue_keyboard_delete(self.id, id)?;
        if queued {
            Ok(())
        } else {
            send_reserved_delete_id(&self.outbound, &self.pending_deletes, id)
        }
    }

    fn protocol_error(&mut self, object: u32, code: u32, error: &str) {
        let mut event = wire::Builder::new();
        event.u32(object);
        event.u32(code);
        if event.string(error).is_ok() {
            let _ = self.send(1, 0, event);
        }
    }

    /// Give up the seat's grab without taking anything off the screen. The
    /// pixels are `unmap_popup`'s; this is the record that outlives them.
    fn release_popup_grab(&mut self, surface: u32) -> Result<(), String> {
        self.runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .release_grab(SurfaceKey {
                client: self.id,
                object: surface,
            })
    }

    /// Take a popup off the screen. Named by its wl_surface, which is what the
    /// scene knows it by.
    /// Clears the surface's bytes as `unmap_surface` does. A popup's pixels
    /// are the client's ceiling like any other, and a menu that gave them back
    /// to the scene and not to the accounting would have a client opening and
    /// dismissing menus disconnected for buffers td is not holding.
    fn unmap_popup(&mut self, surface: u32) -> Result<(), String> {
        let runtime = Arc::clone(&self.runtime);
        let mut runtime = runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?;
        // Reached when the popup object goes or td takes the menu down
        // outside a commit: a commit decided before applies nothing to it.
        runtime.retire_surface(SurfaceKey {
            client: self.id,
            object: surface,
        });
        self.unmap_popup_with_runtime(surface, &mut runtime)
    }

    fn unmap_popup_with_runtime(
        &mut self,
        surface: u32,
        runtime: &mut Runtime,
    ) -> Result<(), String> {
        self.clear_surface_charge(surface);
        let dropped = runtime.unmap_popup(SurfaceKey {
            client: self.id,
            object: surface,
        })?;
        self.release_dropped(&dropped)?;
        Ok(())
    }

    /// Break the parent edge of every popup that named this wl_surface. Only
    /// the surfaces that named it: a submenu's own edge points at the ORPHAN,
    /// which still exists, so it keeps that edge and never resolves to a rect
    /// — the walk ends at a surface no layout has. Its pixels are not left
    /// charged: this edits the object map alone, and the `remove_surface` that
    /// follows cascades in the scene and refunds what it drops.
    fn orphan_popups_of(&mut self, surface: u32) {
        for object in self.objects.values_mut() {
            if let Object::XdgPopup { parent, .. } = object {
                if *parent == Some(surface) {
                    *parent = None;
                }
            }
        }
    }

    fn fail_protocol(&mut self, code: u32, error: &str) -> Result<(), String> {
        self.protocol_error_code = code;
        Err(error.into())
    }

    /// `fail_protocol` for a code that belongs to an interface OTHER than the
    /// one whose request raised it — every `zxdg_toplevel_decoration_v1` error
    /// is one, since two of the three are raised from the manager's request and
    /// the third from the toplevel's destroy.
    fn fail_protocol_on(&mut self, object: u32, code: u32, error: &str) -> Result<(), String> {
        self.protocol_error_object = Some(object);
        self.fail_protocol(code, error)
    }

    /// td's whole answer on this interface. Sent on creation and again for
    /// every `set_mode`/`unset_mode`, because the protocol makes `configure`
    /// the ONLY way a client learns the mode: one that asked for `client_side`
    /// and heard nothing back would keep drawing its own titlebar.
    fn send_decoration_configure(&mut self, decoration: u32) -> Result<(), String> {
        let mut event = wire::Builder::new();
        event.u32(DECORATION_MODE_SERVER_SIDE);
        self.send(decoration, DECORATION_CONFIGURE, event)
    }

    /// Answer a `set_mode`/`unset_mode` completely.
    ///
    /// The mode event alone is half of what the protocol asks for: a client
    /// applies it on the `xdg_surface.configure` that follows and acknowledges
    /// THAT serial, so a compositor that sent only the first leaves a mapped
    /// window waiting and still drawing its own titlebar. The layout has not
    /// moved, so the configure has to be asked for rather than arising — and it
    /// is asked for through the ordinary path, which is what keeps the serial
    /// the one the tracker is accounting for.
    fn answer_decoration_mode(&mut self, decoration: u32, toplevel: u32) -> Result<(), String> {
        self.send_decoration_configure(decoration)?;
        self.reconfigure_toplevel(toplevel)
    }

    /// Owe a toplevel one `xdg_surface.configure` although its layout may
    /// not have moved, sent through the ordinary path so its serial is the
    /// one the tracker accounts for. A request the protocol answers with a
    /// configure, honoured or declined, is answered here.
    fn reconfigure_toplevel(&mut self, toplevel: u32) -> Result<(), String> {
        let Some(Object::XdgToplevel { xdg_surface, .. }) = self.objects.get(&toplevel) else {
            return Ok(());
        };
        let Some(Object::XdgSurface { configure, .. }) = self.objects.get(xdg_surface) else {
            return Ok(());
        };
        configure
            .lock()
            .map_err(poisoned("XDG configure tracker lock poisoned"))?
            .reconfigure();
        self.runtime
            .lock()
            .map_err(poisoned("runtime lock poisoned"))?
            .wake_layout(self.id);
        Ok(())
    }

    /// Give the toplevel its decoration slot back, so a client may destroy a
    /// decoration and make another. Tolerates a toplevel that is already gone:
    /// the only way to reach that is a client whose toplevel died first, which
    /// is `orphaned` and has already been raised against it.
    fn forget_decoration(&mut self, toplevel: u32) -> Result<(), String> {
        if let Some(Object::XdgToplevel { decoration, .. }) = self.objects.get_mut(&toplevel) {
            *decoration = None;
        }
        Ok(())
    }

    /// The wl_surface behind a toplevel's xdg_surface, keyed for the runtime.
    fn toplevel_key(&self, toplevel: u32, xdg_surface: u32) -> Result<SurfaceKey, String> {
        let Some(Object::XdgSurface { surface, .. }) = self.objects.get(&xdg_surface) else {
            return Err(format!(
                "xdg_toplevel {toplevel} lost xdg_surface {xdg_surface}"
            ));
        };
        Ok(SurfaceKey {
            client: self.id,
            object: *surface,
        })
    }

    /// `zxdg_decoration_manager_v1.get_toplevel_decoration`.
    ///
    /// The two refusals are both the protocol's, and both are raised before the
    /// object is created so a client that got it wrong is not left holding an
    /// id the compositor never made.
    fn create_toplevel_decoration(&mut self, id: u32, toplevel: u32) -> Result<(), String> {
        let Some(Object::XdgToplevel {
            xdg_surface,
            decoration,
        }) = self.objects.get(&toplevel)
        else {
            return Err(format!(
                "zxdg_decoration_manager_v1 references non-toplevel {toplevel}"
            ));
        };
        // Both are `Copy`, so the toplevel is read without cloning the variant
        // — which for a client naming a `wl_surface` here would have copied its
        // whole pending state to reach a type check.
        let (xdg_surface, decoration) = (*xdg_surface, *decoration);
        if let Some(existing) = decoration {
            return self.fail_protocol_on(
                id,
                DECORATION_ERROR_ALREADY_CONSTRUCTED,
                &format!("xdg_toplevel {toplevel} already has decoration {existing}"),
            );
        }
        if self.toplevel_has_buffer(xdg_surface)? {
            return self.fail_protocol_on(
                id,
                DECORATION_ERROR_UNCONFIGURED_BUFFER,
                &format!(
                    "xdg_toplevel {toplevel} had a buffer before its decoration was configured"
                ),
            );
        }
        self.insert(id, Object::ToplevelDecoration { toplevel })?;
        let Some(Object::XdgToplevel { decoration, .. }) = self.objects.get_mut(&toplevel) else {
            return Err(format!(
                "xdg_toplevel {toplevel} vanished while its decoration was made"
            ));
        };
        *decoration = Some(id);
        // Answered COMPLETELY, the same way a later `set_mode` is. Usually the
        // mapping commit's initial configure would follow this anyway, but a
        // client may commit empty, acknowledge that configure and only then ask
        // — legal, since it has attached no buffer — and its first frame would
        // then be drawn with decorations it never got an ack-able serial for.
        self.answer_decoration_mode(id, toplevel)
    }

    /// Whether the toplevel's `wl_surface` already has pixels, in either of the
    /// two senses the protocol means: a buffer ATTACHED and not yet committed,
    /// which lives in this client's own pending state, and one COMMITTED, which
    /// left here and is the scene's. Asking only the first would miss the
    /// ordinary case — a client that mapped its window and asked for
    /// decorations afterwards.
    fn toplevel_has_buffer(&self, xdg_surface: u32) -> Result<bool, String> {
        let Some(Object::XdgSurface { surface, .. }) = self.objects.get(&xdg_surface) else {
            return Err(format!(
                "xdg_toplevel lost xdg_surface {xdg_surface} before its decoration"
            ));
        };
        let surface = *surface;
        if let Some(Object::Surface(state)) = self.objects.get(&surface) {
            if state
                .pending_buffer
                .as_ref()
                .is_some_and(PendingBuffer::attaches)
            {
                return Ok(true);
            }
        }
        Ok(self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .is_mapped(SurfaceKey {
                client: self.id,
                object: surface,
            }))
    }

    fn remove_object(&mut self, id: u32) -> Result<(), String> {
        if id <= 1 {
            return Err(format!("refusing to delete reserved object {id}"));
        }
        let removed = self
            .objects
            .remove(&id)
            .ok_or_else(|| format!("object {id} does not exist"))?;
        // Before the id is retired: see `give_back_from_worker`.
        if matches!(removed, Object::Buffer(_) | Object::Dmabuf(_)) {
            self.buffers
                .lock()
                .map_err(poisoned("buffer registration lock poisoned"))?
                .remove(&id);
        }
        self.delete_id(id)
    }

    fn is_toplevel_surface(&self, surface: u32) -> bool {
        let Some(Object::Surface(SurfaceState {
            role: Some(SurfaceRole::Xdg(xdg_surface)),
            ..
        })) = self.objects.get(&surface)
        else {
            return false;
        };
        matches!(
            self.objects.get(xdg_surface),
            Some(Object::XdgSurface {
                role_object: Some(RoleObject::Toplevel(_)),
                ..
            })
        )
    }

    fn create_foreign_export(
        &mut self,
        exporter: u32,
        object: u32,
        surface: u32,
    ) -> Result<(), String> {
        if !self.is_toplevel_surface(surface) {
            return self.fail_protocol_on(
                exporter,
                XDG_FOREIGN_ERROR_INVALID_SURFACE,
                &format!("zxdg_exporter_v2 references non-toplevel wl_surface {surface}"),
            );
        }
        let handle = foreign_handle()?;
        self.insert(
            object,
            Object::XdgExported {
                handle: handle.clone(),
            },
        )?;
        let registered = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .export_foreign_toplevel(
                SurfaceKey {
                    client: self.id,
                    object: surface,
                },
                handle.clone(),
            );
        if let Err(error) = registered {
            self.objects.remove(&object);
            return Err(error);
        }
        let mut event = wire::Builder::new();
        event.string(&handle)?;
        self.send(object, XDG_EXPORTED_HANDLE, event)
    }

    fn destroy_foreign_export(&mut self, object: u32, handle: &str) -> Result<(), String> {
        self.runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .destroy_foreign_export(handle);
        self.remove_object(object)
    }

    fn create_foreign_import(&mut self, object: u32, handle: String) -> Result<(), String> {
        let identity = ForeignImportIdentity {
            client: self.id,
            object,
            generation: NEXT_FOREIGN_IMPORT.fetch_add(1, Ordering::Relaxed),
        };
        self.insert(object, Object::XdgImported { identity })?;
        self.foreign_imports
            .lock()
            .map_err(|_| "xdg-foreign import registration lock poisoned".to_string())?
            .insert(object, identity.generation);
        let imported = if handle.len() <= MAX_FOREIGN_HANDLE_BYTES {
            self.runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?
                .import_foreign_toplevel(identity, &handle)?
        } else {
            false
        };
        if imported {
            return Ok(());
        }
        self.foreign_imports
            .lock()
            .map_err(|_| "xdg-foreign import registration lock poisoned".to_string())?
            .remove(&object);
        self.send(object, XDG_IMPORTED_DESTROYED, wire::Builder::new())
    }

    fn destroy_foreign_import(
        &mut self,
        object: u32,
        identity: ForeignImportIdentity,
    ) -> Result<(), String> {
        let mut imports = self
            .foreign_imports
            .lock()
            .map_err(|_| "xdg-foreign import registration lock poisoned".to_string())?;
        if imports.get(&object).copied() == Some(identity.generation) {
            imports.remove(&object);
        }
        drop(imports);
        self.runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .destroy_foreign_import(identity);
        self.remove_object(object)
    }

    fn set_foreign_parent(
        &mut self,
        imported: u32,
        identity: ForeignImportIdentity,
        surface: u32,
    ) -> Result<(), String> {
        // A destroyed event makes the imported object inert. Requests which
        // were already queued behind the revocation are ignored, including a
        // stale or otherwise invalid child id.
        if !self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .foreign_import_is_live(identity)
        {
            return Ok(());
        }
        if !self.is_toplevel_surface(surface) {
            return self.fail_protocol_on(
                imported,
                XDG_FOREIGN_ERROR_INVALID_SURFACE,
                &format!("zxdg_imported_v2 references non-toplevel wl_surface {surface}"),
            );
        }
        let result = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .set_foreign_parent(
                identity,
                SurfaceKey {
                    client: self.id,
                    object: surface,
                },
            );
        match result {
            Ok(_) => Ok(()),
            Err(ToplevelParentError::InvalidParent) => self.fail_protocol_on(
                imported,
                XDG_FOREIGN_ERROR_INVALID_SURFACE,
                &format!("zxdg_imported_v2 {imported} creates a toplevel parent cycle"),
            ),
            Err(ToplevelParentError::Failed(error)) => Err(error),
        }
    }

    fn send_portal_dialog_state(
        &mut self,
        manager: PortalManagerIdentity,
        surface: u32,
        state: u32,
    ) -> Result<(), String> {
        let mut event = wire::Builder::new();
        event.u32(surface);
        event.u32(state);
        self.send(manager.object, PORTAL_DIALOG_STATE, event)
    }

    fn create_portal_manager(&mut self, object: u32) -> Result<(), String> {
        let generation = NEXT_PORTAL_MANAGER.fetch_add(1, Ordering::Relaxed);
        let portal_managers = Arc::clone(&self.portal_managers);
        let mut managers = portal_managers
            .lock()
            .map_err(|_| "portal-manager registration lock poisoned".to_string())?;
        if managers.managers.contains_key(&object) {
            return Err(format!(
                "portal-manager object {object} was registered twice"
            ));
        }
        self.insert(object, Object::PortalManager { generation })?;
        managers.managers.insert(
            object,
            PortalManagerIdentity {
                client: self.id,
                object,
                generation,
            },
        );
        Ok(())
    }

    /// `choose_handler`: a new choice object, its request checked against
    /// open_with.rs's rules before the runtime sees it. The portal is the
    /// only client here, so a request outside them is a protocol error,
    /// not a refusal: a compromised portal's text never reaches the card.
    fn choose_handler(
        &mut self,
        manager: PortalManagerIdentity,
        choice: u32,
        names: String,
        caller: String,
        file: String,
    ) -> Result<(), String> {
        let handlers = crate::open_with::handlers(&names);
        let caller_valid =
            caller.is_empty() || crate::authority::consent::application_name(&caller);
        let Some(handlers) =
            handlers.filter(|_| caller_valid && crate::open_with::file_name(&file))
        else {
            return self.fail_protocol_on(
                manager.object,
                PORTAL_MANAGER_ERROR_INVALID_CHOICE,
                "td_portal_manager_v1 choose_handler is outside its bounds",
            );
        };
        let generation = NEXT_PORTAL_MANAGER.fetch_add(1, Ordering::Relaxed);
        let identity = PortalChoiceIdentity {
            client: self.id,
            object: choice,
            generation,
        };
        self.insert(choice, Object::PortalChoice { generation })?;
        let mut managers = self
            .portal_managers
            .lock()
            .map_err(poisoned("portal-manager registration lock poisoned"))?;
        // A request while this connection's last is unanswered is refused
        // here, the slot left to the one that lives, as the runtime would
        // refuse it: its answer is never the older one's to lose.
        if managers.choice.is_some() {
            drop(managers);
            return self.send(choice, PORTAL_CHOICE_REFUSED, wire::Builder::new());
        }
        managers.choice = Some(identity);
        drop(managers);
        self.runtime
            .lock()
            .map_err(poisoned("runtime lock poisoned"))?
            .choose_handler(ChoiceRequest {
                identity,
                handlers,
                caller,
                file,
            })
    }

    /// The portal destroyed a choice object: answered or not, it is gone,
    /// and a card still up for it comes down unanswered.
    fn destroy_portal_choice(&mut self, identity: PortalChoiceIdentity) -> Result<(), String> {
        let mut managers = self
            .portal_managers
            .lock()
            .map_err(poisoned("portal-manager registration lock poisoned"))?;
        if managers.choice == Some(identity) {
            managers.choice = None;
        }
        drop(managers);
        self.runtime
            .lock()
            .map_err(poisoned("runtime lock poisoned"))?
            .withdraw_choice(|live| live == identity)?;
        self.remove_object(identity.object)
    }

    fn destroy_portal_manager(&mut self, identity: PortalManagerIdentity) -> Result<(), String> {
        let mut managers = self
            .portal_managers
            .lock()
            .map_err(|_| "portal-manager registration lock poisoned".to_string())?;
        if managers.managers.get(&identity.object).copied() != Some(identity) {
            return Err(format!(
                "portal-manager object {} lost generation {}",
                identity.object, identity.generation
            ));
        }
        managers.managers.remove(&identity.object);
        managers
            .dialogs
            .retain(|_, (manager, _)| *manager != identity);
        drop(managers);
        self.runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .destroy_portal_manager(identity)?;
        self.remove_object(identity.object)
    }

    fn get_portal_dialog(
        &mut self,
        manager: PortalManagerIdentity,
        surface: u32,
        parent_handle: String,
        flags: u32,
    ) -> Result<(), String> {
        if flags != 0 {
            return self.fail_protocol_on(
                manager.object,
                PORTAL_MANAGER_ERROR_INVALID_FLAGS,
                &format!("td_portal_manager_v1 refuses dialog flags {flags:#x}"),
            );
        }
        if parent_handle.len() > MAX_FOREIGN_HANDLE_BYTES {
            return self.fail_protocol_on(
                manager.object,
                PORTAL_MANAGER_ERROR_INVALID_PARENT,
                "td_portal_manager_v1 parent handle exceeds its bound",
            );
        }
        if !self.is_toplevel_surface(surface) {
            return self.fail_protocol_on(
                manager.object,
                PORTAL_MANAGER_ERROR_INVALID_SURFACE,
                &format!("td_portal_manager_v1 references non-toplevel wl_surface {surface}"),
            );
        }
        let revision = NEXT_PORTAL_DIALOG_REVISION.fetch_add(1, Ordering::Relaxed);
        let portal_managers = Arc::clone(&self.portal_managers);
        let mut managers = portal_managers
            .lock()
            .map_err(|_| "portal-manager registration lock poisoned".to_string())?;
        if managers.managers.get(&manager.object).copied() != Some(manager) {
            return Err(format!(
                "portal-manager object {} lost generation {}",
                manager.object, manager.generation
            ));
        }
        let parent = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .set_portal_parent(
                SurfaceKey {
                    client: self.id,
                    object: surface,
                },
                &parent_handle,
                manager,
                revision,
            );
        let state = match parent {
            Ok(Some(_)) => PORTAL_DIALOG_PARENTED,
            Ok(None) => PORTAL_DIALOG_STANDALONE,
            Err(ToplevelParentError::InvalidParent) => {
                drop(managers);
                return self.fail_protocol_on(
                    manager.object,
                    PORTAL_MANAGER_ERROR_INVALID_PARENT,
                    "td_portal_manager_v1 parent would create a cycle",
                );
            }
            Err(ToplevelParentError::Failed(error)) => return Err(error),
        };
        managers.dialogs.insert(surface, (manager, revision));
        self.send_portal_dialog_state(manager, surface, state)
    }

    fn dismiss_portal_dialog(
        &mut self,
        manager: PortalManagerIdentity,
        surface: u32,
    ) -> Result<(), String> {
        if !self.is_toplevel_surface(surface) {
            return self.fail_protocol_on(
                manager.object,
                PORTAL_MANAGER_ERROR_INVALID_SURFACE,
                &format!("td_portal_manager_v1 references non-toplevel wl_surface {surface}"),
            );
        }
        let portal_managers = Arc::clone(&self.portal_managers);
        let mut managers = portal_managers
            .lock()
            .map_err(|_| "portal-manager registration lock poisoned".to_string())?;
        if managers.managers.get(&manager.object).copied() != Some(manager) {
            return Err(format!(
                "portal-manager object {} lost generation {}",
                manager.object, manager.generation
            ));
        }
        self.runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .dismiss_portal_dialog(
                SurfaceKey {
                    client: self.id,
                    object: surface,
                },
                manager,
            )?;
        if managers
            .dialogs
            .get(&surface)
            .is_some_and(|(current, _)| *current == manager)
        {
            managers.dialogs.remove(&surface);
        }
        self.send_portal_dialog_state(manager, surface, PORTAL_DIALOG_DISMISSED)
    }

    fn toplevel_surface(&self, toplevel: u32) -> Option<u32> {
        let Object::XdgToplevel { xdg_surface, .. } = self.objects.get(&toplevel)? else {
            return None;
        };
        let Object::XdgSurface { surface, .. } = self.objects.get(xdg_surface)? else {
            return None;
        };
        Some(*surface)
    }

    fn set_local_parent(
        &mut self,
        toplevel: u32,
        xdg_surface: u32,
        parent: u32,
    ) -> Result<(), String> {
        let Some(Object::XdgSurface { surface, .. }) = self.objects.get(&xdg_surface) else {
            return Err(format!(
                "xdg_toplevel {toplevel} lost xdg_surface {xdg_surface}"
            ));
        };
        let child = SurfaceKey {
            client: self.id,
            object: *surface,
        };
        let parent = if parent == 0 {
            None
        } else {
            let Some(surface) = self.toplevel_surface(parent) else {
                return Err(format!(
                    "xdg_toplevel {toplevel} references non-toplevel parent {parent}"
                ));
            };
            Some(SurfaceKey {
                client: self.id,
                object: surface,
            })
        };
        let result = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .set_local_parent(child, parent);
        match result {
            Ok(_) => Ok(()),
            Err(ToplevelParentError::InvalidParent) => self.fail_protocol_on(
                toplevel,
                XDG_TOPLEVEL_ERROR_INVALID_PARENT,
                &format!("xdg_toplevel {toplevel} names itself or a descendant as parent"),
            ),
            Err(ToplevelParentError::Failed(error)) => Err(error),
        }
    }

    fn insert(&mut self, id: u32, object: Object) -> Result<(), String> {
        if id <= 1 {
            return Err(format!("new object id {id} is reserved"));
        }
        if id >= WL_SERVER_ID_START {
            return Err(format!(
                "client object id {id} is in the server-created range"
            ));
        }
        let reservation = self
            .pending_deletes
            .lock()
            .map_err(|_| "pending object deletion lock poisoned".to_string())?
            .get(&id)
            .cloned();
        if let Some(reservation) = reservation {
            let _reservation = reservation
                .lock()
                .map_err(|_| format!("object {id} deletion lock poisoned"))?;
            let pending = self
                .pending_deletes
                .lock()
                .map_err(|_| "pending object deletion lock poisoned".to_string())?
                .contains_key(&id);
            if pending {
                return Err(format!("object id {id} was reused before delete_id"));
            }
        }
        if self.objects.contains_key(&id) {
            return Err(format!("object id {id} was reused before delete_id"));
        }
        if self.objects.len() >= MAX_OBJECTS {
            return Err(format!("client exceeded the {MAX_OBJECTS}-object limit"));
        }
        let shm = if object_retains_shm(&object) {
            let usage = self.retained_shm_usage_replacing(None, Some(&object))?;
            require_shm_usage(usage)?;
            Some(usage)
        } else {
            None
        };
        let serial = match &object {
            Object::Buffer(Buffer { serial, .. }) | Object::Dmabuf(DmabufObject { serial, .. }) => {
                Some(*serial)
            }
            _ => None,
        };
        if let Some(serial) = serial {
            self.buffers
                .lock()
                .map_err(poisoned("buffer registration lock poisoned"))?
                .insert(id, serial);
        }
        self.objects.insert(id, object);
        self.resources.observe_objects(self.objects.len());
        if let Some(usage) = shm {
            self.resources.observe_shm(usage.pools, usage.bytes);
        }
        Ok(())
    }

    fn global(
        &mut self,
        registry: u32,
        name: u32,
        interface: &str,
        version: u32,
    ) -> Result<(), String> {
        let mut event = wire::Builder::new();
        event.u32(name);
        event.string(interface)?;
        event.u32(version);
        self.send(registry, 0, event)
    }

    fn advertise_globals(&mut self, registry: u32) -> Result<(), String> {
        for (name, interface, version) in PUBLIC_GLOBALS {
            self.global(registry, name, interface, version)?;
        }
        if self.access == ClientAccess::Portal {
            let (name, interface, version) = PORTAL_MANAGER_GLOBAL;
            self.global(registry, name, interface, version)?;
        }
        Ok(())
    }

    fn bind_global(
        &mut self,
        name: u32,
        interface: &str,
        version: u32,
        id: u32,
    ) -> Result<(), String> {
        match (name, interface) {
            (GLOBAL_COMPOSITOR, "wl_compositor") if (1..=4).contains(&version) => {
                self.insert(id, Object::Compositor { version })
            }
            (GLOBAL_SUBCOMPOSITOR, "wl_subcompositor") if version == 1 => {
                self.insert(id, Object::Subcompositor)
            }
            (GLOBAL_SHM, "wl_shm") if version == 1 => {
                self.insert(id, Object::Shm)?;
                for format in [SHM_ARGB8888, SHM_XRGB8888] {
                    let mut event = wire::Builder::new();
                    event.u32(format);
                    self.send(id, 0, event)?;
                }
                Ok(())
            }
            (GLOBAL_OUTPUT, "wl_output") if (1..=4).contains(&version) => {
                self.insert(id, Object::Output { version })?;
                self.send_output(id, version)
            }
            (GLOBAL_XDG_WM_BASE, "xdg_wm_base") if version == XDG_WM_BASE_VERSION => {
                self.insert(id, Object::XdgWmBase)
            }
            (GLOBAL_DECORATION, "zxdg_decoration_manager_v1") if version == 1 => {
                self.insert(id, Object::DecorationManager)
            }
            (GLOBAL_SEAT, "wl_seat") if (1..=SEAT_VERSION).contains(&version) => {
                self.insert(id, Object::Seat { version })?;
                let mut capabilities = wire::Builder::new();
                capabilities.u32(3);
                self.send(id, 0, capabilities)?;
                if version >= 2 {
                    let mut name = wire::Builder::new();
                    name.string("td-seat0")?;
                    self.send(id, 1, name)?;
                }
                Ok(())
            }
            (GLOBAL_DATA_DEVICE_MANAGER, "wl_data_device_manager")
                if (1..=DATA_DEVICE_MANAGER_VERSION).contains(&version) =>
            {
                self.insert(id, Object::DataDeviceManager { version })
            }
            (GLOBAL_XDG_EXPORTER, "zxdg_exporter_v2") if version == XDG_FOREIGN_VERSION => {
                self.insert(id, Object::XdgExporter)
            }
            (GLOBAL_XDG_IMPORTER, "zxdg_importer_v2") if version == XDG_FOREIGN_VERSION => {
                self.insert(id, Object::XdgImporter)
            }
            (GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1")
                if self.access == ClientAccess::Portal && version == 2 =>
            {
                self.create_portal_manager(id)
            }
            _ => Err(format!(
                "global {name} does not provide {interface} version {version}"
            )),
        }
    }

    /// Describe the output on a client's newly bound `wl_output`.
    ///
    /// `id` is that CLIENT's object id; `output.id` is td's own identity for
    /// the screen, and the two are different numbers in different namespaces
    /// — which is why `OutputId` is a type rather than a `u32`.
    fn send_output(&mut self, id: u32, version: u32) -> Result<(), String> {
        let output = {
            let runtime = self
                .runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?;
            runtime.output()
        };
        self.send_described_output(id, version, &output)
    }

    /// The encoding half, taking the descriptor rather than fetching it.
    ///
    /// Separate from `send_output` for one reason: `Runtime` holds a concrete
    /// `Framebuffer` whose descriptor is fixed at `FIRST`/`Normal`/scale 1, so
    /// a test driving the whole path can only ever see the values the literals
    /// this commit replaced already had. Given the descriptor directly, a test
    /// can encode one no backend can currently report.
    fn send_described_output(
        &mut self,
        id: u32,
        version: u32,
        output: &Output,
    ) -> Result<(), String> {
        // `wl_output.mode` carries SCANOUT pixels, not the logical size the
        // layout works in: a client divides by the scale itself, and sending
        // an already-divided size would have it divide twice.
        let OutputDimensions { width, height } = output.dimensions;
        let width = i32::try_from(width).map_err(|_| "output width exceeds i32".to_string())?;
        let height = i32::try_from(height).map_err(|_| "output height exceeds i32".to_string())?;
        let transform = i32::try_from(output.transform.to_wl())
            .map_err(|_| "output transform exceeds i32".to_string())?;
        let scale_factor = i32::try_from(output.scale.factor())
            .map_err(|_| "output scale exceeds i32".to_string())?;

        let mut geometry = wire::Builder::new();
        geometry.i32(0);
        geometry.i32(0);
        geometry.i32(270);
        geometry.i32(170);
        geometry.i32(0);
        geometry.string("td")?;
        geometry.string("software framebuffer")?;
        geometry.i32(transform);
        self.send(id, 0, geometry)?;

        let mut mode = wire::Builder::new();
        mode.u32(3);
        mode.i32(width);
        mode.i32(height);
        mode.i32(i32::from(crate::output::REFRESH_HZ) * 1000);
        self.send(id, 1, mode)?;

        if version >= 2 {
            let mut scale = wire::Builder::new();
            scale.i32(scale_factor);
            self.send(id, 3, scale)?;
        }
        if version >= 4 {
            let mut name = wire::Builder::new();
            name.string(&format!("TD-{}", output.id.get()))?;
            self.send(id, 4, name)?;
            let mut description = wire::Builder::new();
            description.string("td software framebuffer")?;
            self.send(id, 5, description)?;
        }
        if version >= 2 {
            self.send(id, 2, wire::Builder::new())?;
        }
        Ok(())
    }

    fn create_pool(
        &mut self,
        id: u32,
        declared_size: i32,
        fds: &mut VecDeque<RawFd>,
    ) -> Result<(), String> {
        if declared_size <= 0 {
            return Err(format!("wl_shm pool size {declared_size} is not positive"));
        }
        let size =
            usize::try_from(declared_size).map_err(|_| "wl_shm pool size overflow".to_string())?;
        if size > MAX_POOL_BYTES {
            return Err(format!("wl_shm pool size {size} exceeds {MAX_POOL_BYTES}"));
        }
        let fd = fds
            .pop_front()
            .ok_or_else(|| "wl_shm.create_pool arrived without a descriptor".to_string())?;
        let file = sys::take_received(fd)?;
        let metadata = file
            .metadata()
            .map_err(|e| format!("stat wl_shm pool: {e}"))?;
        if !metadata.is_file() {
            return Err("wl_shm pool must be a regular file".into());
        }
        let actual = usize::try_from(metadata.len())
            .map_err(|_| "wl_shm backing file is too large".to_string())?;
        if size > actual {
            return Err(format!(
                "wl_shm declared {size} bytes but backing file has {actual}"
            ));
        }
        self.insert(
            id,
            Object::Pool(Pool {
                file: Arc::new(file),
                charge: Arc::new(AtomicUsize::new(size)),
                size,
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_buffer(
        &mut self,
        pool: Pool,
        id: u32,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
    ) -> Result<(), String> {
        if offset < 0 || width <= 0 || height <= 0 || stride <= 0 {
            return Err(format!(
                "invalid wl_shm buffer offset={offset} width={width} height={height} stride={stride}"
            ));
        }
        let offset = usize::try_from(offset).map_err(|_| "buffer offset overflow".to_string())?;
        let width = usize::try_from(width).map_err(|_| "buffer width overflow".to_string())?;
        let height = usize::try_from(height).map_err(|_| "buffer height overflow".to_string())?;
        let stride = usize::try_from(stride).map_err(|_| "buffer stride overflow".to_string())?;
        if width > MAX_UI_DIMENSION || height > MAX_UI_DIMENSION {
            return Err(format!(
                "wl_shm buffer {width}x{height} exceeds the dimension limit"
            ));
        }
        if !matches!(format, SHM_ARGB8888 | SHM_XRGB8888) {
            return Err(format!("unsupported wl_shm format {format}"));
        }
        let row = width
            .checked_mul(SHM_BYTES_PER_PIXEL)
            .ok_or_else(|| "wl_shm row size overflow".to_string())?;
        if stride < row {
            return Err(format!(
                "wl_shm stride {stride} is smaller than the {row}-byte row"
            ));
        }
        let final_row = height
            .saturating_sub(1)
            .checked_mul(stride)
            .and_then(|value| value.checked_add(row))
            .and_then(|value| value.checked_add(offset))
            .ok_or_else(|| "wl_shm buffer extent overflow".to_string())?;
        if final_row > pool.size {
            return Err(format!(
                "wl_shm buffer ends at {final_row}, beyond pool size {}",
                pool.size
            ));
        }
        let tight = row
            .checked_mul(height)
            .ok_or_else(|| "wl_shm copied surface size overflow".to_string())?;
        if tight > MAX_POOL_BYTES {
            return Err(format!(
                "wl_shm copied surface exceeds {MAX_POOL_BYTES} bytes"
            ));
        }
        self.insert(
            id,
            Object::Buffer(Buffer {
                serial: NEXT_BUFFER_SERIAL.fetch_add(1, Ordering::Relaxed),
                file: pool.file,
                pool_charge: pool.charge,
                offset,
                width,
                height,
                stride,
                format,
            }),
        )
    }

    fn subsurface_parent(&self, surface: u32) -> Option<u32> {
        let Object::Surface(SurfaceState {
            role: Some(SurfaceRole::Subsurface(object)),
            ..
        }) = self.objects.get(&surface)?
        else {
            return None;
        };
        let Object::Subsurface { parent, .. } = self.objects.get(object)? else {
            return None;
        };
        *parent
    }

    fn direct_subsurface_children(&self, parent: u32) -> Vec<(u32, u32)> {
        self.subsurface_stacks
            .get(&parent)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let surface = (*entry)?;
                let Some(Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Subsurface(object)),
                    ..
                })) = self.objects.get(&surface)
                else {
                    return None;
                };
                match self.objects.get(object) {
                    Some(Object::Subsurface {
                        surface: Some(role_surface),
                        parent: Some(role_parent),
                        ..
                    }) if *role_surface == surface && *role_parent == parent => {
                        Some((*object, surface))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    fn subsurface_is_synchronized(&self, surface: u32) -> bool {
        let mut at = Some(surface);
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let Some(current) = at else {
                return false;
            };
            let Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Subsurface(object)),
                ..
            })) = self.objects.get(&current)
            else {
                return false;
            };
            let Some(Object::Subsurface {
                synchronized,
                parent,
                ..
            }) = self.objects.get(object)
            else {
                return false;
            };
            if *synchronized {
                return true;
            }
            at = *parent;
        }
        false
    }

    fn cache_subsurface_commit(
        &mut self,
        surface: u32,
        mut state: SurfaceState,
    ) -> Result<(), String> {
        let object = match state.role {
            Some(SurfaceRole::Subsurface(object)) => object,
            _ => return Err(format!("wl_surface {surface} has no subsurface role")),
        };
        let Some(Object::Subsurface { cached, .. }) = self.objects.get(&object) else {
            return Err(format!("wl_surface {surface} lost wl_subsurface {object}"));
        };
        let was_committed = cached.committed;
        let cached_commits = self.cached_subsurface_commits();
        if !was_committed && cached_commits >= MAX_CACHED_SUBSURFACE_COMMITS {
            return Err(format!(
                "client exceeded the {MAX_CACHED_SUBSURFACE_COMMITS} cached subsurface-commit limit"
            ));
        }
        if let Some((width, height)) = state
            .pending_buffer
            .as_ref()
            .and_then(PendingBuffer::dimensions)
        {
            let runtime = self
                .runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?;
            require_surface_dimensions(width, height, runtime.width(), runtime.height())?;
        }
        let mut replacement = state.pending_buffer.take();
        // The fences the buffer carries as the child commits it, which its
        // parent's commit waits on when it applies the cache.
        if let Some(PendingBuffer::Dmabuf { buffer, fence, .. }) = &mut replacement {
            if fence.is_none() {
                *fence = self.export_fence(&buffer.buffer)?;
            }
        }
        // A detach, or a buffer naming no damage, leaves nothing a later
        // buffer's damage can be read against.
        let read_whole = match &replacement {
            Some(PendingBuffer::Detach { .. }) => true,
            Some(_) => state.pending_damage.is_empty(),
            None => false,
        };
        let previous = {
            let Some(Object::Subsurface { cached, .. }) = self.objects.get_mut(&object) else {
                return Err(format!("wl_surface {surface} lost wl_subsurface {object}"));
            };
            let previous = if replacement.is_some() {
                cached.pending_buffer.take()
            } else {
                None
            };
            if replacement.is_some() {
                cached.pending_buffer = replacement;
            }
            if state.pending_input_region.is_some() {
                cached.pending_input_region = state.pending_input_region.take();
            }
            if state.pending_opaque_region.is_some() {
                cached.pending_opaque_region = state.pending_opaque_region.take();
            }
            cached.pending_damage.union(&state.pending_damage);
            cached.read_whole |= read_whole;
            state.pending_damage = DamageRegion::default();
            cached.committed = true;
            cached.frame_callbacks.append(&mut state.frame_callbacks);
            previous
        };
        self.resources
            .observe_cached_commits(cached_commits.saturating_add(usize::from(!was_committed)));
        if let Some((object, serial)) = previous.and_then(|pending| pending.attached_buffer()) {
            self.give_back_buffer(object, serial)?;
        }
        self.objects.insert(surface, Object::Surface(state));
        Ok(())
    }

    /// Decide a synchronized child's cached commit into `steps`, as its
    /// parent's commit (or the end of its synchronized mode) applies it.
    /// The child's own pending state, authored after the cached commit,
    /// stays pending.
    fn build_cached_subsurface(
        &mut self,
        surface: u32,
        runtime: &mut Runtime,
        steps: &mut Vec<CommitStep>,
    ) -> Result<bool, String> {
        let object = match self.objects.get(&surface) {
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Subsurface(object)),
                ..
            })) => *object,
            _ => return Ok(false),
        };
        let mut cached = match self.objects.get_mut(&object) {
            // Taking it is what makes this function responsible for the
            // buffer inside it, so an uncommitted cache is left where it is
            // rather than taken and dropped. Not a dead branch: every parent
            // commit over a synchronized child that has not cached one lands
            // here. What is unreachable is an uncommitted cache HOLDING a
            // buffer, and that is an invariant of the one writer, not of this.
            Some(Object::Subsurface { cached, .. }) if cached.committed => std::mem::take(cached),
            _ => return Ok(false),
        };
        let Some(Object::Surface(state)) = self.objects.get(&surface).cloned() else {
            // Past the check above, so this cache may hold a buffer, and it
            // is out of the subsurface: dropping it here would keep a
            // client's buffer without ever giving it back.
            self.release_cached_commit(&mut cached)?;
            return Ok(false);
        };
        let commit = PendingCommit {
            buffer: cached.pending_buffer,
            input_region: cached.pending_input_region,
            opaque_region: cached.pending_opaque_region,
            frame_callbacks: cached.frame_callbacks,
            // An empty region reads the whole buffer.
            damage: if cached.read_whole {
                DamageRegion::default()
            } else {
                cached.pending_damage
            },
        };
        self.build_surface_commit(surface, state, commit, runtime, steps)?;
        Ok(true)
    }

    /// Decide a parent commit's subsurface state into `steps`: the child
    /// edges, positions and stack, then every synchronized child's cached
    /// commit and, beneath it, that child's own children.
    fn build_subsurface_parent_commit(
        &mut self,
        parent: u32,
        forced_sync: bool,
        runtime: &mut Runtime,
        steps: &mut Vec<CommitStep>,
    ) -> Result<(), String> {
        let children: Vec<(u32, u32, i32, i32, bool)> = self
            .direct_subsurface_children(parent)
            .into_iter()
            .filter_map(|(object, surface)| match self.objects.get(&object) {
                Some(Object::Subsurface {
                    position,
                    pending_position,
                    synchronized,
                    ..
                }) => {
                    let (x, y) = pending_position.unwrap_or(*position);
                    Some((object, surface, x, y, *synchronized))
                }
                _ => None,
            })
            .collect();
        if children.is_empty() && !self.subsurface_stacks.contains_key(&parent) {
            return Ok(());
        }
        let key = |object| SurfaceKey {
            client: self.id,
            object,
        };
        let child_state: Vec<(SurfaceKey, i32, i32)> = children
            .iter()
            .map(|(_, surface, x, y, _)| (key(*surface), *x, *y))
            .collect();
        let generations = child_state
            .iter()
            .map(|(child, _, _)| runtime.surface_generation(*child))
            .collect();
        let stack = self
            .subsurface_stacks
            .get(&parent)
            .cloned()
            .unwrap_or_else(|| vec![None])
            .into_iter()
            .map(|entry| entry.map(key))
            .collect();
        steps.push(CommitStep::Subsurfaces(SubsurfaceStep {
            parent: Target {
                key: key(parent),
                generation: runtime.surface_generation(key(parent)),
            },
            children: child_state,
            generations,
            stack,
        }));
        for (object, surface, x, y, synchronized) in children {
            if let Some(Object::Subsurface {
                position,
                pending_position,
                ..
            }) = self.objects.get_mut(&object)
            {
                *position = (x, y);
                *pending_position = None;
            }
            if forced_sync || synchronized {
                self.build_cached_subsurface(surface, runtime, steps)?;
                self.build_subsurface_parent_commit(surface, true, runtime, steps)?;
            }
        }
        Ok(())
    }

    fn restore_inactive_subsurface(
        &mut self,
        surface: u32,
        runtime: &mut Runtime,
    ) -> Result<(), String> {
        let (content, input_region) = match self.objects.get_mut(&surface) {
            Some(Object::Surface(state)) => {
                (state.inactive_contents.take(), state.input_region.clone())
            }
            _ => return Err(format!("missing subsurface wl_surface {surface}")),
        };
        let Some(content) = content else {
            return Ok(());
        };
        let content = match Arc::try_unwrap(content) {
            Ok(content) => content,
            Err(content) => {
                if let Some(Object::Surface(state)) = self.objects.get_mut(&surface) {
                    state.inactive_contents = Some(content);
                }
                return Err(format!(
                    "wl_surface {surface} retained a shared inactive surface image"
                ));
            }
        };
        runtime.restore_inactive_subsurface(
            SurfaceKey {
                client: self.id,
                object: surface,
            },
            content,
            input_region,
        )
    }

    fn release_frame_callbacks(&mut self, callbacks: &mut Vec<u32>) -> Result<(), String> {
        for callback in std::mem::take(callbacks) {
            if matches!(self.objects.get(&callback), Some(Object::Callback)) {
                self.objects.remove(&callback);
                self.delete_id(callback)?;
            }
        }
        Ok(())
    }

    /// Give a client's buffer back — `wl_buffer.release`, and the ONE place
    /// td decides that a buffer's lifetime is over.
    ///
    /// `give_back` rather than `release` because `server.rs` already has four
    /// `release_*` methods and three of them mean something else:
    /// `release_dropped` refunds a charge, `release_popup_grab` ends a grab,
    /// `release_frame_callbacks` deletes callback objects. The fourth,
    /// `release_cached_commit`, IS a buffer-lifetime function — and it calls
    /// this one. A fifth would leave the single place that decides a buffer's
    /// lifetime indistinguishable by grep from the three that have nothing to
    /// do with buffers.
    ///
    /// The serial check is why this is one function and not a copy of a
    /// `matches!`. A client may destroy its `wl_buffer` while td still holds
    /// the copy it took, and may then be handed that object id again for
    /// something else; releasing on the id alone would address a stranger.
    /// `a_buffer_is_given_back_only_while_that_id_still_names_it` pins that
    /// and reds if the check goes.
    /// `attached_buffer_survives_client_side_object_destruction` walks the
    /// same destroyed-object path but asserts only that the pixels still
    /// reached the screen, so it holds nothing about the release.
    ///
    /// td gives a client's buffer back the moment it stops needing the
    /// bytes. Every release comes here — a commit step's
    /// `CommitEffect::GiveBack`, a replaced cached buffer, and
    /// `release_cached_commit` — and reaches that moment one of five ways:
    ///
    /// - it copied them, so the pixels are td's and the client's are free —
    ///   the ordinary commit path;
    /// - it looked and declined to keep them. An oversized cursor is refused
    ///   and released in the same breath, and a popup whose parent has gone
    ///   is taken down rather than drawn; the client is told instead of left
    ///   waiting on a buffer td will never use;
    /// - a newer commit replaced a cached one before it applied;
    /// - the surface or the subsurface went away, which is every caller of
    ///   `release_cached_commit` — the `wl_subsurface.destroy` and
    ///   `destroy_surface` paths, and the unreachable missing-surface arm;
    /// - a decided commit step found its surface gone when it applied.
    ///
    /// The cursor step is BOTH of the first two: `copy_new` sits inside the
    /// size check and the release sits outside it.
    ///
    /// "Released at commit" was never quite the rule — a teardown releases
    /// a cached buffer too, which the subsurface section of `DESIGN.md`
    /// says. What holds across all five is that td decides at the moment
    /// it acts: nothing waits on an answer from outside.
    ///
    /// td does hold a buffer in one place. A synchronized subsurface's waits
    /// in `cached.pending_buffer` from its own commit until td applies,
    /// replaces or discards it, bounded at 128 per client by
    /// `MAX_CACHED_SUBSURFACE_COMMITS`. The subsurface section of
    /// `DESIGN.md` owns the list of what does that and is the only place it
    /// is written; do not restate it here. It is longer than it looks —
    /// `wl_subsurface.set_desync` ends the hold as surely as a parent commit
    /// does, which
    /// `set_desync_ends_the_hold_and_gives_the_cached_buffer_back` pins.
    /// Every entry on that list is td deciding.
    ///
    /// A leased dmabuf is where that stops being true: it is never copied,
    /// and its release waits for the paint that stopped showing it, an
    /// answer td does not have when the protocol event arrives. The lease
    /// ends on the runtime's side, and `give_back_from_worker` sends the
    /// release with this function's serial check made against the shared
    /// registrations.
    ///
    /// Three paths deliberately give nothing back, recorded here rather than
    /// left scattered, because "no release" is a decision too:
    ///
    /// - a second `wl_surface.attach` before a commit overwrites the pending
    ///   buffer. A release is owed for a buffer that reached a COMMIT, and
    ///   this one did not. The commit is the line, not whether td drew with
    ///   it: `cache_subsurface_commit` releases a replaced cached buffer it
    ///   never drew either, because a commit is exactly what put it there.
    /// - destroying a `wl_surface` that holds an attached, uncommitted buffer
    ///   drops it for that same reason. It is why `destroy_surface` releases
    ///   the frame callbacks and the cached commit beside it but not this.
    /// - a `wl_buffer` whose object the client already destroyed, above.
    fn give_back_buffer(&mut self, object: u32, serial: u64) -> Result<(), String> {
        if matches!(
            self.objects.get(&object),
            Some(Object::Buffer(Buffer { serial: current, .. }) | Object::Dmabuf(DmabufObject { serial: current, .. }))
                if *current == serial
        ) {
            self.send(object, WL_BUFFER_RELEASE, wire::Builder::new())?;
        }
        Ok(())
    }

    /// The sync file of the fences a client's dmabuf carries as it is
    /// committed (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`). Tests stand a pipe in
    /// for it, which is readable once they write to it, as a sync file is
    /// once its fences signal.
    fn export_fence(&mut self, buffer: &DmabufBuffer) -> Result<Option<Arc<File>>, String> {
        // A test stands a pipe in for the sync file, or commits a buffer
        // carrying no fence; host tests reach the kernel's export only for
        // its refusal (`sys` tests).
        #[cfg(test)]
        if let Some(fence) = self.test_fences.pop_front() {
            return Ok(Some(Arc::new(fence)));
        }
        #[cfg(test)]
        if self.test_fences.is_empty() {
            return Ok(None);
        }
        let source = buffer
            .fence_source()
            .ok_or_else(|| "dmabuf has no plane to export fences from".to_string())?;
        sys::dma_buf_export_sync_file(source).map(|fence| Some(Arc::new(fence)))
    }

    fn release_cached_commit(&mut self, cached: &mut CachedSurfaceCommit) -> Result<(), String> {
        // A cached dmabuf has no lease yet: only a commit step takes one.
        if let Some((object, serial)) = cached
            .pending_buffer
            .take()
            .and_then(|pending| pending.attached_buffer())
        {
            self.give_back_buffer(object, serial)?;
        }
        self.release_frame_callbacks(&mut cached.frame_callbacks)
    }

    fn remove_subsurface_role(&mut self, object: u32) -> Result<(), String> {
        let (surface, parent, mut cached) = match self.objects.get(&object).cloned() {
            Some(Object::Subsurface {
                surface,
                parent,
                cached,
                ..
            }) => (surface, parent, cached),
            _ => return Err(format!("request for non-wl_subsurface object {object}")),
        };
        self.release_cached_commit(&mut cached)?;
        if let Some(surface) = surface {
            if !matches!(
                self.objects.get(&surface),
                Some(Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Subsurface(current)),
                    ..
                })) if *current == object
            ) {
                return Err(format!(
                    "wl_subsurface {object} lost its wl_surface {surface} role"
                ));
            }
            if let Some(stack) = parent.and_then(|parent| self.subsurface_stacks.get_mut(&parent)) {
                stack.retain(|entry| *entry != Some(surface));
            }
            let retained = {
                let key = SurfaceKey {
                    client: self.id,
                    object: surface,
                };
                let mut runtime = self
                    .runtime
                    .lock()
                    .map_err(|_| "runtime lock poisoned".to_string())?;
                // The role that put it in the scene is gone: a commit
                // decided for that role applies nothing.
                runtime.retire_surface(key);
                runtime.take_subsurface(key)?
            };
            if retained.is_none() {
                self.clear_surface_charge(surface);
            }
            if let Some(Object::Surface(state)) = self.objects.get_mut(&surface) {
                state.role = Some(SurfaceRole::SubsurfaceRetired);
                state.inactive_contents = retained.map(Arc::new);
            } else {
                if retained.is_some() {
                    self.runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?
                        .detach_inactive_surface(SurfaceKey {
                            client: self.id,
                            object: surface,
                        });
                }
                self.clear_surface_charge(surface);
                return Err(format!("missing subsurface wl_surface {surface}"));
            }
        }
        self.remove_object(object)
    }

    fn orphan_subsurfaces_of_with_runtime(
        &mut self,
        parent: u32,
        runtime: &mut Runtime,
    ) -> Result<(), String> {
        let children = self.direct_subsurface_children(parent);
        self.subsurface_stacks.remove(&parent);
        for (object, surface) in children {
            let mut cached = CachedSurfaceCommit::default();
            if let Some(Object::Subsurface {
                parent,
                synchronized,
                cached: current,
                ..
            }) = self.objects.get_mut(&object)
            {
                *parent = None;
                *synchronized = false;
                cached = std::mem::take(current);
            }
            self.release_cached_commit(&mut cached)?;
            self.clear_surface_charge(surface);
            let key = SurfaceKey {
                client: self.id,
                object: surface,
            };
            // An orphan is inert: nothing decided for its old edge applies.
            runtime.retire_surface(key);
            runtime.remove_subsurface(key)?;
        }
        Ok(())
    }

    fn retire_subsurface_surface_with_runtime(
        &mut self,
        surface: u32,
        object: u32,
        runtime: &mut Runtime,
    ) -> Result<(), String> {
        let mut parent = None;
        let mut cached = CachedSurfaceCommit::default();
        if let Some(Object::Subsurface {
            surface: role_surface,
            parent: role_parent,
            cached: current,
            ..
        }) = self.objects.get_mut(&object)
        {
            *role_surface = None;
            parent = *role_parent;
            cached = std::mem::take(current);
        }
        self.release_cached_commit(&mut cached)?;
        if let Some(stack) = parent.and_then(|parent| self.subsurface_stacks.get_mut(&parent)) {
            stack.retain(|entry| *entry != Some(surface));
        }
        self.clear_surface_charge(surface);
        runtime.remove_subsurface(SurfaceKey {
            client: self.id,
            object: surface,
        })?;
        Ok(())
    }

    fn create_subsurface(
        &mut self,
        manager: u32,
        object: u32,
        surface: u32,
        parent: u32,
    ) -> Result<(), String> {
        if surface == parent {
            return self.fail_protocol_on(
                manager,
                WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE,
                "a wl_surface cannot be its own subsurface parent",
            );
        }
        let mut state = match self.objects.get(&surface).cloned() {
            Some(Object::Surface(state)) => state,
            _ => {
                return self.fail_protocol_on(
                    manager,
                    WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE,
                    &format!("wl_subsurface references non-surface {surface}"),
                )
            }
        };
        if !matches!(self.objects.get(&parent), Some(Object::Surface(_))) {
            return self.fail_protocol_on(
                manager,
                WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE,
                &format!("wl_subsurface references non-parent surface {parent}"),
            );
        }
        if !matches!(state.role, None | Some(SurfaceRole::SubsurfaceRetired)) {
            return self.fail_protocol_on(
                manager,
                WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE,
                &format!("wl_surface {surface} already has an incompatible role"),
            );
        }
        let mut at = Some(parent);
        for _ in 0..MAX_SUBSURFACE_DEPTH {
            let Some(current) = at else {
                break;
            };
            if current == surface {
                return self.fail_protocol_on(
                    manager,
                    WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE,
                    "wl_subsurface relationship would create a cycle",
                );
            }
            at = self.subsurface_parent(current);
        }
        if at.is_some() {
            return self.fail_protocol_on(
                manager,
                WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE,
                "wl_subsurface parent chain exceeds the supported depth",
            );
        }
        self.insert(
            object,
            Object::Subsurface {
                surface: Some(surface),
                parent: Some(parent),
                position: (0, 0),
                pending_position: None,
                synchronized: true,
                cached: CachedSurfaceCommit::default(),
            },
        )?;
        state.role = Some(SurfaceRole::Subsurface(object));
        self.objects.insert(surface, Object::Surface(state));
        let stack = self
            .subsurface_stacks
            .entry(parent)
            .or_insert_with(|| vec![None]);
        stack.push(Some(surface));
        // Pre-role or retired-role contents are current, not pending. Restore
        // them without displaying them before the parent commits this new
        // association. A child may replace or retire them again beforehand.
        let shared = Arc::clone(&self.runtime);
        let mut runtime = shared
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?;
        // Under this hold, so a copy the runtime applied is the one restored.
        let mail = runtime.take_client_mail(self.id);
        self.apply_runtime_mail(mail);
        self.restore_inactive_subsurface(surface, &mut runtime)
    }

    fn restack_subsurface(&mut self, object: u32, sibling: u32, above: bool) -> Result<(), String> {
        let (surface, parent) = match self.objects.get(&object) {
            Some(Object::Subsurface {
                surface: Some(surface),
                parent: Some(parent),
                ..
            }) => (*surface, *parent),
            Some(Object::Subsurface { .. }) => return Ok(()),
            _ => return Err(format!("request for non-wl_subsurface object {object}")),
        };
        let valid = sibling == parent
            || (sibling != surface && self.subsurface_parent(sibling) == Some(parent));
        if !valid {
            return self.fail_protocol_on(
                object,
                WL_SUBSURFACE_ERROR_BAD_SURFACE,
                &format!("wl_surface {sibling} is not a sibling or the parent"),
            );
        }
        let marker = if sibling == parent {
            None
        } else {
            Some(sibling)
        };
        let Some(stack) = self.subsurface_stacks.get_mut(&parent) else {
            return Err(format!("wl_surface {parent} lost its subsurface stack"));
        };
        stack.retain(|entry| *entry != Some(surface));
        let Some(index) = stack.iter().position(|entry| *entry == marker) else {
            return Err(format!(
                "wl_surface {sibling} is absent from its subsurface stack"
            ));
        };
        let insertion = if above {
            index.saturating_add(1)
        } else {
            index
        };
        stack.insert(insertion, Some(surface));
        Ok(())
    }

    fn finish_surface_transaction(
        &mut self,
        operation: Result<(), String>,
        settle: Result<(), String>,
    ) -> Result<(), String> {
        match (operation, settle) {
            (Ok(()), Ok(())) => {
                if let Err(error) = self.flush_deferred_outbound() {
                    self.committed_callbacks.clear();
                    return Err(error);
                }
                self.release_committed_callbacks()
            }
            (Err(error), _) | (Ok(()), Err(error)) => {
                self.discard_deferred_outbound();
                self.committed_callbacks.clear();
                Err(error)
            }
        }
    }

    fn commit_surface(&mut self, id: u32, mut state: SurfaceState) -> Result<(), String> {
        let commit = PendingCommit {
            buffer: state.pending_buffer.take(),
            input_region: state.pending_input_region.take(),
            opaque_region: state.pending_opaque_region.take(),
            frame_callbacks: std::mem::take(&mut state.frame_callbacks),
            damage: std::mem::take(&mut state.pending_damage),
        };
        self.run_surface_transaction(|client, runtime, steps| {
            client.build_surface_commit(id, state, commit, runtime, steps)?;
            if let Some(Object::Surface(current)) = client.objects.get_mut(&id) {
                current.pending_buffer = None;
                current.pending_input_region = None;
                current.pending_opaque_region = None;
                current.pending_damage = DamageRegion::default();
                current.frame_callbacks.clear();
            }
            client.build_subsurface_parent_commit(id, false, runtime, steps)
        })
    }

    fn apply_cached_subsurface_transaction(&mut self, surface: u32) -> Result<(), String> {
        self.run_surface_transaction(|client, runtime, steps| {
            client.build_cached_subsurface(surface, runtime, steps)?;
            client.build_subsurface_parent_commit(surface, false, runtime, steps)
        })
    }

    /// One commit transaction under one hold of the runtime lock. `build`
    /// decides it, `commit::apply` applies it, and the scene settles once.
    /// What the application owes this client is sent after the lock is
    /// released.
    fn run_surface_transaction(
        &mut self,
        build: impl FnOnce(&mut Client, &mut Runtime, &mut Vec<CommitStep>) -> Result<(), String>,
    ) -> Result<(), String> {
        self.begin_deferred_outbound()?;
        let shared = Arc::clone(&self.runtime);
        let mut runtime = match shared.lock() {
            Ok(runtime) => runtime,
            Err(_) => {
                self.discard_deferred_outbound();
                return Err("runtime lock poisoned".to_string());
            }
        };
        let number = match runtime.begin_client_commit(self.id) {
            Ok(number) => number,
            Err(error) => {
                self.discard_deferred_outbound();
                return Err(error);
            }
        };
        if let Err(error) = runtime.begin_compound_commit() {
            self.discard_deferred_outbound();
            return Err(error);
        }
        // Under the same hold that decides this commit, so everything the
        // runtime applied before it reaches this thread's state first.
        let mail = runtime.take_client_mail(self.id);
        self.apply_runtime_mail(mail);
        // The client's own storage, reused from commit to commit.
        let mut steps = std::mem::take(&mut self.commit_steps);
        let client = self.id;
        let operation = build(self, &mut runtime, &mut steps).and_then(|()| {
            runtime.submit_commit(client, &mut steps, Instant::now(), &mut |effect| {
                self.take_commit_effect(effect)
            })
        });
        steps.clear();
        self.commit_steps = steps;
        // A held commit is finished when the runtime applies it, so an
        // observer never sees its number before its content.
        let settle = runtime
            .finish_compound_commit()
            .and_then(|()| match operation {
                Ok(true) => runtime.finish_client_commit(self.id, number),
                _ => Ok(()),
            });
        drop(runtime);
        self.finish_surface_transaction(operation.map(|_| ()), settle)
    }

    /// What commits the runtime applied left for this thread, taken before
    /// each request: menus a take-down cascaded over have their charge
    /// refunded, and a role-less surface keeps its copy. Asked only while
    /// the runtime says some is waiting.
    fn take_runtime_mail(&mut self) -> Result<(), String> {
        if !self.resources.mail_waiting.load(Ordering::Acquire) {
            return Ok(());
        }
        let mail = self
            .runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .take_client_mail(self.id);
        self.apply_runtime_mail(mail);
        Ok(())
    }

    /// Mail taken from the runtime, in the order its commits applied.
    fn apply_runtime_mail(&mut self, mail: Vec<ClientMail>) {
        for item in mail {
            match item {
                ClientMail::Refund(surface) => self.clear_surface_charge(surface),
                ClientMail::Inactive(surface, contents) => {
                    if let Some(Object::Surface(state)) = self.objects.get_mut(&surface) {
                        state.inactive_contents = contents.map(Arc::new);
                    }
                }
            }
        }
    }

    /// What an applied commit step owes this client, taken in the order
    /// the application produced it.
    fn take_commit_effect(&mut self, effect: CommitEffect<'_>) -> Result<(), String> {
        match effect {
            CommitEffect::GiveBack { object, serial } => self.give_back_buffer(object, serial),
            CommitEffect::Dropped(dropped) => self.release_dropped(dropped),
            CommitEffect::Dismiss(surface) => self.dismiss_popup(surface),
            CommitEffect::Inactive { surface, contents } => {
                if let Some(Object::Surface(state)) = self.objects.get_mut(&surface) {
                    state.inactive_contents = contents.map(Arc::new);
                }
                Ok(())
            }
            CommitEffect::Callbacks(callbacks) => {
                self.committed_callbacks.append(callbacks);
                Ok(())
            }
        }
    }

    fn destroy_surface(&mut self, surface: u32, mut state: SurfaceState) -> Result<(), String> {
        self.begin_deferred_outbound()?;
        let shared = Arc::clone(&self.runtime);
        let mut runtime = match shared.lock() {
            Ok(runtime) => runtime,
            Err(_) => {
                self.discard_deferred_outbound();
                return Err("runtime lock poisoned".to_string());
            }
        };
        if let Err(error) = runtime.begin_compound_commit() {
            self.discard_deferred_outbound();
            return Err(error);
        }
        let operation = (|| {
            runtime.forget_surface(SurfaceKey {
                client: self.id,
                object: surface,
            });
            // Inside the transaction, so a lease its copy held is collected
            // by this settle rather than the next.
            drop(state.inactive_contents.take());
            if let Some(Object::Surface(current)) = self.objects.get_mut(&surface) {
                drop(current.inactive_contents.take());
            }
            self.release_frame_callbacks(&mut state.frame_callbacks)?;
            if let Some(SurfaceRole::Subsurface(object)) = state.role {
                self.retire_subsurface_surface_with_runtime(surface, object, &mut runtime)?;
            }
            self.orphan_popups_of(surface);
            self.orphan_subsurfaces_of_with_runtime(surface, &mut runtime)?;
            self.remove_surface_with_runtime(surface, &mut runtime)
        })();
        let settle = runtime.finish_compound_commit();
        drop(runtime);
        self.finish_surface_transaction(operation, settle)?;
        self.remove_surface_object(surface)?;
        self.portal_managers
            .lock()
            .map_err(|_| "portal-manager registration lock poisoned".to_string())?
            .dialogs
            .remove(&surface);
        Ok(())
    }

    /// Decide one surface's commit into `steps`: every refusal the commit can
    /// meet, the client's charge for what it attached, and what it does to
    /// the scene, which `commit::apply` carries out. `state` is the surface
    /// as it stands; `commit` is the pending state being applied, the
    /// surface's own or a synchronized child's cache.
    fn build_surface_commit(
        &mut self,
        id: u32,
        mut state: SurfaceState,
        commit: PendingCommit,
        runtime: &mut Runtime,
        steps: &mut Vec<CommitStep>,
    ) -> Result<(), String> {
        let PendingCommit {
            buffer: pending_buffer,
            input_region: pending_input_region,
            opaque_region,
            mut frame_callbacks,
            damage,
        } = commit;
        if let Some(region) = &opaque_region {
            state.opaque_region = region.as_ref().map(Arc::clone);
        }
        let key = SurfaceKey {
            client: self.id,
            object: id,
        };
        let target = Target {
            key,
            generation: runtime.surface_generation(key),
        };
        let input_region_changed = if let Some(region) = pending_input_region {
            state.input_region = region;
            true
        } else {
            false
        };
        let input_region = state.input_region.clone();
        let attaching_buffer = pending_buffer.as_ref().is_some_and(PendingBuffer::attaches);
        let was_mapped = self.mapped_charges.contains_key(&id);
        let cursor = state.role == Some(SurfaceRole::Cursor);
        let subsurface = matches!(state.role, Some(SurfaceRole::Subsurface(_)));
        let inactive_contents =
            state.role.is_none() || state.role == Some(SurfaceRole::SubsurfaceRetired);
        if state.role == Some(SurfaceRole::XdgRetired) {
            return Err(format!(
                "wl_surface {id} was committed after its xdg_surface was destroyed"
            ));
        }
        let mut xdg_configure = None;
        let mut geometry = None;
        // Where this surface goes if it is a POPUP, which is what tells the
        // buffer path below to float it over its parent rather than tile it.
        let mut popup: Option<PopupPlacement> = None;
        let mut is_popup = false;
        // Which xdg_popup this surface's role object is, for the facts the
        // OBJECT keeps rather than the surface: see `mapped_once`.
        let mut popup_object_id: Option<u32> = None;
        if let Some(SurfaceRole::Xdg(role)) = state.role {
            let xdg = self
                .objects
                .get(&role)
                .cloned()
                .ok_or_else(|| format!("wl_surface {id} has a destroyed xdg_surface role"))?;
            let Object::XdgSurface {
                role_object,
                configure,
                ..
            } = xdg
            else {
                return Err(format!("wl_surface {id} has a non-XDG role object"));
            };
            let role_object =
                role_object.ok_or_else(|| format!("xdg_surface {role} has no role object"))?;
            xdg_configure = Some(Arc::clone(&configure));
            let initial_sent = configure
                .lock()
                .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
                .initial_sent();
            if !initial_sent {
                if attaching_buffer {
                    return self.fail_protocol_on(
                        role,
                        XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER,
                        &format!(
                            "xdg_surface {role} attached a buffer before its initial configure"
                        ),
                    );
                }
                match role_object {
                    RoleObject::Toplevel(toplevel) => {
                        self.send_initial_configure(&ConfigureRegistration {
                            xdg_surface: role,
                            toplevel,
                            tracker: Arc::clone(&configure),
                        })?
                    }
                    // A popup is told WHERE as well as how big — on its
                    // first map; see `configure_sent` — and is not registered
                    // for layout updates: it is in no arrangement, so the
                    // publisher that answers "what tile do you have now" has
                    // nothing to say about one.
                    RoleObject::Popup(popup_object) => {
                        // A popup whose parent edge is already broken can
                        // never be placed, so it is DISMISSED rather than
                        // configured: configuring invites a buffer the commit
                        // path will only decline and refund. NOT an early
                        // return — the rest of this commit still owes the
                        // client the frame callbacks it asked for.
                        if matches!(
                            self.objects.get(&popup_object),
                            Some(Object::XdgPopup { parent: None, .. })
                        ) {
                            // Submenus FIRST, as at every other dismissal
                            // site; `SurfaceAction::PopupDismiss` keeps that
                            // order.
                            self.clear_surface_charge(id);
                            steps.push(CommitStep::Surface(SurfaceStep {
                                target,
                                action: SurfaceAction::PopupDismiss { attached: None },
                                callbacks: Vec::new(),
                                // The commit goes on, and its own step
                                // carries the region.
                                opaque_region: None,
                            }));
                        } else {
                            // Inviting it back ends the dismissal. The flag
                            // answers "can this hold a grab now", and a menu td
                            // has just agreed to place can — leaving it set
                            // would have a submenu opened under a re-mapped
                            // menu turned away for a take-down that is over.
                            //
                            // Before the borrow below rather than after the
                            // send, so the lock is not held across it.
                            self.undismiss_popup(id)?;
                            let Some(Object::XdgPopup {
                                parent,
                                rules,
                                configure_sent,
                                ..
                            }) = self.objects.get(&popup_object).cloned()
                            else {
                                return Err(format!(
                                    "xdg_surface {role} names a missing xdg_popup {popup_object}"
                                ));
                            };
                            // A RE-MAP gets the xdg_surface half alone; see
                            // `configure_sent`. The FIRST placement is solved
                            // here rather than at `get_popup`: by now a legal
                            // parent has reached the scene, and an output or
                            // tiling change between the requests is included.
                            let placement = if configure_sent {
                                None
                            } else {
                                let parent = parent.ok_or_else(|| {
                                    format!("xdg_popup {popup_object} lost its parent")
                                })?;
                                let constraint = runtime
                                    .popup_constraint(SurfaceKey {
                                        client: self.id,
                                        object: parent,
                                    })
                                    .map(|constraint| PositionerRect {
                                        x: constraint.x,
                                        y: constraint.y,
                                        width: constraint.width,
                                        height: constraint.height,
                                    });
                                Some(
                                    constraint
                                        .and_then(|constraint| rules.resolve_within(constraint))
                                        .or_else(|| rules.resolve())
                                        .ok_or_else(|| {
                                            format!(
                                                "xdg_popup {popup_object} has incomplete copied rules"
                                            )
                                        })?,
                                )
                            };
                            self.send_popup_configure(role, popup_object, placement, &configure)?;
                            let Some(Object::XdgPopup {
                                rect,
                                configure_sent,
                                ..
                            }) = self.objects.get_mut(&popup_object)
                            else {
                                return Err(format!(
                                    "xdg_surface {role} lost xdg_popup {popup_object}"
                                ));
                            };
                            if let Some(placement) = placement {
                                *rect = Some(placement);
                            }
                            *configure_sent = true;
                        }
                    }
                }
            } else if attaching_buffer
                && !configure
                    .lock()
                    .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
                    .can_attach()
            {
                return self.fail_protocol_on(
                    role,
                    XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER,
                    &format!("xdg_surface {role} attached a buffer before acknowledging configure"),
                );
            }
            if let RoleObject::Popup(popup_object) = role_object {
                let Some(Object::XdgPopup { parent, rect, .. }) =
                    self.objects.get(&popup_object).cloned()
                else {
                    return Err(format!(
                        "xdg_surface {role} names a missing xdg_popup {popup_object}"
                    ));
                };
                // Tracked apart from the placement, because a popup with no
                // parent still has to take the POPUP path: `popup` is what
                // every branch below asks whether this surface is one, so an
                // orphan that answered `None` would fall through to the tile
                // arm and join the arrangement — a menu given a share of the
                // screen, a title band and a drag handle.
                is_popup = true;
                popup_object_id = Some(popup_object);
                popup = parent.and_then(|parent| {
                    rect.map(|rect| PopupPlacement {
                        parent: SurfaceKey {
                            client: self.id,
                            object: parent,
                        },
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                    })
                });
            }
            // Taken after the refusals above and applied with the pixels
            // below, so it is spent only by a commit that is going to happen
            // and applied only once the pixels it describes are the scene's.
            // A crop applied before the buffer it was measured against would
            // draw one frame of the previous buffer through the new window's
            // bounds.
            //
            // An ORPHAN is the one commit that happens and applies nothing, so
            // it does not spend one either: `get_popup` carries a pending
            // geometry across a rebuilt role object, and a menu rebuilt on this
            // xdg_surface is entitled to the size its client last set.
            if !(is_popup && popup.is_none()) {
                if let Some(Object::XdgSurface {
                    pending_geometry, ..
                }) = self.objects.get_mut(&role)
                {
                    geometry = pending_geometry.take();
                }
            }
        }
        if !cursor && !(is_popup && popup.is_none()) {
            if let Some((width, height)) =
                pending_buffer.as_ref().and_then(PendingBuffer::dimensions)
            {
                require_surface_dimensions(width, height, runtime.width(), runtime.height())?;
            }
        }
        let ceiling = client_surface_ceiling(runtime.output().dimensions);
        let action = match pending_buffer {
            None => {
                if let (Some(placement), true) = (popup, input_region_changed || geometry.is_some())
                {
                    SurfaceAction::PopupState {
                        placement,
                        input_region: input_region_changed.then(|| input_region.clone()),
                        geometry,
                    }
                } else if input_region_changed && subsurface {
                    SurfaceAction::SubsurfaceInput {
                        input_region: input_region.clone(),
                    }
                } else if (input_region_changed || geometry.is_some())
                    && !cursor
                    && !is_popup
                    && !inactive_contents
                {
                    // No buffer, so the state this commit carries is whichever
                    // of the two arrived — the geometry alone being the
                    // ordinary opening sequence, set on the empty commit
                    // before the first frame.
                    SurfaceAction::TileState {
                        input_region: input_region_changed.then(|| input_region.clone()),
                        geometry,
                    }
                } else {
                    SurfaceAction::Nothing
                }
            }
            // What the attach asked to move by travels WITH the contents
            // rather than in a call of its own, so one commit is one repaint
            // — and because for a cursor the two are the same statement: the
            // offset moves the image, and moving the hotspot is how a cursor
            // says that. A tile, popup and subsurface ignore it.
            Some(PendingBuffer::Detach { offset }) => {
                if inactive_contents {
                    // The copy goes when the step applies, in order.
                    self.clear_surface_charge(id);
                    SurfaceAction::InactiveDetach
                } else if cursor {
                    SurfaceAction::CursorDetach { offset }
                } else if subsurface {
                    self.clear_surface_charge(id);
                    SurfaceAction::SubsurfaceDetach
                } else {
                    // A popup or tile whose pixels go: its configure state
                    // machine starts over, and the scene takes it down.
                    if was_mapped {
                        if let Some(configure) = &xdg_configure {
                            configure
                                .lock()
                                .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
                                .unmap()?;
                        }
                    }
                    self.clear_surface_charge(id);
                    if is_popup {
                        SurfaceAction::PopupUnmap
                    } else {
                        SurfaceAction::TileUnmap { geometry }
                    }
                }
            }
            Some(pending @ (PendingBuffer::Buffer { .. } | PendingBuffer::Dmabuf { .. })) => {
                let (object, buffer, offset) = match pending {
                    PendingBuffer::Buffer {
                        object,
                        buffer,
                        offset,
                    } => (object, AttachedBuffer::Shm(buffer), offset),
                    PendingBuffer::Dmabuf {
                        object,
                        buffer,
                        offset,
                        fence,
                    } => (
                        object,
                        AttachedBuffer::Dmabuf {
                            serial: buffer.serial,
                            buffer: buffer.buffer,
                            lease: None,
                            fence,
                        },
                        offset,
                    ),
                    PendingBuffer::Detach { .. } => {
                        return Err(format!("wl_surface {id} attached nothing"))
                    }
                };
                let mut attached = Attached { object, buffer };
                if cursor {
                    SurfaceAction::CursorBuffer { attached, offset }
                } else if is_popup && popup.is_none() {
                    // The parent surface is gone, so there is nowhere to put
                    // this. Taken DOWN rather than left as it was: the menu
                    // is no longer on screen and its pixels are no longer the
                    // client's to be charged for. Not an error either — the
                    // client broke nothing by closing a window with a menu
                    // up. It IS told, though. Reaching this arm takes a popup
                    // configured and ACKNOWLEDGED while its parent was still
                    // there, orphaned after: an initial commit with the edge
                    // already broken is dismissed above instead, and a popup
                    // that was mapped has its tracker reset by the cascade,
                    // so its next attach is refused rather than declined
                    // here. That leaves this the only moment such a popup
                    // can be told, and the buffer it painted the only one
                    // this arm has to give back. The dismissal resets the
                    // tracker, and this commit is the only one that can do
                    // it: clearing the bytes leaves `was_mapped` false from
                    // here on, so the detach path's own reset would never
                    // fire for this surface afterwards.
                    self.clear_surface_charge(id);
                    SurfaceAction::PopupDismiss {
                        attached: Some(attached),
                    }
                } else {
                    // The client's charge is taken here, before the copy
                    // that would spend it: a popup's or subsurface's BYTES
                    // are the client's like a tile's, since the ceiling is
                    // about what one connection can make td hold rather than
                    // about windows.
                    // A copy costs td's own bytes, taken from the geometry
                    // the client declared; a dmabuf costs none of them and
                    // is charged its device memory by the lease that holds
                    // it, once however many surfaces show it.
                    let charge = match &mut attached.buffer {
                        AttachedBuffer::Shm(buffer) => buffer.declared_charge()?,
                        AttachedBuffer::Dmabuf {
                            serial,
                            buffer,
                            lease,
                            fence,
                        } => {
                            *lease = Some(runtime.lease_dmabuf(
                                self.id,
                                object,
                                *serial,
                                buffer.charge(),
                                ceiling,
                            )?);
                            // The fences it carries as it is committed; a
                            // synchronized child's were taken at its own
                            // commit. A role-less surface shows nothing, so
                            // its commit waits on none.
                            if fence.is_none() && !inactive_contents {
                                *fence = self.export_fence(buffer)?;
                            }
                            BufferCharge::none()
                        }
                    };
                    let prior = self
                        .mapped_charges
                        .get(&id)
                        .copied()
                        .unwrap_or_else(BufferCharge::none);
                    let next = client_surface_total(self.mapped_total, prior, charge, ceiling)?;
                    self.resources.observe_copied(next);
                    self.mapped_charges.insert(id, charge);
                    self.mapped_total = next;
                    if inactive_contents {
                        SurfaceAction::InactiveBuffer { attached, charge }
                    } else if subsurface {
                        SurfaceAction::SubsurfaceBuffer {
                            attached,
                            damage,
                            input_region: input_region.clone(),
                        }
                    } else if let Some(placement) = popup {
                        // Pixels are committed, which is what `invalid_grab`
                        // dates from. Recorded on the popup OBJECT rather
                        // than read back off the charge ledger, which an
                        // unmap clears.
                        if let Some(Object::XdgPopup { mapped_once, .. }) =
                            popup_object_id.and_then(|popup| self.objects.get_mut(&popup))
                        {
                            *mapped_once = true;
                        }
                        SurfaceAction::PopupBuffer {
                            attached,
                            damage,
                            placement,
                            input_region: input_region.clone(),
                            geometry,
                        }
                    } else {
                        // A TILE ignores the offset, and that is the answer
                        // rather than an omission: the tile fixes where the
                        // window is and the geometry names which part of the
                        // buffer fills it, so shifting the contents on top
                        // would move a window inside its own tile and leave
                        // a gap at the edge it moved from.
                        SurfaceAction::TileBuffer {
                            attached,
                            damage,
                            input_region: input_region.clone(),
                            geometry,
                        }
                    }
                }
            }
        };
        for callback in &frame_callbacks {
            self.objects.remove(callback);
            self.reserve_delete(*callback)?;
        }
        if let Some(Object::Surface(current)) = self.objects.get_mut(&id) {
            current.input_region = input_region;
            current.opaque_region = state.opaque_region;
            current.inactive_contents = state.inactive_contents;
        }
        if matches!(action, SurfaceAction::Nothing)
            && frame_callbacks.is_empty()
            && opaque_region.is_none()
        {
            return Ok(());
        }
        steps.push(CommitStep::Surface(SurfaceStep {
            target,
            action,
            callbacks: std::mem::take(&mut frame_callbacks),
            opaque_region,
        }));
        Ok(())
    }

    fn retained_input_region_operations(&self) -> usize {
        let mut seen = BTreeSet::new();
        let mut retained = 0usize;
        let mut count = |region: &SharedInputRegion| {
            let identity = Arc::as_ptr(region) as usize;
            if seen.insert(identity) {
                retained = retained.saturating_add(region.len());
            }
        };
        for object in self.objects.values() {
            match object {
                Object::Region(region) => count(region),
                Object::Surface(surface) => {
                    if let Some(region) = &surface.input_region {
                        count(region);
                    }
                    if let Some(Some(region)) = &surface.pending_input_region {
                        count(region);
                    }
                    if let Some(region) = &surface.opaque_region {
                        count(region);
                    }
                    if let Some(Some(region)) = &surface.pending_opaque_region {
                        count(region);
                    }
                }
                Object::Subsurface { cached, .. } => {
                    if let Some(Some(region)) = &cached.pending_input_region {
                        count(region);
                    }
                    if let Some(Some(region)) = &cached.pending_opaque_region {
                        count(region);
                    }
                }
                _ => {}
            }
        }
        retained
    }

    fn dispatch_region(&mut self, message: &wire::Message) -> Result<(), String> {
        let mut args = wire::Cursor::new(&message.payload);
        match message.opcode {
            0 => {
                args.finish()?;
                self.remove_object(message.object)
            }
            1 | 2 => {
                let x = args.i32()?;
                let y = args.i32()?;
                let width = args.i32()?;
                let height = args.i32()?;
                args.finish()?;
                let Some(Object::Region(region)) = self.objects.get(&message.object) else {
                    return Err(format!("request for non-region object {}", message.object));
                };
                if width <= 0 || height <= 0 || region.len() >= MAX_INPUT_REGION_OPERATIONS {
                    return Ok(());
                }
                let additional = if Arc::strong_count(region) > 1 {
                    region.len().saturating_add(1)
                } else {
                    1
                };
                if self
                    .retained_input_region_operations()
                    .saturating_add(additional)
                    > MAX_CLIENT_INPUT_REGION_OPERATIONS
                {
                    return Ok(());
                }
                let Some(Object::Region(region)) = self.objects.get_mut(&message.object) else {
                    return Err(format!("request for non-region object {}", message.object));
                };
                let region = Arc::make_mut(region);
                if message.opcode == 1 {
                    region.add(x, y, width, height);
                } else {
                    region.subtract(x, y, width, height);
                }
                Ok(())
            }
            _ => Err(format!("unsupported wl_region request {}", message.opcode)),
        }
    }

    fn dispatch(
        &mut self,
        message: wire::Message,
        fds: &mut VecDeque<RawFd>,
    ) -> Result<(), String> {
        self.protocol_error_code = WL_DISPLAY_ERROR_IMPLEMENTATION;
        self.protocol_error_object = None;
        self.take_runtime_mail()?;
        if matches!(self.objects.get(&message.object), Some(Object::Region(_))) {
            return self.dispatch_region(&message);
        }
        let data_offer = if message.object >= WL_SERVER_ID_START {
            self.data_objects
                .lock()
                .map_err(|_| "data-object registration lock poisoned".to_string())?
                .offers
                .contains_key(&message.object)
        } else {
            false
        };
        if data_offer {
            return self.dispatch_data_offer(&message, fds);
        }
        let object = self
            .objects
            .get(&message.object)
            .cloned()
            .ok_or_else(|| format!("request for unknown object {}", message.object))?;
        let mut args = wire::Cursor::new(&message.payload);
        match object {
            Object::Display => match message.opcode {
                0 => {
                    let callback = args.u32()?;
                    args.finish()?;
                    self.insert(callback, Object::Callback)?;
                    let mut done = wire::Builder::new();
                    done.u32(next_serial());
                    self.send(callback, WL_CALLBACK_DONE, done)?;
                    self.objects.remove(&callback);
                    self.delete_id(callback)
                }
                1 => {
                    let registry = args.u32()?;
                    args.finish()?;
                    self.insert(registry, Object::Registry)?;
                    self.advertise_globals(registry)
                }
                _ => Err(format!("unsupported wl_display request {}", message.opcode)),
            },
            Object::Registry => match message.opcode {
                0 => {
                    let name = args.u32()?;
                    let interface = args.string()?;
                    let version = args.u32()?;
                    let id = args.u32()?;
                    args.finish()?;
                    self.bind_global(name, &interface, version, id)
                }
                _ => Err(format!(
                    "unsupported wl_registry request {}",
                    message.opcode
                )),
            },
            Object::Compositor { version } => match message.opcode {
                0 => {
                    let surface = args.u32()?;
                    args.finish()?;
                    let state = SurfaceState {
                        version,
                        ..SurfaceState::default()
                    };
                    self.insert(surface, Object::Surface(state))?;
                    self.runtime
                        .lock()
                        .map_err(poisoned("runtime lock poisoned"))?
                        .register_surface(SurfaceKey {
                            client: self.id,
                            object: surface,
                        });
                    Ok(())
                }
                1 => {
                    let region = args.u32()?;
                    args.finish()?;
                    self.insert(region, Object::Region(Arc::new(InputRegion::new())))
                }
                _ => Err(format!(
                    "unsupported wl_compositor request {}",
                    message.opcode
                )),
            },
            Object::Region(_) => Err("wl_region dispatch bypassed its bounded path".into()),
            Object::Shm => match message.opcode {
                0 => {
                    let id = args.u32()?;
                    let size = args.i32()?;
                    args.finish()?;
                    self.create_pool(id, size, fds)
                }
                _ => Err(format!("unsupported wl_shm request {}", message.opcode)),
            },
            Object::Pool(pool) => match message.opcode {
                0 => {
                    let id = args.u32()?;
                    let offset = args.i32()?;
                    let width = args.i32()?;
                    let height = args.i32()?;
                    let stride = args.i32()?;
                    let format = args.u32()?;
                    args.finish()?;
                    self.create_buffer(pool, id, offset, width, height, stride, format)
                }
                1 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                2 => {
                    let size = args.i32()?;
                    args.finish()?;
                    if size <= 0 {
                        return Err(format!("invalid wl_shm pool resize {size}"));
                    }
                    let size = usize::try_from(size)
                        .map_err(|_| "wl_shm pool resize overflow".to_string())?;
                    let actual = usize::try_from(
                        pool.file
                            .metadata()
                            .map_err(|e| format!("stat resized wl_shm pool: {e}"))?
                            .len(),
                    )
                    .map_err(|_| "resized wl_shm file is too large".to_string())?;
                    if size < pool.size || size > actual || size > MAX_POOL_BYTES {
                        return Err(format!(
                            "wl_shm pool resize {size} is outside {}..={}",
                            pool.size,
                            actual.min(MAX_POOL_BYTES)
                        ));
                    }
                    let replacement = Object::Pool(Pool {
                        file: pool.file,
                        charge: Arc::clone(&pool.charge),
                        size,
                    });
                    let usage = self
                        .retained_shm_usage_replacing(Some(message.object), Some(&replacement))?;
                    require_shm_usage(usage)?;
                    pool.charge.store(size, Ordering::Relaxed);
                    self.objects.insert(message.object, replacement);
                    self.resources.observe_shm(usage.pools, usage.bytes);
                    Ok(())
                }
                _ => Err(format!(
                    "unsupported wl_shm_pool request {}",
                    message.opcode
                )),
            },
            Object::Buffer(_) | Object::Dmabuf(_) => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                _ => Err(format!("unsupported wl_buffer request {}", message.opcode)),
            },
            Object::Surface(mut state) => match message.opcode {
                0 => {
                    args.finish()?;
                    // `Xdg` names a LIVE xdg_surface — destroying one retires
                    // the role — so this asks the role rather than looking the
                    // id up, and a client that tore its shell objects down in
                    // the right order is not refused by a number it reused.
                    if matches!(state.role, Some(SurfaceRole::Xdg(_))) {
                        return Err(format!(
                            "wl_surface {} was destroyed before its role object",
                            message.object
                        ));
                    }
                    self.destroy_surface(message.object, state)
                }
                1 => {
                    let buffer = args.u32()?;
                    // Where the new buffer's corner lands relative to the one it
                    // replaces. Kept rather than dropped for the CURSOR, whose
                    // hotspot the protocol moves by it; a tile ignores it, and
                    // `commit_surface` is where that division is made. Reading
                    // it at all depends on the version advertised above: from
                    // wl_surface 5 a non-zero pair is `invalid_offset` and the
                    // arguments are ignored, so raising that cap means
                    // REFUSING here rather than honouring.
                    let offset = (args.i32()?, args.i32()?);
                    args.finish()?;
                    state.pending_buffer = if buffer == 0 {
                        Some(PendingBuffer::Detach { offset })
                    } else {
                        match self.objects.get(&buffer).cloned() {
                            Some(Object::Buffer(buffer_state)) => Some(PendingBuffer::Buffer {
                                object: buffer,
                                buffer: buffer_state,
                                offset,
                            }),
                            Some(Object::Dmabuf(dmabuf)) => Some(PendingBuffer::Dmabuf {
                                object: buffer,
                                buffer: dmabuf,
                                offset,
                                fence: None,
                            }),
                            _ => {
                                return Err(format!(
                                    "surface attach references non-buffer {buffer}"
                                ))
                            }
                        }
                    };
                    self.objects.insert(message.object, Object::Surface(state));
                    Ok(())
                }
                // `damage` in surface coordinates and, from version 4,
                // `damage_buffer` in buffer ones: the same space here.
                2 | 9 if message.opcode == 2 || state.version >= 4 => {
                    let (x, y) = (args.i32()?, args.i32()?);
                    let (width, height) = (args.i32()?, args.i32()?);
                    args.finish()?;
                    if let Some(Object::Surface(current)) = self.objects.get_mut(&message.object) {
                        current
                            .pending_damage
                            .add(DamageRect::from_request(x, y, width, height));
                    }
                    Ok(())
                }
                3 => {
                    let callback = args.u32()?;
                    args.finish()?;
                    let retained = self.pending_frame_callbacks()?;
                    if retained >= MAX_PENDING_FRAME_CALLBACKS {
                        return Err(format!(
                            "client exceeded the {MAX_PENDING_FRAME_CALLBACKS} pending frame-callback limit"
                        ));
                    }
                    self.insert(callback, Object::Callback)?;
                    state.frame_callbacks.push(callback);
                    self.resources
                        .observe_frame_callbacks(retained.saturating_add(1));
                    self.objects.insert(message.object, Object::Surface(state));
                    Ok(())
                }
                // Copied at the request, as the input region is, so a later
                // change to the wl_region does not reach it.
                4 => {
                    let region = args.u32()?;
                    args.finish()?;
                    let pending = if region == 0 {
                        Some(None)
                    } else {
                        match self.objects.get(&region) {
                            Some(Object::Region(region)) => Some(Some(Arc::clone(region))),
                            _ => return Err(format!("surface references non-region {region}")),
                        }
                    };
                    if let Some(Object::Surface(current)) = self.objects.get_mut(&message.object) {
                        current.pending_opaque_region = pending;
                    }
                    Ok(())
                }
                5 => {
                    let region = args.u32()?;
                    args.finish()?;
                    state.pending_input_region = if region == 0 {
                        Some(None)
                    } else {
                        match self.objects.get(&region) {
                            Some(Object::Region(region)) => Some(Some(region.clone())),
                            _ => return Err(format!("surface references non-region {region}")),
                        }
                    };
                    self.objects.insert(message.object, Object::Surface(state));
                    Ok(())
                }
                6 => {
                    args.finish()?;
                    if self.subsurface_is_synchronized(message.object) {
                        self.cache_subsurface_commit(message.object, state)
                    } else {
                        self.commit_surface(message.object, state)
                    }
                }
                7 => {
                    let transform = args.i32()?;
                    args.finish()?;
                    if transform != 0 {
                        return Err(format!("unsupported buffer transform {transform}"));
                    }
                    Ok(())
                }
                8 => {
                    let scale = args.i32()?;
                    args.finish()?;
                    if scale != 1 {
                        return Err(format!("unsupported buffer scale {scale}"));
                    }
                    Ok(())
                }
                _ => Err(format!("unsupported wl_surface request {}", message.opcode)),
            },
            Object::Callback => Err(format!(
                "wl_callback object {} accepts no requests",
                message.object
            )),
            Object::Output { version } => match message.opcode {
                0 if version >= 3 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                _ => Err(format!("unsupported wl_output request {}", message.opcode)),
            },
            Object::Seat { version } => match message.opcode {
                0 => {
                    let pointer = args.u32()?;
                    args.finish()?;
                    self.create_pointer(pointer, version)
                }
                1 => {
                    let keyboard = args.u32()?;
                    args.finish()?;
                    self.create_keyboard(keyboard, version)
                }
                3 if version >= 5 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                2 => {
                    args.u32()?;
                    args.finish()?;
                    self.fail_protocol(
                        WL_SEAT_ERROR_MISSING_CAPABILITY,
                        "wl_touch is not supported",
                    )
                }
                _ => Err(format!("unsupported wl_seat request {}", message.opcode)),
            },
            Object::Keyboard { version } => match message.opcode {
                0 if version >= 3 => {
                    args.finish()?;
                    self.remove_keyboard(message.object)
                }
                _ => Err(format!(
                    "unsupported wl_keyboard request {}",
                    message.opcode
                )),
            },
            Object::Pointer { version } => match message.opcode {
                0 => {
                    let serial = args.u32()?;
                    let surface = args.u32()?;
                    let hotspot_x = args.i32()?;
                    let hotspot_y = args.i32()?;
                    args.finish()?;
                    let authority = *self
                        .pointer_authority
                        .lock()
                        .map_err(|_| "pointer authority lock poisoned".to_string())?;
                    // The focus check and the install that follows it happen
                    // under ONE hold of the runtime lock. Released between
                    // them, a pointer report could move focus in the gap, and
                    // the cursor would then be installed by a client that no
                    // longer has one — where it would stay until some later
                    // report happened to move focus again. Held through a
                    // cloned handle rather than `self.runtime` so the guard
                    // borrows nothing of `self`, leaving the role assignment
                    // and `fail_protocol` reachable inside it.
                    let runtime = Arc::clone(&self.runtime);
                    let mut runtime = runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?;
                    let focus = runtime.pointer_snapshot().focus;
                    let authorized = authority.is_some_and(|candidate| {
                        candidate.serial == serial
                            && focus.is_some_and(|target| {
                                target.surface.client == self.id
                                    && target.surface.object == candidate.surface
                            })
                    });
                    if !authorized {
                        return Ok(());
                    }
                    if surface == 0 {
                        // A null surface is the request for NO cursor, and it
                        // is the whole of what this call means: there is no
                        // surface to give a role to and no commit to wait for.
                        return runtime.set_cursor(self.id, None);
                    }
                    let mut state = match self.objects.get(&surface).cloned() {
                        Some(Object::Surface(state)) => state,
                        _ => {
                            return Err(format!(
                                "wl_pointer cursor references non-surface {surface}"
                            ))
                        }
                    };
                    match state.role {
                        None => state.role = Some(SurfaceRole::Cursor),
                        Some(SurfaceRole::Cursor) => {}
                        Some(
                            SurfaceRole::Xdg(_)
                            | SurfaceRole::XdgRetired
                            | SurfaceRole::Subsurface(_)
                            | SurfaceRole::SubsurfaceRetired,
                        ) => {
                            drop(runtime);
                            return self.fail_protocol(
                                WL_POINTER_ERROR_ROLE,
                                &format!("wl_surface {surface} already has an incompatible role"),
                            );
                        }
                    }
                    // A delayed first cursor request may follow its buffer.
                    let retained = state.inactive_contents.take();
                    self.objects.insert(surface, Object::Surface(state));
                    if let Some(retained) = retained {
                        let image = Arc::try_unwrap(retained).map_err(|_| {
                            format!("wl_surface {surface} retained a shared inactive cursor image")
                        })?;
                        let key = SurfaceKey {
                            client: self.id,
                            object: surface,
                        };
                        runtime.detach_inactive_surface(key);
                        self.clear_surface_charge(surface);
                        runtime.commit_cursor(key, image, (0, 0))?;
                    }
                    runtime.set_cursor(
                        self.id,
                        Some(CursorRequest {
                            surface,
                            hotspot_x,
                            hotspot_y,
                        }),
                    )
                }
                1 if version >= 3 => {
                    args.finish()?;
                    self.remove_pointer(message.object)
                }
                _ => Err(format!("unsupported wl_pointer request {}", message.opcode)),
            },
            Object::Subcompositor => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                1 => {
                    let object = args.u32()?;
                    let surface = args.u32()?;
                    let parent = args.u32()?;
                    args.finish()?;
                    self.create_subsurface(message.object, object, surface, parent)
                }
                _ => Err(format!(
                    "unsupported wl_subcompositor request {}",
                    message.opcode
                )),
            },
            Object::Subsurface {
                surface,
                parent,
                synchronized,
                ..
            } => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_subsurface_role(message.object)
                }
                1 => {
                    let x = args.i32()?;
                    let y = args.i32()?;
                    args.finish()?;
                    if surface.is_some() && parent.is_some() {
                        if let Some(Object::Subsurface {
                            pending_position, ..
                        }) = self.objects.get_mut(&message.object)
                        {
                            *pending_position = Some((x, y));
                        }
                    }
                    Ok(())
                }
                2 | 3 => {
                    let sibling = args.u32()?;
                    args.finish()?;
                    self.restack_subsurface(message.object, sibling, message.opcode == 2)
                }
                4 => {
                    args.finish()?;
                    if let Some(Object::Subsurface { synchronized, .. }) =
                        self.objects.get_mut(&message.object)
                    {
                        *synchronized = true;
                    }
                    Ok(())
                }
                5 => {
                    args.finish()?;
                    if let Some(Object::Subsurface { synchronized, .. }) =
                        self.objects.get_mut(&message.object)
                    {
                        *synchronized = false;
                    }
                    if synchronized
                        && surface.is_some_and(|surface| !self.subsurface_is_synchronized(surface))
                    {
                        let surface = surface.ok_or_else(|| {
                            format!("wl_subsurface {} lost its wl_surface", message.object)
                        })?;
                        self.apply_cached_subsurface_transaction(surface)?;
                    }
                    Ok(())
                }
                _ => Err(format!(
                    "unsupported wl_subsurface request {}",
                    message.opcode
                )),
            },
            Object::DataDeviceManager { version } => match message.opcode {
                0 => {
                    let id = args.u32()?;
                    args.finish()?;
                    self.create_data_source(id, version)
                }
                1 => {
                    let id = args.u32()?;
                    let seat = args.u32()?;
                    args.finish()?;
                    self.create_data_device(id, seat, version)
                }
                _ => Err(format!(
                    "unsupported wl_data_device_manager request {}",
                    message.opcode
                )),
            },
            Object::DataSource {
                version, identity, ..
            } => match message.opcode {
                0 => {
                    let mime_type = args.string()?;
                    args.finish()?;
                    self.offer_data_source(message.object, mime_type)
                }
                1 => {
                    args.finish()?;
                    self.destroy_data_source(message.object, identity)
                }
                2 if version >= 3 => {
                    let actions = args.u32()?;
                    args.finish()?;
                    self.set_data_source_actions(message.object, actions)
                }
                _ => Err(format!(
                    "unsupported wl_data_source request {}",
                    message.opcode
                )),
            },
            Object::DataDevice { version } => match message.opcode {
                0 => {
                    let source = args.u32()?;
                    let origin = args.u32()?;
                    let icon = args.u32()?;
                    args.u32()?;
                    args.finish()?;
                    self.start_cancelled_drag(source, origin, icon)
                }
                1 => {
                    let source = args.u32()?;
                    args.u32()?;
                    args.finish()?;
                    self.set_data_device_selection(source)
                }
                2 if version >= 2 => {
                    args.finish()?;
                    self.remove_data_device(message.object)
                }
                _ => Err(format!(
                    "unsupported wl_data_device request {}",
                    message.opcode
                )),
            },
            Object::XdgExporter => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                1 => {
                    let object = args.u32()?;
                    let surface = args.u32()?;
                    args.finish()?;
                    self.create_foreign_export(message.object, object, surface)
                }
                _ => Err(format!(
                    "unsupported zxdg_exporter_v2 request {}",
                    message.opcode
                )),
            },
            Object::XdgExported { handle } => match message.opcode {
                0 => {
                    args.finish()?;
                    self.destroy_foreign_export(message.object, &handle)
                }
                _ => Err(format!(
                    "unsupported zxdg_exported_v2 request {}",
                    message.opcode
                )),
            },
            Object::XdgImporter => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                1 => {
                    let object = args.u32()?;
                    let handle = args.string()?;
                    args.finish()?;
                    self.create_foreign_import(object, handle)
                }
                _ => Err(format!(
                    "unsupported zxdg_importer_v2 request {}",
                    message.opcode
                )),
            },
            Object::XdgImported { identity } => match message.opcode {
                0 => {
                    args.finish()?;
                    self.destroy_foreign_import(message.object, identity)
                }
                1 => {
                    let surface = args.u32()?;
                    args.finish()?;
                    self.set_foreign_parent(message.object, identity, surface)
                }
                _ => Err(format!(
                    "unsupported zxdg_imported_v2 request {}",
                    message.opcode
                )),
            },
            Object::PortalManager { generation } => {
                let identity = PortalManagerIdentity {
                    client: self.id,
                    object: message.object,
                    generation,
                };
                match message.opcode {
                    0 => {
                        let surface = args.u32()?;
                        let parent_handle = args.string()?;
                        let flags = args.u32()?;
                        args.finish()?;
                        self.get_portal_dialog(identity, surface, parent_handle, flags)
                    }
                    1 => {
                        let surface = args.u32()?;
                        args.finish()?;
                        self.dismiss_portal_dialog(identity, surface)
                    }
                    2 => {
                        args.finish()?;
                        self.destroy_portal_manager(identity)
                    }
                    3 => {
                        let choice = args.u32()?;
                        let names = args.string()?;
                        let caller = args.string()?;
                        let file = args.string()?;
                        args.finish()?;
                        self.choose_handler(identity, choice, names, caller, file)
                    }
                    _ => Err(format!(
                        "unsupported td_portal_manager_v1 request {}",
                        message.opcode
                    )),
                }
            }
            Object::PortalChoice { generation } => match message.opcode {
                0 => {
                    args.finish()?;
                    self.destroy_portal_choice(PortalChoiceIdentity {
                        client: self.id,
                        object: message.object,
                        generation,
                    })
                }
                _ => self.fail_protocol(
                    WL_DISPLAY_ERROR_IMPLEMENTATION,
                    "unsupported td_portal_choice_v1 request",
                ),
            },
            Object::XdgWmBase => match message.opcode {
                0 => {
                    args.finish()?;
                    // The shell object outlives what it made. That is the
                    // protocol's rule, and it is also what keeps the id each
                    // xdg_surface carries meaningful: destroyed here, it would
                    // be recycled, and an error raised later against "the
                    // xdg_wm_base" would name whatever took the number.
                    let child = self.objects.iter().find_map(|(id, object)| match object {
                        Object::XdgSurface { wm_base, .. } if *wm_base == message.object => {
                            Some(*id)
                        }
                        _ => None,
                    });
                    if let Some(child) = child {
                        return self.fail_protocol(
                            XDG_WM_BASE_ERROR_DEFUNCT_SURFACES,
                            &format!(
                                "xdg_wm_base {} is destroyed before xdg_surface {child}",
                                message.object
                            ),
                        );
                    }
                    self.remove_object(message.object)
                }
                2 => {
                    let id = args.u32()?;
                    let surface = args.u32()?;
                    args.finish()?;
                    let mut state = match self.objects.get(&surface).cloned() {
                        Some(Object::Surface(state)) => state,
                        _ => {
                            return Err(format!(
                                "xdg_surface role references non-surface {surface}"
                            ))
                        }
                    };
                    if state.role.is_some() {
                        return Err(format!("wl_surface {surface} already has a role"));
                    }
                    if state.inactive_contents.is_some()
                        || state
                            .pending_buffer
                            .as_ref()
                            .is_some_and(PendingBuffer::attaches)
                    {
                        return self.fail_protocol_on(
                            message.object,
                            XDG_WM_BASE_ERROR_INVALID_SURFACE_STATE,
                            &format!(
                                "wl_surface {surface} already has an attached or committed buffer"
                            ),
                        );
                    }
                    self.insert(
                        id,
                        Object::XdgSurface {
                            surface,
                            wm_base: message.object,
                            role_object: None,
                            assigned: None,
                            configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                            pending_geometry: None,
                        },
                    )?;
                    state.role = Some(SurfaceRole::Xdg(id));
                    self.objects.insert(surface, Object::Surface(state));
                    Ok(())
                }
                3 => {
                    args.u32()?;
                    args.finish()
                }
                // create_positioner. Empty: a positioner is INCOMPLETE until
                // the client sets a size and an anchor rectangle, and
                // `get_popup` is where that is checked.
                1 => {
                    let id = args.u32()?;
                    args.finish()?;
                    self.insert(id, Object::Positioner(Positioner::default()))
                }
                _ => Err(format!(
                    "unsupported xdg_wm_base request {}",
                    message.opcode
                )),
            },
            Object::XdgSurface {
                surface,
                wm_base,
                role_object,
                assigned,
                configure,
                pending_geometry,
            } => match message.opcode {
                0 => {
                    args.finish()?;
                    if let Some(role_object) = role_object {
                        return Err(format!(
                            "xdg_surface {} was destroyed before its {}",
                            message.object,
                            role_object.interface()
                        ));
                    }
                    self.remove_object(message.object)?;
                    // The wl_surface outlives its xdg_surface and keeps the
                    // role, so it can take neither a second one nor another
                    // commit. What it must not keep is the NUMBER: that id is
                    // back in the client's pool, and a role still holding it
                    // would answer with whatever is put there next.
                    let Some(Object::Surface(state)) = self.objects.get_mut(&surface) else {
                        return Err(format!(
                            "xdg_surface {} lost wl_surface {surface}",
                            message.object
                        ));
                    };
                    state.role = Some(SurfaceRole::XdgRetired);
                    // The geometry was THIS object's, so it goes with it — the
                    // crop's ownership rather than a stale one anything could
                    // still draw through. Unconditional, because the scene
                    // answers whether there was one.
                    self.runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?
                        .set_window_geometry(
                            SurfaceKey {
                                client: self.id,
                                object: surface,
                            },
                            None,
                        )
                }
                1 => {
                    let new_toplevel = args.u32()?;
                    args.finish()?;
                    if let Some(existing) = role_object {
                        return self.fail_protocol(
                            XDG_SURFACE_ERROR_ALREADY_CONSTRUCTED,
                            &format!(
                                "xdg_surface {} already has an {}",
                                message.object,
                                existing.interface()
                            ),
                        );
                    }
                    if let Some(had) = assigned.filter(|had| *had != RoleKind::Toplevel) {
                        return self.fail_protocol_on(
                            wm_base,
                            XDG_WM_BASE_ERROR_ROLE,
                            &format!(
                                "xdg_surface {} was {} and may not become an xdg_toplevel",
                                message.object,
                                had.interface()
                            ),
                        );
                    }
                    if !matches!(self.objects.get(&surface), Some(Object::Surface(_))) {
                        return Err(format!(
                            "xdg_surface refers to missing wl_surface {surface}"
                        ));
                    }
                    self.insert(
                        new_toplevel,
                        Object::XdgToplevel {
                            xdg_surface: message.object,
                            decoration: None,
                        },
                    )?;
                    let key = SurfaceKey {
                        client: self.id,
                        object: surface,
                    };
                    let prior = self
                        .configurations
                        .lock()
                        .map_err(|_| "configure registration lock poisoned".to_string())?
                        .insert(
                            key,
                            ConfigureRegistration {
                                xdg_surface: message.object,
                                toplevel: new_toplevel,
                                tracker: Arc::clone(&configure),
                            },
                        );
                    if prior.is_some() {
                        return Err(format!(
                            "wl_surface {surface} already has a configure registration"
                        ));
                    }
                    self.objects.insert(
                        message.object,
                        Object::XdgSurface {
                            surface,
                            wm_base,
                            role_object: Some(RoleObject::Toplevel(new_toplevel)),
                            assigned: Some(RoleKind::Toplevel),
                            configure,
                            // Necessarily None — a geometry before this request
                            // is refused — and carried rather than written as
                            // None so this write-back states nothing of its own
                            // about state it does not touch.
                            pending_geometry,
                        },
                    );
                    Ok(())
                }
                // set_window_geometry. Recorded and applied by the next commit
                // to the wl_surface, which is what "double-buffered state"
                // means; nothing is answered, since the geometry is a statement
                // about the client's own buffer rather than a request.
                3 => {
                    let x = args.i32()?;
                    let y = args.i32()?;
                    let geometry_width = args.i32()?;
                    let geometry_height = args.i32()?;
                    args.finish()?;
                    // "A role must be assigned before any other requests are
                    // made to the xdg_surface object" — so a geometry set before
                    // `get_toplevel` is `not_constructed` rather than state to
                    // hold for the role that has not been asked for. Checked
                    // before the arguments are judged, because a client with no
                    // role has told td nothing about a window yet and that is
                    // the more useful half of the diagnosis.
                    if role_object.is_none() {
                        return self.fail_protocol(
                            XDG_SURFACE_ERROR_NOT_CONSTRUCTED,
                            &format!(
                                "xdg_surface {} set a window geometry before its role object",
                                message.object
                            ),
                        );
                    }
                    if geometry_width <= 0 || geometry_height <= 0 {
                        return self.fail_protocol(
                            XDG_SURFACE_ERROR_INVALID_SIZE,
                            &format!(
                                "xdg_surface {} window geometry {geometry_width}x{geometry_height} is not positive",
                                message.object
                            ),
                        );
                    }
                    let Some(Object::XdgSurface {
                        pending_geometry, ..
                    }) = self.objects.get_mut(&message.object)
                    else {
                        return Err(format!("xdg_surface {} went away", message.object));
                    };
                    *pending_geometry = Some(WindowGeometry {
                        x,
                        y,
                        width: geometry_width,
                        height: geometry_height,
                    });
                    Ok(())
                }
                4 => {
                    let serial = args.u32()?;
                    args.finish()?;
                    configure
                        .lock()
                        .map_err(|_| "XDG configure tracker lock poisoned".to_string())?
                        .acknowledge(serial)
                        .map_err(|error| format!("xdg_surface {} {error}", message.object))?;
                    self.runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?
                        .wake_layout(self.id);
                    Ok(())
                }
                // get_popup(id, parent, positioner)
                2 => {
                    let id = args.u32()?;
                    let parent = args.u32()?;
                    let positioner = args.u32()?;
                    args.finish()?;
                    if let Some(existing) = role_object {
                        return self.fail_protocol(
                            XDG_SURFACE_ERROR_ALREADY_CONSTRUCTED,
                            &format!(
                                "xdg_surface {} already has an {}",
                                message.object,
                                existing.interface()
                            ),
                        );
                    }
                    if let Some(had) = assigned.filter(|had| *had != RoleKind::Popup) {
                        return self.fail_protocol_on(
                            wm_base,
                            XDG_WM_BASE_ERROR_ROLE,
                            &format!(
                                "xdg_surface {} was {} and may not become an xdg_popup",
                                message.object,
                                had.interface()
                            ),
                        );
                    }
                    if !matches!(self.objects.get(&surface), Some(Object::Surface(_))) {
                        return Err(format!(
                            "xdg_surface refers to missing wl_surface {surface}"
                        ));
                    }
                    // A null parent is allowed by the protocol only so that
                    // another protocol can supply one before the first commit.
                    // td implements no such protocol, so a popup that arrived
                    // this way could never be placed.
                    let Some(Object::XdgSurface {
                        surface: parent_surface,
                        role_object: parent_role,
                        ..
                    }) = self.objects.get(&parent).cloned()
                    else {
                        return self.fail_protocol_on(
                            wm_base,
                            XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT,
                            &format!(
                                "xdg_popup {id} names {parent}, which is no xdg_surface of this client"
                            ),
                        );
                    };
                    // "The parent of an xdg_popup must be mapped before the
                    // xdg_popup itself" — and a parent with no role object at
                    // all cannot have been.
                    if parent_role.is_none() {
                        return self.fail_protocol_on(
                            wm_base,
                            XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT,
                            &format!("xdg_popup {id} names unconstructed xdg_surface {parent}"),
                        );
                    }
                    let Some(Object::Positioner(rules)) = self.objects.get(&positioner).cloned()
                    else {
                        return Err(format!(
                            "xdg_popup {id} names {positioner}, which is no xdg_positioner"
                        ));
                    };
                    // Validate completeness here, where the protocol assigns
                    // `invalid_positioner`. The copied rules are resolved at
                    // initial configure, when the parent's current output
                    // position is known; the client may still reuse or destroy
                    // the positioner immediately after this request.
                    if rules.resolve().is_none() {
                        return self.fail_protocol_on(
                            wm_base,
                            XDG_WM_BASE_ERROR_INVALID_POSITIONER,
                            &format!(
                                "xdg_popup {id} was given an incomplete xdg_positioner {positioner}"
                            ),
                        );
                    }
                    self.insert(
                        id,
                        Object::XdgPopup {
                            xdg_surface: message.object,
                            parent: Some(parent_surface),
                            rules,
                            rect: None,
                            configure_sent: false,
                            grabbed: false,
                            mapped_once: false,
                        },
                    )?;
                    self.popups
                        .lock()
                        .map_err(|_| "popup registration lock poisoned".to_string())?
                        .insert(
                            surface,
                            PopupRegistration {
                                popup: id,
                                tracker: Arc::clone(&configure),
                                dismissed: false,
                            },
                        );
                    self.objects.insert(
                        message.object,
                        Object::XdgSurface {
                            surface,
                            wm_base,
                            role_object: Some(RoleObject::Popup(id)),
                            assigned: Some(RoleKind::Popup),
                            configure,
                            // Carried rather than cleared, for `get_toplevel`'s
                            // reason: this write-back says nothing about state
                            // it does not touch.
                            pending_geometry,
                        },
                    );
                    Ok(())
                }
                _ => Err(format!(
                    "unsupported xdg_surface request {}",
                    message.opcode
                )),
            },
            Object::Positioner(mut positioner) => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                // set_size
                1 => {
                    let width = args.i32()?;
                    let height = args.i32()?;
                    args.finish()?;
                    if width <= 0 || height <= 0 {
                        return self.fail_protocol(
                            XDG_POSITIONER_ERROR_INVALID_INPUT,
                            &format!(
                                "xdg_positioner {} size {width}x{height} is not positive",
                                message.object
                            ),
                        );
                    }
                    positioner.set_size(width, height);
                    self.objects
                        .insert(message.object, Object::Positioner(positioner));
                    Ok(())
                }
                // set_anchor_rect. A zero-area rectangle is ACCEPTED and names
                // a point; only a negative side is a mistake, which is the one
                // the protocol gives an error for.
                2 => {
                    let x = args.i32()?;
                    let y = args.i32()?;
                    let width = args.i32()?;
                    let height = args.i32()?;
                    args.finish()?;
                    if width < 0 || height < 0 {
                        return self.fail_protocol(
                            XDG_POSITIONER_ERROR_INVALID_INPUT,
                            &format!(
                                "xdg_positioner {} anchor rectangle {width}x{height} is negative",
                                message.object
                            ),
                        );
                    }
                    positioner.set_anchor_rect(PositionerRect {
                        x,
                        y,
                        width,
                        height,
                    });
                    self.objects
                        .insert(message.object, Object::Positioner(positioner));
                    Ok(())
                }
                // set_anchor
                3 => {
                    let anchor = args.u32()?;
                    args.finish()?;
                    let Some(anchor) = Anchor::from_wire(anchor) else {
                        return self.fail_protocol(
                            XDG_POSITIONER_ERROR_INVALID_INPUT,
                            &format!(
                                "xdg_positioner {} anchor {anchor} is not one of the nine",
                                message.object
                            ),
                        );
                    };
                    positioner.set_anchor(anchor);
                    self.objects
                        .insert(message.object, Object::Positioner(positioner));
                    Ok(())
                }
                // set_gravity
                4 => {
                    let gravity = args.u32()?;
                    args.finish()?;
                    let Some(gravity) = Gravity::from_wire(gravity) else {
                        return self.fail_protocol(
                            XDG_POSITIONER_ERROR_INVALID_INPUT,
                            &format!(
                                "xdg_positioner {} gravity {gravity} is not one of the nine",
                                message.object
                            ),
                        );
                    };
                    positioner.set_gravity(gravity);
                    self.objects
                        .insert(message.object, Object::Positioner(positioner));
                    Ok(())
                }
                // set_constraint_adjustment. Unknown bits remain harmless
                // permissions; the six version-1 bits are applied when the
                // popup is copied from this positioner.
                5 => {
                    let adjustment = args.u32()?;
                    args.finish()?;
                    positioner.set_constraint_adjustment(adjustment);
                    self.objects
                        .insert(message.object, Object::Positioner(positioner));
                    Ok(())
                }
                // set_offset
                6 => {
                    let x = args.i32()?;
                    let y = args.i32()?;
                    args.finish()?;
                    positioner.set_offset((x, y));
                    self.objects
                        .insert(message.object, Object::Positioner(positioner));
                    Ok(())
                }
                _ => Err(format!(
                    "unsupported xdg_positioner request {}",
                    message.opcode
                )),
            },
            Object::XdgPopup { xdg_surface, .. } => match message.opcode {
                0 => {
                    args.finish()?;
                    let Some(Object::XdgSurface {
                        surface, wm_base, ..
                    }) = self.objects.get(&xdg_surface).cloned()
                    else {
                        return Err(format!(
                            "xdg_popup {} lost xdg_surface {xdg_surface}",
                            message.object
                        ));
                    };
                    // The protocol's `not_the_topmost_popup`, which for a TREE
                    // is a popup with a live child: destroying it would leave a
                    // submenu hanging off a menu that has gone.
                    let child = self.objects.iter().find_map(|(id, object)| match object {
                        Object::XdgPopup { parent, .. } if *parent == Some(surface) => Some(*id),
                        _ => None,
                    });
                    if let Some(child) = child {
                        return self.fail_protocol_on(
                            wm_base,
                            XDG_WM_BASE_ERROR_NOT_THE_TOPMOST_POPUP,
                            &format!(
                                "xdg_popup {} is destroyed before xdg_popup {child}, which hangs off it",
                                message.object
                            ),
                        );
                    }
                    // FIRST, ahead of retiring the id. `remove_object`
                    // sends `wl_display.delete_id` on this socket, after which
                    // the client may bind the number to anything; the seat
                    // thread aims `popup_done` by this registration and holds
                    // `outbound` across the lookup, so dropping it here is what
                    // makes its presence proof that the id is still this
                    // popup's.
                    self.popups
                        .lock()
                        .map_err(|_| "popup registration lock poisoned".to_string())?
                        .remove(&surface);
                    self.remove_object(message.object)?;
                    // The seat's grab belongs to the OBJECT that took it, and
                    // the object is what just went: the wl_surface outlives
                    // it and may be given another xdg_popup, which would
                    // otherwise map holding a grab it never asked for. Not
                    // folded into `unmap_popup`, because that one is also the
                    // null attach — a take-down of the pixels alone, after
                    // which this popup is still the popup that grabbed.
                    self.release_popup_grab(surface)?;
                    self.unmap_popup(surface)?;
                    let Some(Object::XdgSurface {
                        role_object,
                        configure,
                        ..
                    }) = self.objects.get_mut(&xdg_surface)
                    else {
                        return Err(format!(
                            "xdg_popup {} lost xdg_surface {xdg_surface}",
                            message.object
                        ));
                    };
                    // The xdg_surface outlives its role object and may be given
                    // another, exactly as a destroyed toplevel leaves one — and
                    // the tracker is replaced for that reason rather than
                    // tidiness. One left initialised says the surface has
                    // already had its first configure, so the NEXT role would
                    // never be sent one and a client waiting on it hangs with
                    // no window.
                    *role_object = None;
                    *configure = Arc::new(Mutex::new(ConfigureTracker::new()));
                    Ok(())
                }
                // grab. Recorded, checked, and ACTED ON: the menu that
                // holds the seat's grab is the one the keyboard is pointed
                // at, and a press with none of the grabbing menus under it
                // closes them and is withheld from the surface beneath —
                // except from this client's own surfaces, which the protocol
                // gives it as normal for the length of its grab.
                1 => {
                    let seat = args.u32()?;
                    // The serial is read and not checked. It should name
                    // an input event, and td keeps no ledger of the INPUT
                    // serials it has issued — `next_serial` mints and
                    // forgets, where the configure serials the tracker holds
                    // are a different set. Refusing what cannot be verified
                    // would reject every honest client, so it is dropped and
                    // the gap recorded in DESIGN.md §3.
                    let _serial = args.u32()?;
                    args.finish()?;
                    if !matches!(self.objects.get(&seat), Some(Object::Seat { .. })) {
                        return Err(format!(
                            "xdg_popup {} grabbed with {seat}, which is no wl_seat",
                            message.object
                        ));
                    }
                    let Some(Object::XdgSurface {
                        surface, wm_base, ..
                    }) = self.objects.get(&xdg_surface).cloned()
                    else {
                        return Err(format!(
                            "xdg_popup {} lost xdg_surface {xdg_surface}",
                            message.object
                        ));
                    };
                    // "Tried to grab after being mapped" is the whole of
                    // `invalid_grab`, and it is a fact about the popup's LIFE
                    // rather than its state now — see `mapped_once`. Not the
                    // configure being answered, though: a toolkit asks for
                    // the grab on the press that opens the menu, long before
                    // it has painted one.
                    let Some(Object::XdgPopup {
                        parent,
                        mapped_once,
                        ..
                    }) = self.objects.get(&message.object)
                    else {
                        return Err(format!("xdg_popup {} is not a popup", message.object));
                    };
                    let (parent, mapped_once) = (*parent, *mapped_once);
                    if mapped_once {
                        return self.fail_protocol_on(
                            message.object,
                            XDG_POPUP_ERROR_INVALID_GRAB,
                            &format!("xdg_popup {} grabbed after being mapped", message.object),
                        );
                    }
                    // A grabbing popup hangs off a toplevel or off another
                    // GRABBING popup. Only ONE of the ways to fail that is an
                    // error: the protocol names one for a popup parent that
                    // took no grab, and answers every other unholdable parent
                    // with a dismissal — "if the parent is a grabbing popup
                    // which has already been dismissed, this popup will be
                    // immediately dismissed", and "if the compositor denies
                    // the grab, the popup will be immediately dismissed".
                    // Ending the connection where the protocol says to close
                    // a menu would be td being stricter than the thing it
                    // implements.
                    match parent.map_or(GrabParent::Gone, |parent| self.grab_parent(parent)) {
                        GrabParent::Holdable => {}
                        // Took no grab, so it cannot be nested under. This is
                        // the one the protocol raises an error for, and the
                        // code is `xdg_wm_base`'s rather than the popup's,
                        // which has none for it — so it goes to the shell
                        // object, as td's other wm_base errors do.
                        GrabParent::NotGrabbed => {
                            return self.fail_protocol_on(
                                wm_base,
                                XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT,
                                &format!(
                                    "xdg_popup {} grabbed on a popup that took no grab",
                                    message.object
                                ),
                            );
                        }
                        // Nothing up there can hold it, so the answer is this
                        // popup's own dismissal rather than the client's
                        // connection.
                        GrabParent::Gone => {
                            self.unmap_popup(surface)?;
                            return self.dismiss_popup(surface);
                        }
                    }
                    let Some(Object::XdgPopup { grabbed, .. }) =
                        self.objects.get_mut(&message.object)
                    else {
                        return Err(format!("xdg_popup {} is not a popup", message.object));
                    };
                    *grabbed = true;
                    // Two records of one fact, for two questions. The flag
                    // above is the SHELL's: whether this popup may be nested
                    // under, which the chain walk reads and which outlives an
                    // unmap because the object does. The scene's is the
                    // SEAT's: which mapped popup holds the keyboard, dropped
                    // wherever a popup leaves the screen. A menu that took
                    // itself down with a null attach still answers the walk
                    // and no longer holds the seat, and those are the right
                    // two answers rather than a drift between them.
                    //
                    // After the flag because the mutable borrow above has to
                    // end before the runtime lock is taken, and the order
                    // costs nothing either way: a poisoned lock ends this
                    // connection, and the only reader of the shell flag is
                    // this client's own thread.
                    self.runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?
                        .grab_popup(SurfaceKey {
                            client: self.id,
                            object: surface,
                        })
                }
                _ => Err(format!("unsupported xdg_popup request {}", message.opcode)),
            },
            Object::XdgToplevel {
                xdg_surface,
                decoration,
            } => match message.opcode {
                0 => {
                    args.finish()?;
                    // The decoration object outliving the thing it decorates is
                    // the protocol's own `orphaned`, and it is checked BEFORE
                    // anything is torn down: the client is being told its
                    // destroy order was wrong, so the toplevel it named must
                    // still be there to be named in the diagnostic.
                    if let Some(decoration) = decoration {
                        return self.fail_protocol_on(
                            decoration,
                            DECORATION_ERROR_ORPHANED,
                            &format!(
                                "xdg_toplevel {} destroyed before its decoration {decoration}",
                                message.object
                            ),
                        );
                    }
                    let Some(Object::XdgSurface {
                        surface,
                        wm_base,
                        assigned,
                        pending_geometry,
                        ..
                    }) = self.objects.get(&xdg_surface).cloned()
                    else {
                        return Err(format!(
                            "xdg_toplevel {} lost xdg_surface {xdg_surface}",
                            message.object
                        ));
                    };
                    self.unregister_surface(surface)?;
                    self.remove_object(message.object)?;
                    self.unmap_surface(surface)?;
                    // The title is this TOPLEVEL's, and unmapping the surface
                    // no longer drops one — a toplevel created on the same
                    // wl_surface next would inherit the name of the dead one.
                    self.runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?
                        .forget_toplevel_state(SurfaceKey {
                            client: self.id,
                            object: surface,
                        })?;
                    self.objects.insert(
                        xdg_surface,
                        Object::XdgSurface {
                            surface,
                            wm_base,
                            role_object: None,
                            // The ROLE outlives the role object: a second
                            // toplevel here is a client reusing the window it
                            // already measured, and a popup would be a
                            // different role on a surface that already has one.
                            assigned,
                            configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                            // Carried where the tracker is replaced: a geometry
                            // is the xdg_surface's for as long as the object
                            // lives, and this one is still here.
                            pending_geometry,
                        },
                    );
                    Ok(())
                }
                1 => {
                    let parent = args.u32()?;
                    args.finish()?;
                    self.set_local_parent(message.object, xdg_surface, parent)
                }
                // set_title. The title is retained for decoration; app_id
                // below is retained too, for the control report to address
                // windows by, and separately compared with the configured
                // readiness oracle.
                2 => {
                    let title = args.string()?;
                    args.finish()?;
                    let key = self.toplevel_key(message.object, xdg_surface)?;
                    self.runtime
                        .lock()
                        .map_err(poisoned("runtime lock poisoned"))?
                        .set_title(key, title)
                }
                3 => {
                    let app_id = args.string()?;
                    args.finish()?;
                    let key = self.toplevel_key(message.object, xdg_surface)?;
                    self.runtime
                        .lock()
                        .map_err(poisoned("runtime lock poisoned"))?
                        .set_application_id(key, &app_id)
                }
                7 | 8 => {
                    args.i32()?;
                    args.i32()?;
                    args.finish()
                }
                9 | 10 | 13 => args.finish(),
                // set_fullscreen and unset_fullscreen. The optional wl_output
                // names a preference td need not follow: it drives one
                // output. The layout decides whether the request is honoured,
                // and either way the protocol owes a configure: an honoured
                // request's is the layout change itself, so only a declined
                // one is asked for, and the client gets one, not two.
                11 | 12 => {
                    if message.opcode == 11 {
                        args.u32()?;
                    }
                    args.finish()?;
                    let key = self.toplevel_key(message.object, xdg_surface)?;
                    let honoured = self
                        .runtime
                        .lock()
                        .map_err(poisoned("runtime lock poisoned"))?
                        .client_fullscreen(key, message.opcode == 11)?;
                    if honoured {
                        return Ok(());
                    }
                    self.reconfigure_toplevel(message.object)
                }
                4 | 5 | 6 => Err(format!(
                    "interactive xdg_toplevel request {} is not supported",
                    message.opcode
                )),
                _ => Err(format!(
                    "unsupported xdg_toplevel request {}",
                    message.opcode
                )),
            },
            Object::DecorationManager => match message.opcode {
                0 => {
                    args.finish()?;
                    self.remove_object(message.object)
                }
                1 => {
                    let id = args.u32()?;
                    let toplevel = args.u32()?;
                    args.finish()?;
                    self.create_toplevel_decoration(id, toplevel)
                }
                _ => Err(format!(
                    "unsupported zxdg_decoration_manager_v1 request {}",
                    message.opcode
                )),
            },
            Object::ToplevelDecoration { toplevel } => match message.opcode {
                0 => {
                    args.finish()?;
                    self.forget_decoration(toplevel)?;
                    self.remove_object(message.object)
                }
                // set_mode. The client states a PREFERENCE and the compositor
                // answers with what it will actually do, which the protocol
                // says need not agree. td's answer never does depend on it, so
                // the mode is read for wire validity and to refuse a value the
                // enum does not define — a client that meant `server_side` and
                // sent 0 should hear about it rather than be told yes.
                1 => {
                    let mode = args.u32()?;
                    args.finish()?;
                    if mode != DECORATION_MODE_SERVER_SIDE && mode != DECORATION_MODE_CLIENT_SIDE {
                        return Err(format!(
                            "zxdg_toplevel_decoration_v1 {} asked for undefined mode {mode}",
                            message.object
                        ));
                    }
                    self.answer_decoration_mode(message.object, toplevel)
                }
                2 => {
                    args.finish()?;
                    self.answer_decoration_mode(message.object, toplevel)
                }
                _ => Err(format!(
                    "unsupported zxdg_toplevel_decoration_v1 request {}",
                    message.opcode
                )),
            },
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum DispatchOutcome {
    NeedInput,
    Disconnected,
}

fn dispatch_buffered(
    client: &mut Client,
    bytes: &mut Vec<u8>,
    fds: &mut VecDeque<RawFd>,
) -> Result<DispatchOutcome, String> {
    loop {
        let message = match wire::take(bytes) {
            Ok(Some(message)) => message,
            Ok(None) => return Ok(DispatchOutcome::NeedInput),
            Err(error) => {
                client.protocol_error(1, WL_DISPLAY_ERROR_IMPLEMENTATION, &error);
                return Err(error);
            }
        };
        let object = message.object;
        if let Err(error) = client.dispatch(message, fds) {
            let object = client.protocol_error_object.unwrap_or(object);
            client.protocol_error(object, client.protocol_error_code, &error);
            return Err(error);
        }
        if client.disconnected()? {
            return Ok(DispatchOutcome::Disconnected);
        }
    }
}

fn serve_client_with_access(
    stream: UnixStream,
    id: u64,
    runtime: Arc<Mutex<Runtime>>,
    keymap: KeymapFile,
    access: ClientAccess,
    deadline: WriteDeadline,
) -> Result<(), String> {
    let mut client =
        Client::new_with_access(id, stream, Arc::clone(&runtime), keymap, access, deadline)?;
    let subscription = match runtime.lock() {
        Ok(mut runtime) => match runtime.subscribe(id) {
            Ok(subscription) => subscription,
            Err(error) => {
                runtime.unregister_client_resources(id);
                return Err(error);
            }
        },
        Err(poisoned) => {
            poisoned.into_inner().unregister_client_resources(id);
            return Err("runtime lock poisoned".to_string());
        }
    };
    let (receiver, stop) = subscription.split();
    let keyboard_subscription = match runtime.lock() {
        Ok(mut runtime) => {
            // Lent for the life of the connection. A press the input path saw
            // is what takes a menu down now, and the runtime records that on
            // the thread that read the press — which needs this client's own
            // registrations, since the dispatch thread may be blocked.
            runtime.register_popups(id, Arc::clone(&client.popups));
            runtime.subscribe_seat_with_activity(
                id,
                Arc::clone(&client.keyboard_active),
                Arc::clone(&client.pointer_active),
                Arc::clone(&client.data_device_active),
            )
        }
        Err(poisoned) => {
            stop.stop();
            let mut runtime = poisoned.into_inner();
            runtime.unsubscribe(id);
            runtime.unregister_client_resources(id);
            return Err("runtime lock poisoned".into());
        }
    };
    let keyboard_subscription = match keyboard_subscription {
        Ok(subscription) => subscription,
        Err(error) => {
            stop.stop();
            if let Ok(mut runtime) = runtime.lock() {
                runtime.unsubscribe(id);
                runtime.unregister_popups(id);
                runtime.unregister_client_resources(id);
            }
            return Err(error);
        }
    };
    let (keyboard_receiver, keyboard_stop) = keyboard_subscription.split();
    let worker_stop = stop.clone();
    let worker_runtime = Arc::clone(&runtime);
    let configurations = Arc::clone(&client.configurations);
    let outbound = Arc::clone(&client.outbound);
    let worker_outbound = Arc::clone(&outbound);
    let configure_deletes = Arc::clone(&client.pending_deletes);
    let configure_buffers = Arc::clone(&client.buffers);
    let configure_thread = match thread::Builder::new()
        .name(format!("wayland-configure-{id}"))
        .spawn(move || {
            let result = configure_worker(
                receiver,
                worker_stop,
                worker_runtime,
                configurations,
                worker_outbound,
                id,
                configure_deletes,
                configure_buffers,
            );
            if let Err(error) = &result {
                eprintln!("td-compositor: client {id} configure: {error}");
                if let Ok(mut outbound) = outbound.lock() {
                    outbound.disconnect();
                }
            }
            result
        }) {
        Ok(worker) => worker,
        Err(error) => {
            stop.stop();
            keyboard_stop.stop();
            if let Ok(mut runtime) = runtime.lock() {
                runtime.unsubscribe(id);
                runtime.unsubscribe_keyboard(id);
                runtime.unregister_popups(id);
                runtime.unregister_client_resources(id);
            }
            return Err(format!("spawn Wayland configure worker {id}: {error}"));
        }
    };
    let worker_seat_stop = keyboard_stop.clone();
    let keyboards = Arc::clone(&client.keyboards);
    let pointers = Arc::clone(&client.pointers);
    let seat_popups = Arc::clone(&client.popups);
    let pointer_authority = Arc::clone(&client.pointer_authority);
    let pending_deletes = Arc::clone(&client.pending_deletes);
    let data_objects = Arc::clone(&client.data_objects);
    let foreign_imports = Arc::clone(&client.foreign_imports);
    let portal_managers = Arc::clone(&client.portal_managers);
    let outbound = Arc::clone(&client.outbound);
    let worker_outbound = Arc::clone(&outbound);
    let seat_thread = match thread::Builder::new()
        .name(format!("wayland-seat-{id}"))
        .spawn(move || {
            supervise_seat_worker(
                id,
                keyboard_receiver,
                worker_seat_stop,
                keyboards,
                pointers,
                seat_popups,
                pointer_authority,
                pending_deletes,
                data_objects,
                foreign_imports,
                portal_managers,
                worker_outbound,
            )
        }) {
        Ok(worker) => worker,
        Err(error) => {
            if let Ok(mut outbound) = client.outbound.lock() {
                outbound.disconnect();
            }
            stop.stop();
            keyboard_stop.stop();
            if let Ok(mut runtime) = runtime.lock() {
                runtime.unsubscribe(id);
                runtime.unsubscribe_keyboard(id);
                runtime.unregister_popups(id);
                runtime.unregister_client_resources(id);
            }
            let _ = configure_thread.join();
            return Err(format!("spawn Wayland seat worker {id}: {error}"));
        }
    };
    let mut bytes = Vec::with_capacity(64 * 1024);
    let mut incoming = [0u8; 64 * 1024];
    let mut fds: VecDeque<RawFd> = VecDeque::new();
    let outcome = loop {
        match dispatch_buffered(&mut client, &mut bytes, &mut fds) {
            Ok(DispatchOutcome::NeedInput) => {}
            Ok(DispatchOutcome::Disconnected) => break Ok(()),
            Err(error) => break Err(error),
        }
        if bytes.len() > MAX_CLIENT_BUFFER {
            break Err(format!(
                "client receive buffer exceeded {MAX_CLIENT_BUFFER} bytes"
            ));
        }
        let received = match sys::recv_with_fds(&client.stream, &mut incoming) {
            Ok(value) => value,
            Err(sys::ReceiveError::Disconnected) => break Ok(()),
            Err(sys::ReceiveError::TimedOut) => match access {
                ClientAccess::Public => {
                    break Err("recvmsg: unexpected Wayland receive timeout".into())
                }
                ClientAccess::Portal => {
                    break Err("private portal Wayland client inactivity timeout".into())
                }
            },
            Err(sys::ReceiveError::Failure(error)) => break Err(error),
        };
        if received.count == 0 {
            break Ok(());
        }
        let Some(received_bytes) = incoming.get(..received.count) else {
            break Err("recvmsg byte count escaped input buffer".to_string());
        };
        bytes.extend_from_slice(received_bytes);
        fds.extend(received.fds);
        if fds.len() > MAX_PENDING_FDS {
            break Err(format!(
                "client queued more than {MAX_PENDING_FDS} descriptors"
            ));
        }
    };
    let raw: Vec<RawFd> = fds.into_iter().collect();
    sys::discard_received(&raw);
    let _ = client.stream.shutdown(Shutdown::Both);
    stop.stop();
    keyboard_stop.stop();
    let cleanup = match runtime.lock() {
        Ok(mut runtime) => {
            let selection = runtime.clear_client_selection(id);
            let cleanup = runtime.remove_client(id);
            runtime.unsubscribe(id);
            runtime.unsubscribe_keyboard(id);
            runtime.unregister_popups(id);
            match (selection, cleanup) {
                (Ok(()), result) | (result, Ok(())) => result,
                (Err(selection), Err(cleanup)) => Err(format!(
                    "clear departing selection: {selection}; remove client: {cleanup}"
                )),
            }
        }
        Err(_) => Err("runtime lock poisoned".to_string()),
    };
    let joined = configure_thread
        .join()
        .map_err(|_| format!("Wayland configure worker {id} panicked"))
        .and_then(|result| result);
    let seat_joined = seat_thread
        .join()
        .map_err(|_| format!("Wayland seat worker {id} panicked"))
        .and_then(|result| result);
    let mut errors = Vec::new();
    for result in [outcome, cleanup, joined, seat_joined] {
        if let Err(error) = result {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
fn serve_client(
    stream: UnixStream,
    id: u64,
    runtime: Arc<Mutex<Runtime>>,
    keymap: KeymapFile,
) -> Result<(), String> {
    let deadline = WriteDeadline::for_access(ClientAccess::Public);
    serve_client_with_access(stream, id, runtime, keymap, ClientAccess::Public, deadline)
}

fn keymap_directory(path: &Path) -> Result<&Path, String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("Wayland socket {} has no parent directory", path.display()))?;
    Ok(parent)
}

/// The readiness line the boot oracle greps. Where it WRITES is a parameter,
/// the shape `term_selftest` and `probe_to` already use: a helper returning a
/// String leaves the emit untested, so the bytes could be pinned here and a
/// different line reach the console.
fn announce(out: &mut impl Write, path: &Path) -> Result<(), String> {
    writeln!(out, "TD-WAYLAND-READY socket={}", path.display())
        .map_err(|e| format!("write Wayland ready marker: {e}"))?;
    out.flush()
        .map_err(|e| format!("flush Wayland ready marker: {e}"))
}

fn valid_expected_app_id(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.len() <= 128
        && app_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_content_rgb(text: &str) -> Result<[u8; 3], String> {
    if text.len() != 6
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(
            "expected application content RGB must be six lowercase hexadecimal digits".to_string(),
        );
    }
    let red = text
        .get(0..2)
        .ok_or_else(|| "application content RGB lacks red".to_string())?;
    let green = text
        .get(2..4)
        .ok_or_else(|| "application content RGB lacks green".to_string())?;
    let blue = text
        .get(4..6)
        .ok_or_else(|| "application content RGB lacks blue".to_string())?;
    Ok([
        u8::from_str_radix(red, 16)
            .map_err(|error| format!("parse application content red: {error}"))?,
        u8::from_str_radix(green, 16)
            .map_err(|error| format!("parse application content green: {error}"))?,
        u8::from_str_radix(blue, 16)
            .map_err(|error| format!("parse application content blue: {error}"))?,
    ])
}

fn content_rgb_text(rgb: [u8; 3]) -> String {
    let [red, green, blue] = rgb;
    format!("{red:02x}{green:02x}{blue:02x}")
}

const MAX_APPLICATION_EVIDENCE_BYTES: usize = 1_024;
const APPLICATION_EVIDENCE_TIMEOUT: Duration = Duration::from_secs(5);
const APPLICATION_GENERATION_BYTES: usize = 16;

fn valid_application_generation(generation: &str) -> bool {
    generation.len() == APPLICATION_GENERATION_BYTES * 2
        && generation
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn application_generation() -> Result<String, String> {
    let mut bytes = [0_u8; APPLICATION_GENERATION_BYTES];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|error| format!("read application generation randomness: {error}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn application_evidence_line(
    evidence: &ApplicationEvidence,
    generation: &str,
) -> Result<String, String> {
    if !valid_expected_app_id(&evidence.app_id) {
        return Err("application evidence contains an invalid identity token".to_string());
    }
    if !valid_application_generation(generation) {
        return Err("application evidence contains an invalid compositor generation".to_string());
    }
    if !evidence
        .content_pixels
        .iter()
        .all(|count| (MIN_APPLICATION_CONTENT_PIXELS..=MAX_APPLICATION_PIXEL_SCAN).contains(count))
    {
        return Err("application evidence content-pixel count is outside its bound".to_string());
    }
    let [content_rgb_a, content_rgb_b] = evidence.content_rgbs;
    let [content_pixels_a, content_pixels_b] = evidence.content_pixels;
    let resources = evidence.resources;
    Ok(format!(
        "TD-APPLICATION-CONTENT-READY app-id={} generation={} content-rgb-a={} content-rgb-b={} content-pixels-a={} content-pixels-b={} objects={} shm-pools={} shm-bytes={} callbacks={} cached-commits={} deferred-events={} deferred-bytes={} copied-shm-bytes={} copied-buffers={}\n",
        evidence.app_id,
        generation,
        content_rgb_text(content_rgb_a),
        content_rgb_text(content_rgb_b),
        content_pixels_a,
        content_pixels_b,
        resources.objects,
        resources.shm_pools,
        resources.shm_bytes,
        resources.frame_callbacks,
        resources.cached_commits,
        resources.deferred_events,
        resources.deferred_bytes,
        resources.copied_shm_bytes,
        resources.copied_buffers,
    ))
}

fn parse_evidence_field<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    name: &str,
) -> Result<&'a str, String> {
    fields
        .next()
        .and_then(|field| field.strip_prefix(name))
        .ok_or_else(|| format!("application evidence lacks {name}"))
}

fn parse_evidence_usize<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    name: &str,
) -> Result<usize, String> {
    parse_evidence_field(fields, name)?
        .parse::<usize>()
        .map_err(|error| format!("application evidence has invalid {name}: {error}"))
}

fn parse_application_evidence(
    line: &str,
    expected_app_id: &str,
    expected_content_rgb_a: &str,
    expected_content_rgb_b: &str,
) -> Result<ClientResourceSnapshot, String> {
    let expected_content_rgbs = [
        parse_content_rgb(expected_content_rgb_a)?,
        parse_content_rgb(expected_content_rgb_b)?,
    ];
    let [expected_rgb_a, expected_rgb_b] = expected_content_rgbs;
    let Some(body) = line.strip_suffix('\n') else {
        return Err("application evidence is not exactly one newline-terminated line".to_string());
    };
    if body.contains(['\n', '\r']) {
        return Err("application evidence is not exactly one newline-terminated line".to_string());
    }
    let mut fields = body.split_ascii_whitespace();
    if fields.next() != Some("TD-APPLICATION-CONTENT-READY") {
        return Err("application evidence has the wrong marker".to_string());
    }
    let app_id = parse_evidence_field(&mut fields, "app-id=")?;
    let generation = parse_evidence_field(&mut fields, "generation=")?;
    if !valid_application_generation(generation) {
        return Err("application evidence has an invalid compositor generation".to_string());
    }
    let observed_content_rgb_a = parse_evidence_field(&mut fields, "content-rgb-a=")?;
    let observed_content_rgb_b = parse_evidence_field(&mut fields, "content-rgb-b=")?;
    let content_rgbs = [
        parse_content_rgb(observed_content_rgb_a)?,
        parse_content_rgb(observed_content_rgb_b)?,
    ];
    if app_id != expected_app_id || content_rgbs != expected_content_rgbs {
        return Err(format!(
            "application evidence names app-id={app_id:?} content colors \
             {observed_content_rgb_a:?}/{observed_content_rgb_b:?}, expected \
             {expected_app_id:?} and {:?}/{:?}",
            content_rgb_text(expected_rgb_a),
            content_rgb_text(expected_rgb_b),
        ));
    }
    let content_pixels = [
        parse_evidence_usize(&mut fields, "content-pixels-a=")?,
        parse_evidence_usize(&mut fields, "content-pixels-b=")?,
    ];
    if !content_pixels
        .iter()
        .all(|count| (MIN_APPLICATION_CONTENT_PIXELS..=MAX_APPLICATION_PIXEL_SCAN).contains(count))
    {
        return Err("application evidence content-pixel count is outside its bound".to_string());
    }
    let resources = ClientResourceSnapshot {
        objects: parse_evidence_usize(&mut fields, "objects=")?,
        shm_pools: parse_evidence_usize(&mut fields, "shm-pools=")?,
        shm_bytes: parse_evidence_usize(&mut fields, "shm-bytes=")?,
        frame_callbacks: parse_evidence_usize(&mut fields, "callbacks=")?,
        cached_commits: parse_evidence_usize(&mut fields, "cached-commits=")?,
        deferred_events: parse_evidence_usize(&mut fields, "deferred-events=")?,
        deferred_bytes: parse_evidence_usize(&mut fields, "deferred-bytes=")?,
        copied_shm_bytes: parse_evidence_usize(&mut fields, "copied-shm-bytes=")?,
        copied_buffers: parse_evidence_usize(&mut fields, "copied-buffers=")?,
    };
    if fields.next().is_some() {
        return Err("application evidence contains trailing fields".to_string());
    }
    if resources.objects == 0 || resources.objects > MAX_OBJECTS {
        return Err("application evidence object high-water is outside its bound".to_string());
    }
    if resources.shm_pools == 0 || resources.shm_pools > MAX_CLIENT_SHM_POOLS {
        return Err("application evidence shm-pool high-water is outside its bound".to_string());
    }
    if resources.shm_bytes == 0 || resources.shm_bytes > MAX_CLIENT_SHM_BYTES {
        return Err("application evidence shm-byte high-water is outside its bound".to_string());
    }
    if resources.frame_callbacks > MAX_PENDING_FRAME_CALLBACKS
        || resources.cached_commits > MAX_CACHED_SUBSURFACE_COMMITS
        || resources.deferred_events > MAX_DEFERRED_EVENTS
        || resources.deferred_bytes > MAX_DEFERRED_EVENT_BYTES
        || resources.copied_shm_bytes == 0
        || resources.copied_shm_bytes > MAX_CLIENT_SURFACE_BYTES
        || resources.copied_buffers == 0
        || resources.copied_buffers > MAX_OBJECTS
    {
        return Err("application evidence resource high-water exceeds its bound".to_string());
    }
    Ok(resources)
}

fn announce_application_ready(
    out: &mut impl Write,
    app_id: &str,
    content_rgbs: [[u8; 3]; 2],
    path: &Path,
) -> Result<(), String> {
    let [content_rgb_a, content_rgb_b] = content_rgbs;
    writeln!(
        out,
        "TD-APPLICATION-WINDOW-READY app-id={app_id} content-rgb-a={} \
         content-rgb-b={} socket={}",
        content_rgb_text(content_rgb_a),
        content_rgb_text(content_rgb_b),
        path.display()
    )
    .map_err(|error| format!("write application-window ready marker: {error}"))?;
    out.flush()
        .map_err(|error| format!("flush application-window ready marker: {error}"))
}

fn announce_application_cursor(
    out: &mut impl Write,
    evidence: &ApplicationCursorEvidence,
) -> Result<(), String> {
    if !valid_expected_app_id(&evidence.app_id) {
        return Err("application cursor evidence contains an invalid identity token".to_string());
    }
    if evidence.width == 0
        || evidence.height == 0
        || evidence.width > MAX_CURSOR_DIMENSION
        || evidence.height > MAX_CURSOR_DIMENSION
    {
        return Err("application cursor evidence dimensions are outside their bound".to_string());
    }
    writeln!(
        out,
        "TD-APPLICATION-CURSOR-READY app-id={} width={} height={}",
        evidence.app_id, evidence.width, evidence.height,
    )
    .map_err(|error| format!("write application cursor marker: {error}"))?;
    out.flush()
        .map_err(|error| format!("flush application cursor marker: {error}"))
}

pub(crate) struct ApplicationObserver {
    pub content_wake: SyncSender<ApplicationEvidence>,
    pub cursor_wake: SyncSender<ApplicationCursorEvidence>,
    pub content_rgbs: [[u8; 3]; 2],
    pub connection_live: Arc<AtomicBool>,
}

/// Start the one-shot publisher before clients can connect. Its socket is
/// deliberately absent until Runtime reports a matching mapped toplevel.
pub fn watch_application(
    path: &Path,
    app_id: &str,
    content_rgb_a: &str,
    content_rgb_b: &str,
    policy: SocketPolicy,
) -> Result<ApplicationObserver, String> {
    if !valid_expected_app_id(app_id) {
        return Err(
            "expected application app id must be 1..=128 ASCII letters, digits, dots, underscores, or hyphens"
                .into(),
        );
    }
    let content_rgbs = [
        parse_content_rgb(content_rgb_a)?,
        parse_content_rgb(content_rgb_b)?,
    ];
    let [parsed_rgb_a, parsed_rgb_b] = content_rgbs;
    if parsed_rgb_a == parsed_rgb_b {
        return Err("application content colors must be distinct".to_string());
    }
    socket::remove_stale(path, "application-window readiness")?;
    let path = path.to_path_buf();
    let app_id = app_id.to_string();
    let cursor_app_id = app_id.clone();
    let generation = application_generation()?;
    let (wake, receiver) = mpsc::sync_channel::<ApplicationEvidence>(1);
    let (cursor_wake, cursor_receiver) = mpsc::sync_channel::<ApplicationCursorEvidence>(1);
    let connection_live = Arc::new(AtomicBool::new(false));
    let publisher_live = Arc::clone(&connection_live);
    thread::Builder::new()
        .name("application-client-cursor".into())
        .spawn(move || {
            let evidence = match cursor_receiver.recv() {
                Ok(evidence) => evidence,
                Err(_) => return,
            };
            if evidence.app_id != cursor_app_id {
                eprintln!("td-compositor: application cursor identity changed before publication");
                std::process::exit(1);
            }
            if let Err(error) =
                announce_application_cursor(&mut std::io::stdout().lock(), &evidence)
            {
                eprintln!("td-compositor: application cursor readiness: {error}");
                std::process::exit(1);
            }
        })
        .map_err(|error| format!("spawn application cursor observer: {error}"))?;
    thread::Builder::new()
        .name("application-window-ready".into())
        .spawn(move || {
            let evidence = match receiver.recv() {
                Ok(evidence) => evidence,
                Err(_) => return,
            };
            if evidence.app_id != app_id || evidence.content_rgbs != content_rgbs {
                eprintln!(
                    "td-compositor: application readiness identity changed before publication"
                );
                std::process::exit(1);
            }
            let answer = match application_evidence_line(&evidence, &generation) {
                Ok(answer) => answer.into_bytes(),
                Err(error) => {
                    eprintln!("td-compositor: application readiness: {error}");
                    std::process::exit(1);
                }
            };
            match socket::publish_while(&path, "application-ready", answer, publisher_live, policy)
            {
                Ok(published) => {
                    if let Err(error) = announce_application_ready(
                        &mut std::io::stdout().lock(),
                        &app_id,
                        content_rgbs,
                        &path,
                    ) {
                        eprintln!("td-compositor: {error}");
                    }
                    // The accept-loop thread owns the listener but not this
                    // unlink guard. Keep it for the compositor's lifetime even
                    // when stdout disappeared after the socket became live.
                    let _published = published;
                    loop {
                        thread::park();
                    }
                }
                Err(error) => {
                    eprintln!("td-compositor: application readiness: {error}");
                    // Runtime has spent its one wake. Restarting the compositor
                    // is the only way to reconstruct that one-shot state, and
                    // td-svc already supervises it with restart=always.
                    std::process::exit(1);
                }
            }
        })
        .map_err(|error| format!("spawn application-window observer: {error}"))?;
    Ok(ApplicationObserver {
        content_wake: wake,
        cursor_wake,
        content_rgbs,
        connection_live,
    })
}

pub(crate) fn bind_listener(
    path: &Path,
    label: &str,
    policy: SocketPolicy,
) -> Result<UnixListener, String> {
    socket::remove_stale(path, label)?;
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("bind {label} socket {}: {e}", path.display()))?;
    fs::set_permissions(path, Permissions::from_mode(policy.mode()))
        .map_err(|e| format!("chmod {label} socket {}: {e}", path.display()))?;
    Ok(listener)
}

fn start_wayland_channels<T, B, S, W>(
    path: &Path,
    portal_path: &Path,
    out: &mut W,
    mut bind: B,
    start_private: S,
) -> Result<T, String>
where
    B: FnMut(&Path, &'static str) -> Result<T, String>,
    S: FnOnce(T) -> Result<(), String>,
    W: Write,
{
    // The public socket is td-svc's readiness probe. Bind the private socket
    // first so a successful public connect implies that both endpoints exist.
    let portal_listener = bind(portal_path, "private portal Wayland")?;
    let listener = bind(path, "Wayland")?;
    start_private(portal_listener)?;
    announce(out, path)?;
    Ok(listener)
}

fn require_portal_peer(uid: u32) -> Result<(), String> {
    if uid == PORTAL_UID {
        Ok(())
    } else {
        Err(format!("reject peer uid {uid}, expected {PORTAL_UID}"))
    }
}

fn prepare_client_stream(
    stream: UnixStream,
    access: ClientAccess,
    portal_timeout: Duration,
    policy: SocketPolicy,
) -> Result<UnixStream, String> {
    if access == ClientAccess::Public {
        policy.admit(&stream)?;
        return Ok(stream);
    }
    let uid = sys::peer_uid(&stream)?;
    require_portal_peer(uid)?;
    set_portal_read_timeout(&stream, portal_timeout)?;
    Ok(stream)
}

/// Only the read side: the send side of every client socket belongs to its
/// `Outbound`, whose deadline for the portal is this same timeout.
fn set_portal_read_timeout(stream: &UnixStream, timeout: Duration) -> Result<(), String> {
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("set private portal client read timeout: {error}"))
}

#[derive(Default)]
struct RejectionBudget {
    last_report: Option<Instant>,
    pending: u64,
}

impl RejectionBudget {
    fn take_report(&mut self, now: Instant) -> Option<u64> {
        self.pending = self.pending.saturating_add(1);
        if self
            .last_report
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_report = Some(now);
        Some(std::mem::take(&mut self.pending))
    }
}

fn accept_clients(
    listener: UnixListener,
    channel: &'static str,
    access: ClientAccess,
    runtime: Arc<Mutex<Runtime>>,
    keymap: KeymapFile,
    policy: SocketPolicy,
    protected: bool,
) -> Result<(), String> {
    let mut rejections = RejectionBudget::default();
    for connection in listener.incoming() {
        let stream = connection.map_err(|e| format!("accept {channel} client: {e}"))?;
        let stream = match prepare_client_stream(stream, access, PORTAL_CLIENT_IO_TIMEOUT, policy) {
            Ok(stream) => stream,
            Err(error) => {
                if let Some(count) = rejections.take_report(Instant::now()) {
                    eprintln!("td-compositor: {channel}: {count} rejected connection(s): {error}");
                }
                continue;
            }
        };
        let permit = match ClientPermit::acquire(access) {
            Ok(permit) => permit,
            Err(error) => {
                eprintln!("td-compositor: {channel}: {error}");
                continue;
            }
        };
        let id = allocate_client_id(&NEXT_CLIENT)?;
        let runtime = Arc::clone(&runtime);
        let keymap = keymap.shared();
        thread::Builder::new()
            .name(format!("wayland-client-{id}"))
            .spawn(move || {
                let _permit = permit;
                let deadline = WriteDeadline::for_access(access);
                if protected {
                    let admitted = runtime
                        .lock()
                        .ok()
                        .and_then(|mut rt| rt.protect_desktop().ok());
                    if admitted.is_none() {
                        return;
                    }
                }
                let result = serve_client_with_access(
                    stream,
                    id,
                    Arc::clone(&runtime),
                    keymap,
                    access,
                    deadline,
                );
                if protected {
                    if let Ok(mut rt) = runtime.lock() {
                        if result.is_ok()
                            || (rt.clear_client_selection(id).is_ok()
                                && rt.remove_client(id).is_ok())
                        {
                            rt.unprotect_desktop();
                        }
                    }
                }
                if let Err(error) = result {
                    eprintln!("td-compositor: {channel} client {id}: {error}");
                }
            })
            .map_err(|e| format!("spawn {channel} client {id}: {e}"))?;
    }
    Ok(())
}

pub fn serve(
    path: &Path,
    portal_path: &Path,
    runtime: Arc<Mutex<Runtime>>,
    policy: SocketPolicy,
) -> Result<(), String> {
    let keymap_dir = keymap_directory(path)?.to_path_buf();
    let keymap = keymap_file(&keymap_dir)?;
    if policy == SocketPolicy::ApplicationSession {
        let protected = bind_listener(
            &path.with_file_name("wayland-protected"),
            "protected Wayland",
            SocketPolicy::HumanSession,
        )?;
        let secure_runtime = Arc::clone(&runtime);
        let secure_keymap = keymap.shared();
        thread::Builder::new()
            .spawn(move || {
                if let Err(error) = accept_clients(
                    protected,
                    "protected Wayland",
                    ClientAccess::Public,
                    secure_runtime,
                    secure_keymap,
                    SocketPolicy::HumanSession,
                    true,
                ) {
                    eprintln!("td-compositor: {error}");
                }
            })
            .map_err(|_| "could not start protected display listener")?;
        if std::fs::File::open("/proc/cmdline").is_ok_and(crate::desktop::installed_boot) {
            crate::desktop::start(&path.with_file_name("desktop"), Arc::clone(&runtime))?;
        }
    }
    let portal_runtime = Arc::clone(&runtime);
    let portal_keymap = keymap.shared();
    let listener = start_wayland_channels(
        path,
        portal_path,
        &mut std::io::stdout().lock(),
        |path, label| bind_listener(path, label, policy),
        move |portal_listener| {
            thread::Builder::new()
                .name("portal-wayland-accept".into())
                .spawn(move || {
                    if let Err(error) = accept_clients(
                        portal_listener,
                        "private portal Wayland",
                        ClientAccess::Portal,
                        portal_runtime,
                        portal_keymap,
                        policy,
                        false,
                    ) {
                        eprintln!("td-compositor: {error}");
                        std::process::exit(1);
                    }
                })
                .map(|_| ())
                .map_err(|e| format!("spawn private portal Wayland accept loop: {e}"))
        },
    )?;
    accept_clients(
        listener,
        "Wayland",
        ClientAccess::Public,
        runtime,
        keymap,
        policy,
        false,
    )
}

/// Hardware-free startup shares ordinary public-client admission, dispatch,
/// configure workers, seat delivery, buffer ingestion and rendering.
pub(crate) fn serve_headless(
    listener: UnixListener,
    directory: &Path,
    runtime: Arc<Mutex<Runtime>>,
    ended: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let keymap = keymap_file(directory)?;
    let completion = crate::headless::Completion::new(ended, "Wayland");
    thread::Builder::new()
        .name("td-wl-accept".into())
        .spawn(move || {
            let result = accept_clients(
                listener,
                "headless Wayland",
                ClientAccess::Public,
                runtime,
                keymap,
                SocketPolicy::Private,
                false,
            )
            .and_then(|()| Err("headless Wayland listener retired".into()));
            completion.report(result);
        })
        .map(|_| ())
        .map_err(|error| format!("start headless Wayland listener: {error}"))
}

pub fn probe(path: &Path) -> Result<(), String> {
    UnixStream::connect(path)
        .map(|_| ())
        .map_err(|e| format!("connect Wayland socket {}: {e}", path.display()))
}

fn application_remaining(deadline: Instant) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("application evidence probe exceeded its deadline".to_string());
    }
    Ok(remaining)
}

fn connect_application_within(path: &Path, deadline: Instant) -> Result<UnixStream, String> {
    let target = path.to_path_buf();
    connect_application_with(
        format!("application-window readiness socket {}", path.display()),
        deadline,
        move || UnixStream::connect(target),
    )
}

fn connect_application_with<F>(
    label: String,
    deadline: Instant,
    connect: F,
) -> Result<UnixStream, String>
where
    F: FnOnce() -> std::io::Result<UnixStream> + Send + 'static,
{
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("application-probe-connect".into())
        .spawn(move || {
            let _ = send.send(connect());
        })
        .map_err(|error| format!("start bounded application evidence connect: {error}"))?;
    match receive.recv_timeout(application_remaining(deadline)?) {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(format!("connect {label}: {error}")),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("connect {label}: deadline exceeded")),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("application evidence connect worker stopped without an answer".to_string())
        }
    }
}

fn read_application_evidence(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 256];
    loop {
        stream
            .set_read_timeout(Some(application_remaining(deadline)?))
            .map_err(|error| format!("set application evidence read timeout: {error}"))?;
        let count = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("read application evidence: deadline exceeded".to_string());
            }
            Err(error) => return Err(format!("read application evidence: {error}")),
        };
        let read = chunk
            .get(..count)
            .ok_or_else(|| "application evidence read escaped its buffer".to_string())?;
        bytes.extend_from_slice(read);
        if bytes.len() > MAX_APPLICATION_EVIDENCE_BYTES {
            return Err(format!(
                "application evidence exceeds {MAX_APPLICATION_EVIDENCE_BYTES} bytes"
            ));
        }
    }
    Ok(bytes)
}

pub fn probe_application(
    path: &Path,
    expected_app_id: &str,
    expected_content_rgb_a: &str,
    expected_content_rgb_b: &str,
) -> Result<String, String> {
    if !valid_expected_app_id(expected_app_id) {
        return Err("probe application identity token is invalid".to_string());
    }
    let expected_content_rgbs = [
        parse_content_rgb(expected_content_rgb_a)?,
        parse_content_rgb(expected_content_rgb_b)?,
    ];
    let [parsed_rgb_a, parsed_rgb_b] = expected_content_rgbs;
    if parsed_rgb_a == parsed_rgb_b {
        return Err("probe application content colors must be distinct".to_string());
    }
    let deadline = Instant::now()
        .checked_add(APPLICATION_EVIDENCE_TIMEOUT)
        .ok_or_else(|| "application evidence deadline overflow".to_string())?;
    let mut stream = connect_application_within(path, deadline)?;
    let bytes = read_application_evidence(&mut stream, deadline)?;
    if bytes.is_empty() {
        return Err(
            "application readiness was withdrawn after its Wayland client departed".to_string(),
        );
    }
    let line = String::from_utf8(bytes)
        .map_err(|error| format!("application evidence is not UTF-8: {error}"))?;
    parse_application_evidence(
        &line,
        expected_app_id,
        expected_content_rgb_a,
        expected_content_rgb_b,
    )?;
    Ok(line)
}

#[cfg(test)]
mod tests {
    impl Client {
        /// Decide and apply one surface's own commit under a lock the test
        /// already holds, without the subsurface parent half.
        fn commit_surface_with_runtime(
            &mut self,
            id: u32,
            mut state: SurfaceState,
            runtime: &mut Runtime,
        ) -> Result<(), String> {
            let commit = PendingCommit {
                buffer: state.pending_buffer.take(),
                input_region: state.pending_input_region.take(),
                opaque_region: state.pending_opaque_region.take(),
                frame_callbacks: std::mem::take(&mut state.frame_callbacks),
                damage: std::mem::take(&mut state.pending_damage),
            };
            let mut steps = Vec::new();
            self.build_surface_commit(id, state, commit, runtime, &mut steps)?;
            self.apply_test_steps(steps, runtime)
        }

        /// Decide and apply a synchronized child's cached commit alone.
        fn apply_cached_subsurface_with_runtime(
            &mut self,
            surface: u32,
            runtime: &mut Runtime,
        ) -> Result<bool, String> {
            let mut steps = Vec::new();
            let applied = self.build_cached_subsurface(surface, runtime, &mut steps)?;
            self.apply_test_steps(steps, runtime)?;
            Ok(applied)
        }

        fn apply_test_steps(
            &mut self,
            mut steps: Vec<CommitStep>,
            runtime: &mut Runtime,
        ) -> Result<(), String> {
            let client = self.id;
            crate::commit::apply(runtime, client, &mut steps, &mut |effect| {
                self.take_commit_effect(effect)
            })
        }
    }

    #[test]
    fn connection_rejection_diagnostics_bound_a_flood_and_count_suppressed_errors() {
        let start = Instant::now();
        let mut budget = RejectionBudget::default();
        assert_eq!(budget.take_report(start), Some(1));
        for _ in 0..1000 {
            assert_eq!(budget.take_report(start), None);
        }
        assert_eq!(budget.take_report(start + Duration::from_secs(59)), None);
        assert_eq!(
            budget.take_report(start + Duration::from_secs(60)),
            Some(1002)
        );
        assert_eq!(budget.take_report(start + Duration::from_secs(61)), None);
        assert_eq!(
            budget.take_report(start + Duration::from_secs(120)),
            Some(2)
        );
    }

    /// The bytes the boot oracle greps, taken from the EMIT rather than from
    /// a string beside it — including the newline `println!` added for free.
    #[test]
    fn the_ready_marker_is_one_line_with_its_socket() {
        let mut out = Vec::new();
        super::announce(&mut out, std::path::Path::new("/run/user/1000/wayland-0")).unwrap();
        assert_eq!(out, b"TD-WAYLAND-READY socket=/run/user/1000/wayland-0\n");
    }

    #[test]
    fn private_then_public_bind_and_accept_precede_readiness() {
        use std::cell::RefCell;

        struct EventWriter<'a>(&'a RefCell<Vec<&'static str>>);

        impl std::io::Write for EventWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let mut events = self.0.borrow_mut();
                if events.last() != Some(&"announce") {
                    events.push("announce");
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let directory = test_directory("dual-wayland-listener");
        let public = directory.join("wayland-0");
        let private = directory.join("td-portal-wayland-0");
        let events = RefCell::new(Vec::new());
        let mut private_listener = None;
        let public_listener = super::start_wayland_channels(
            &public,
            &private,
            &mut EventWriter(&events),
            |path, label| {
                events.borrow_mut().push(match label {
                    "private portal Wayland" => "bind-private",
                    "Wayland" => "bind-public",
                    _ => "bind-unknown",
                });
                super::bind_listener(path, label, SocketPolicy::Private)
            },
            |listener| {
                events.borrow_mut().push("start-private");
                private_listener = Some(listener);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            events.into_inner(),
            ["bind-private", "bind-public", "start-private", "announce"]
        );
        assert_eq!(
            fs::metadata(&public).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _public_peer = UnixStream::connect(&public).unwrap();
        let _private_peer = UnixStream::connect(&private).unwrap();
        drop(public_listener);
        drop(private_listener);
        fs::remove_file(public).unwrap();
        fs::remove_file(private).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    use super::*;
    use crate::bar::BAR_HEIGHT;
    use crate::framebuffer::Framebuffer;
    use crate::keyboard::{KeyInput, KeyState, ModifierState, RoutedKeyboardEvent, MOD_LOGO};
    use crate::layout::{Command, Direction, Layout};
    use crate::pointer::{PointerButtonInput, PointerButtonState, PointerScroll, PointerTarget};
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    impl Outbound {
        fn for_test(stream: UnixStream) -> Outbound {
            Outbound::new(stream, WriteDeadline::for_access(ClientAccess::Public)).unwrap()
        }
    }

    fn test_directory(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "td-{label}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    const APPLICATION_CONTENT_RGB_A_TEXT: &str = "ff00ff";
    const APPLICATION_CONTENT_RGB_B_TEXT: &str = "00ff00";
    const APPLICATION_CONTENT_RGBS: [[u8; 3]; 2] = [[0xff, 0x00, 0xff], [0x00, 0xff, 0x00]];
    const APPLICATION_GENERATION: &str = "0123456789abcdef0123456789abcdef";

    fn application_evidence(app_id: &str) -> ApplicationEvidence {
        ApplicationEvidence {
            app_id: app_id.to_string(),
            content_rgbs: APPLICATION_CONTENT_RGBS,
            content_pixels: [8_000, 9_000],
            resources: ClientResourceSnapshot {
                objects: 41,
                shm_pools: 5,
                shm_bytes: 20 * 1024 * 1024,
                frame_callbacks: 12,
                cached_commits: 3,
                deferred_events: 9,
                deferred_bytes: 512,
                copied_shm_bytes: 4 * 1024 * 1024,
                copied_buffers: 3,
            },
        }
    }

    #[test]
    fn application_socket_is_absent_until_the_one_shot_wakes() {
        let directory = test_directory("application-window-ready");
        let path = directory.join("ready");
        let app_id = "org.mozilla.firefox";
        let observer = watch_application(
            &path,
            app_id,
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
            SocketPolicy::Private,
        )
        .unwrap();
        assert_eq!(observer.content_rgbs, APPLICATION_CONTENT_RGBS);
        assert!(!path.exists());
        assert!(probe_application(
            &path,
            app_id,
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .is_err());

        observer.connection_live.store(true, Ordering::Release);
        observer
            .content_wake
            .try_send(application_evidence(app_id))
            .unwrap();
        let mut connected = false;
        for _ in 0..200 {
            if probe_application(
                &path,
                app_id,
                APPLICATION_CONTENT_RGB_A_TEXT,
                APPLICATION_CONTENT_RGB_B_TEXT,
            )
            .is_ok()
            {
                connected = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(connected, "the observer never published its socket");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        observer.connection_live.store(false, Ordering::Release);
        let error = probe_application(
            &path,
            app_id,
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .expect_err("departed client retained application readiness");
        assert!(error.contains("Wayland client departed"), "{error}");

        fs::remove_file(&path).unwrap();
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn application_probe_connect_and_read_share_absolute_deadlines() {
        let (connected, _peer) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_millis(20);
        let error =
            connect_application_with("stalled test socket".to_string(), deadline, move || {
                thread::sleep(Duration::from_millis(60));
                Ok(connected)
            })
            .expect_err("stalled connect escaped deadline");
        assert!(error.contains("deadline"), "{error}");

        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        let served = thread::spawn(move || {
            for byte in [b'x'; 16] {
                thread::sleep(Duration::from_millis(5));
                if writer.write_all(&[byte]).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_millis(30);
        let error = read_application_evidence(&mut reader, deadline)
            .expect_err("dribbled evidence escaped deadline");
        assert!(error.contains("deadline"), "{error}");
        served.join().unwrap();
    }

    #[test]
    fn application_observer_rejects_marker_injection_and_pins_its_line() {
        let directory = test_directory("application-window-id");
        let path = directory.join("ready");
        for app_id in ["", "bad\nid", "bad value", "bad=value", &"x".repeat(129)] {
            assert!(watch_application(
                &path,
                app_id,
                APPLICATION_CONTENT_RGB_A_TEXT,
                APPLICATION_CONTENT_RGB_B_TEXT,
                SocketPolicy::Private,
            )
            .is_err());
        }
        for rgb in ["", "0b1f3", "0b1f330", "0B1F33", "0b1x33", "0b 133"] {
            assert!(watch_application(
                &path,
                "org.mozilla.firefox",
                rgb,
                APPLICATION_CONTENT_RGB_B_TEXT,
                SocketPolicy::Private,
            )
            .is_err());
        }
        assert!(watch_application(
            &path,
            "org.mozilla.firefox",
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_A_TEXT,
            SocketPolicy::Private,
        )
        .is_err());
        let mut out = Vec::new();
        announce_application_ready(
            &mut out,
            "org.mozilla.firefox",
            APPLICATION_CONTENT_RGBS,
            &path,
        )
        .unwrap();
        assert_eq!(
            out,
            format!(
                "TD-APPLICATION-WINDOW-READY app-id=org.mozilla.firefox content-rgb-a=ff00ff content-rgb-b=00ff00 socket={}\n",
                path.display()
            )
            .into_bytes()
        );
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn application_cursor_marker_is_exact_and_bounded() {
        let mut out = Vec::new();
        announce_application_cursor(
            &mut out,
            &ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: 24,
                height: 32,
            },
        )
        .unwrap();
        assert_eq!(
            out,
            b"TD-APPLICATION-CURSOR-READY app-id=org.mozilla.firefox width=24 height=32\n"
        );
        for evidence in [
            ApplicationCursorEvidence {
                app_id: "bad\nid".to_string(),
                width: 24,
                height: 32,
            },
            ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: 0,
                height: 32,
            },
            ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: MAX_CURSOR_DIMENSION.saturating_add(1),
                height: 32,
            },
        ] {
            assert!(announce_application_cursor(&mut Vec::new(), &evidence).is_err());
        }
    }

    #[test]
    fn application_evidence_parser_pins_identity_shape_and_resource_bounds() {
        let app_id = "org.mozilla.firefox";
        let evidence = application_evidence(app_id);
        let line = application_evidence_line(&evidence, APPLICATION_GENERATION).unwrap();
        assert!(line.starts_with(
            "TD-APPLICATION-CONTENT-READY app-id=org.mozilla.firefox \
             generation=0123456789abcdef0123456789abcdef content-rgb-a=ff00ff "
        ));
        assert!(valid_application_generation(
            &application_generation().unwrap()
        ));
        assert_eq!(
            parse_application_evidence(
                &line,
                app_id,
                APPLICATION_CONTENT_RGB_A_TEXT,
                APPLICATION_CONTENT_RGB_B_TEXT,
            )
            .unwrap(),
            evidence.resources
        );

        for content_pixels in [
            MIN_APPLICATION_CONTENT_PIXELS - 1,
            MAX_APPLICATION_PIXEL_SCAN + 1,
        ] {
            let invalid = application_evidence_line(
                &ApplicationEvidence {
                    content_pixels: [content_pixels, 9_000],
                    ..evidence.clone()
                },
                APPLICATION_GENERATION,
            );
            assert!(invalid.is_err());
        }

        for resources in [
            ClientResourceSnapshot {
                objects: 0,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                objects: MAX_OBJECTS + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                shm_pools: 0,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                shm_pools: MAX_CLIENT_SHM_POOLS + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                shm_bytes: 0,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                shm_bytes: MAX_CLIENT_SHM_BYTES + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                frame_callbacks: MAX_PENDING_FRAME_CALLBACKS + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                cached_commits: MAX_CACHED_SUBSURFACE_COMMITS + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                deferred_events: MAX_DEFERRED_EVENTS + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                deferred_bytes: MAX_DEFERRED_EVENT_BYTES + 1,
                ..evidence.resources
            },
            // Every row leaves each field it is not testing VALID, so the
            // clause under test is the only one that can reject it. The
            // clauses are one `||` chain and short-circuit left to right, so
            // a row that trips two pins only the earlier one.
            ClientResourceSnapshot {
                copied_shm_bytes: 0,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                copied_shm_bytes: MAX_CLIENT_SURFACE_BYTES + 1,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                copied_buffers: 0,
                ..evidence.resources
            },
            ClientResourceSnapshot {
                copied_buffers: MAX_OBJECTS + 1,
                ..evidence.resources
            },
        ] {
            let invalid = application_evidence_line(
                &ApplicationEvidence {
                    app_id: app_id.to_string(),
                    resources,
                    ..evidence.clone()
                },
                APPLICATION_GENERATION,
            )
            .unwrap();
            assert!(parse_application_evidence(
                &invalid,
                app_id,
                APPLICATION_CONTENT_RGB_A_TEXT,
                APPLICATION_CONTENT_RGB_B_TEXT,
            )
            .is_err());
        }
        assert!(parse_application_evidence(
            &line,
            "firefox",
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .is_err());
        assert!(parse_application_evidence(
            &line,
            app_id,
            "ffffff",
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .is_err());
        assert!(parse_application_evidence(
            &line.replacen('\n', " extra=true\n", 1),
            app_id,
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .is_err());
        assert!(application_evidence_line(&evidence, "not-a-generation").is_err());
        assert!(parse_application_evidence(
            &line.replace(APPLICATION_GENERATION, "ABCDEF0123456789ABCDEF0123456789"),
            app_id,
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .is_err());
        assert!(parse_application_evidence(
            &format!("{line}TD-INJECTED\n"),
            app_id,
            APPLICATION_CONTENT_RGB_A_TEXT,
            APPLICATION_CONTENT_RGB_B_TEXT,
        )
        .is_err());
    }

    fn test_keymap() -> KeymapFile {
        let directory = test_directory("shared-keymap");
        let keymap = keymap_file(&directory).unwrap();
        fs::remove_dir(directory).unwrap();
        keymap
    }

    fn send(stream: &mut UnixStream, object: u32, opcode: u16, builder: wire::Builder) {
        stream
            .write_all(&builder.message(object, opcode).unwrap())
            .unwrap();
    }

    /// How many globals the opening burst carries. Named because the tests read
    /// that burst by COUNT: a bare number is one nothing relates to
    /// `advertise_globals`, and a global added without it makes every one of
    /// them read the next message as a global and hang waiting for it.
    /// `the_registry_advertises_exactly_the_globals_td_serves` is what ties the
    /// two together.
    const GLOBAL_COUNT: usize = 10;
    const PRIVATE_GLOBAL_COUNT: usize = 11;

    fn receive_messages(stream: &mut UnixStream, count: usize) -> Vec<wire::Message> {
        let mut bytes = Vec::new();
        let mut messages = Vec::new();
        let mut scratch = [0u8; 4096];
        while messages.len() < count {
            let received = stream.read(&mut scratch).unwrap();
            assert!(received > 0);
            bytes.extend_from_slice(scratch.get(..received).unwrap());
            while let Some(message) = wire::take(&mut bytes).unwrap() {
                messages.push(message);
            }
        }
        assert_eq!(messages.len(), count);
        messages
    }

    /// The registrations are NOT held across the write, and one quiet client
    /// therefore cannot stop the compositor. `Outbound::send` waits out its
    /// write deadline on a client that stops reading, so such a client
    /// blocks the seat thread here for seconds — and the runtime
    /// takes this same registration lock with the RUNTIME lock held, to record
    /// a dismissal on the thread that read the press. Holding the
    /// registrations inside the blocked write would park the input thread on
    /// them while it holds the runtime lock, and every other client's input,
    /// commits and repaints behind that. Review built the interleaving; td had
    /// it.
    ///
    /// A HELD `outbound` stands in for the blocked write, which is the same
    /// thing from this function's side and needs no socket buffer filled to
    /// arrange. The claim is then exactly testable: while the seat thread is
    /// stuck at the write, the registrations are free for the taking.
    #[test]
    fn a_blocked_write_does_not_take_the_registrations_down_with_it() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let popups: PopupRegistrations = Arc::new(Mutex::new(BTreeMap::from([(
            6,
            PopupRegistration {
                popup: 14,
                tracker: Arc::new(Mutex::new(ConfigureTracker::new())),
                dismissed: true,
            },
        )])));

        let held = outbound.lock().unwrap();
        let (started, running) = std::sync::mpsc::channel();
        let worker = {
            let popups = Arc::clone(&popups);
            let outbound = Arc::clone(&outbound);
            thread::spawn(move || {
                started.send(()).unwrap();
                dismiss_from_seat(6, 14, &popups, &outbound)
            })
        };
        running.recv_timeout(Duration::from_secs(5)).unwrap();

        // Tried repeatedly rather than once: the worker has said it is running
        // but need not have reached the write yet, and a single early attempt
        // would pass without ever meeting the case. With the registrations
        // held across the write this never succeeds; without, the first
        // attempt does.
        let mut free = false;
        for _ in 0..200 {
            if popups.try_lock().is_ok() {
                free = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            free,
            "the seat thread is holding the registrations inside a blocked write"
        );

        drop(held);
        worker.join().unwrap().unwrap();
        let seen: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|message| (message.object, message.opcode))
            .collect();
        assert_eq!(
            seen,
            vec![(14, XDG_POPUP_POPUP_DONE)],
            "the menu was not told once the write could go through"
        );
    }

    /// The seat thread's half of a dismissal the compositor started, which is
    /// the WIRE and nothing else: the pixels went and the record was written
    /// when the runtime read the press, both on that one thread. What is left
    /// is addressing the event, which needs this client's registrations.
    #[test]
    fn a_menu_the_compositor_closed_is_told_on_the_seats_thread() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let popups: PopupRegistrations = Arc::new(Mutex::new(BTreeMap::from([(
            6,
            PopupRegistration {
                popup: 14,
                tracker: Arc::new(Mutex::new(ConfigureTracker::new())),
                dismissed: true,
            },
        )])));

        dismiss_from_seat(6, 14, &popups, &outbound).unwrap();

        let seen: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|message| (message.object, message.opcode))
            .collect();
        assert_eq!(
            seen,
            vec![(14, XDG_POPUP_POPUP_DONE)],
            "the menu was not told, or was told something else"
        );
    }

    /// A surface wearing a DIFFERENT menu by now is told nothing. A wl_surface
    /// outlives the xdg_popup on it and may be given another, and a client can
    /// destroy one and get the next in a single buffer without waiting to hear
    /// anything — so the id this delivery was about is not proof of identity
    /// on its own. Telling the replacement would close a menu the press never
    /// touched.
    ///
    /// It is also what orders this event against `wl_display.delete_id`: the
    /// destroy path drops the registration before it retires the id, so a
    /// registration still naming this popup proves the number has not been
    /// handed back.
    #[test]
    fn a_surface_wearing_another_menu_is_told_nothing() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let popups: PopupRegistrations = Arc::new(Mutex::new(BTreeMap::from([(
            6,
            PopupRegistration {
                popup: 15,
                tracker: Arc::new(Mutex::new(ConfigureTracker::new())),
                dismissed: false,
            },
        )])));

        dismiss_from_seat(6, 14, &popups, &outbound).unwrap();

        assert!(
            drain_messages(&mut peer).is_empty(),
            "the menu that replaced the dismissed one was told it was over"
        );
    }

    /// A surface whose menu the client already destroyed is told NOTHING, and
    /// silently. The press and this delivery are separated by a thread, so the
    /// client tearing the menu down in between is ordinary rather than an
    /// error — and it is the outcome the event was asking for anyway.
    #[test]
    fn a_menu_gone_before_the_seat_thread_reached_it_is_told_nothing() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let popups: PopupRegistrations = Arc::new(Mutex::new(BTreeMap::new()));

        dismiss_from_seat(6, 14, &popups, &outbound).unwrap();

        assert!(
            drain_messages(&mut peer).is_empty(),
            "a menu that had already gone was sent an event"
        );
    }

    /// Everything the compositor has sent and nothing more. `receive_messages`
    /// needs a count, which a test that only cares whether ONE particular
    /// event arrived would have to derive from every other event the sequence
    /// happens to produce.
    fn drain_messages(stream: &mut UnixStream) -> Vec<wire::Message> {
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut messages = Vec::new();
        let mut scratch = [0u8; 4096];
        while let Ok(received) = stream.read(&mut scratch) {
            if received == 0 {
                break;
            }
            bytes.extend_from_slice(scratch.get(..received).unwrap());
            while let Some(message) = wire::take(&mut bytes).unwrap() {
                messages.push(message);
            }
        }
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        // Leftover bytes are a message split across the timeout. Nothing here
        // writes one in pieces, and a drain that dropped it would be a test
        // failing for a message that WAS sent.
        assert!(bytes.is_empty(), "the drain timed out mid-message");
        messages
    }

    fn receive_configure(
        stream: &mut UnixStream,
        received: &mut Vec<u8>,
        xdg_surface: u32,
        toplevel: u32,
    ) -> ((i32, i32), u32, bool) {
        let mut scratch = [0u8; 4096];
        let mut size = None;
        let mut serial = None;
        let mut activated = false;
        while size.is_none() || serial.is_none() {
            let count = stream.read(&mut scratch).unwrap();
            assert!(count > 0);
            received.extend_from_slice(scratch.get(..count).unwrap());
            while let Some(message) = wire::take(received).unwrap() {
                if message.object == toplevel && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    let width = args.i32().unwrap();
                    let height = args.i32().unwrap();
                    let state_bytes = args.u32().unwrap();
                    for _ in 0..state_bytes / 4 {
                        activated |= args.u32().unwrap() == 4;
                    }
                    args.finish().unwrap();
                    size = Some((width, height));
                } else if message.object == xdg_surface && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    serial = Some(args.u32().unwrap());
                    args.finish().unwrap();
                }
            }
        }
        (
            size.unwrap_or_default(),
            serial.unwrap_or_default(),
            activated,
        )
    }

    #[test]
    fn a_first_hidden_snapshot_keeps_its_home_workspace_tile_size() {
        let key = SurfaceKey {
            client: 1,
            object: 7,
        };
        let mut layout = Layout::new();
        layout.map(key);
        layout.apply(Command::MoveToWorkspace(2));
        let snapshot = layout
            .views(320, 200, 0, 0)
            .into_iter()
            .map(|view| (view.key, view))
            .collect();
        assert_eq!(
            view_status(&snapshot, key).unwrap(),
            ViewStatus::Hidden(ToplevelState {
                width: 320,
                height: 200,
                activated: false,
                fullscreen: false,
            })
        );
    }

    #[test]
    fn seat_binding_and_keyboard_initialization_are_self_contained() {
        let stem = format!(
            "td-keyboard-protocol-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            32,
            crate::scene::least_output_height(2),
            32 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let focused = SurfaceKey {
            client: 12,
            object: 40,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                focused,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .key(KeyInput {
                time: 1,
                key: 125,
                state: KeyState::Pressed,
            })
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .modifiers(ModifierState {
                depressed: MOD_LOGO,
                ..ModifierState::default()
            })
            .unwrap();
        let pointer_origin = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&focused)
            .map(|view| (view.rect.x, view.rect.y))
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                2,
                i32::try_from(pointer_origin.0).unwrap(),
                i32::try_from(pointer_origin.1).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();

        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(12, server, runtime, test_keymap()).unwrap();
        client.advertise_globals(2).unwrap();
        let globals = receive_messages(&mut peer, GLOBAL_COUNT);
        let seat = globals.last().unwrap();
        let mut seat_global = wire::Cursor::new(&seat.payload);
        assert_eq!(seat_global.u32().unwrap(), GLOBAL_SEAT);
        assert_eq!(seat_global.string().unwrap(), "wl_seat");
        assert_eq!(seat_global.u32().unwrap(), 7);
        seat_global.finish().unwrap();

        client.bind_global(GLOBAL_SEAT, "wl_seat", 7, 5).unwrap();
        let seat_events = receive_messages(&mut peer, 2);
        let mut capabilities = wire::Cursor::new(&seat_events.first().unwrap().payload);
        assert_eq!(capabilities.u32().unwrap(), 3);
        capabilities.finish().unwrap();
        let mut name = wire::Cursor::new(&seat_events.get(1).unwrap().payload);
        assert_eq!(name.string().unwrap(), "td-seat0");
        name.finish().unwrap();

        let mut get_keyboard = wire::Builder::new();
        get_keyboard.u32(6);
        assert!(!client.keyboard_active.load(Ordering::Acquire));
        client
            .dispatch(request(5, 1, get_keyboard).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(client.keyboard_active.load(Ordering::Acquire));
        let mut bytes = Vec::new();
        let mut messages = Vec::new();
        let mut descriptors = Vec::new();
        let mut scratch = [0u8; 16 * 1024];
        while messages.len() < 4 {
            let received = sys::recv_with_fds(&peer, &mut scratch).unwrap();
            assert!(received.count > 0);
            bytes.extend_from_slice(scratch.get(..received.count).unwrap());
            descriptors.extend(received.fds);
            while let Some(message) = wire::take(&mut bytes).unwrap() {
                messages.push(message);
            }
        }
        assert_eq!(messages.len(), 4);
        assert_eq!(descriptors.len(), 1);

        let keymap = messages.first().unwrap();
        assert_eq!((keymap.object, keymap.opcode), (6, 0));
        let mut keymap_args = wire::Cursor::new(&keymap.payload);
        assert_eq!(keymap_args.u32().unwrap(), 1);
        let size = keymap_args.u32().unwrap();
        keymap_args.finish().unwrap();
        let file = sys::take_received(descriptors.pop().unwrap()).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let mut keymap_bytes = vec![0; usize::try_from(size).unwrap()];
        file.read_exact_at(&mut keymap_bytes, 0).unwrap();
        assert_eq!(keymap_bytes.last(), Some(&0));
        assert_eq!(
            keymap_bytes.get(..keymap_bytes.len().saturating_sub(1)),
            Some(XKB_KEYMAP.as_bytes())
        );

        assert_eq!(
            (
                messages.get(1).unwrap().object,
                messages.get(1).unwrap().opcode
            ),
            (6, 5)
        );
        let mut enter = wire::Cursor::new(&messages.get(2).unwrap().payload);
        assert_ne!(enter.u32().unwrap(), 0);
        assert_eq!(enter.u32().unwrap(), focused.object);
        assert_eq!(enter.u32().unwrap(), 4);
        assert_eq!(enter.u32().unwrap(), 125);
        enter.finish().unwrap();
        let mut modifiers = wire::Cursor::new(&messages.get(3).unwrap().payload);
        assert_ne!(modifiers.u32().unwrap(), 0);
        assert_eq!(modifiers.u32().unwrap(), MOD_LOGO);
        assert_eq!(modifiers.u32().unwrap(), 0);
        assert_eq!(modifiers.u32().unwrap(), 0);
        assert_eq!(modifiers.u32().unwrap(), 0);
        modifiers.finish().unwrap();

        let mut pointer = wire::Builder::new();
        pointer.u32(9);
        assert!(!client.pointer_active.load(Ordering::Acquire));
        client
            .dispatch(request(5, 0, pointer).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(client.pointer_active.load(Ordering::Acquire));
        let pointer_events = receive_messages(&mut peer, 2);
        let mut pointer_enter = wire::Cursor::new(&pointer_events.first().unwrap().payload);
        assert_ne!(pointer_enter.u32().unwrap(), 0);
        assert_eq!(pointer_enter.u32().unwrap(), focused.object);
        assert_eq!(pointer_enter.i32().unwrap(), 0);
        assert_eq!(pointer_enter.i32().unwrap(), 0);
        pointer_enter.finish().unwrap();
        assert_eq!(
            (
                pointer_events.get(1).unwrap().object,
                pointer_events.get(1).unwrap().opcode
            ),
            (9, 5)
        );
        client
            .dispatch(
                request(9, 1, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.pointer_active.load(Ordering::Acquire));
        assert!(!client.pointers.lock().unwrap().contains_key(&9));
        let pointer_deleted = receive_messages(&mut peer, 1);
        let mut pointer_deleted = wire::Cursor::new(&pointer_deleted.first().unwrap().payload);
        assert_eq!(pointer_deleted.u32().unwrap(), 9);
        pointer_deleted.finish().unwrap();
        client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.keyboard_active.load(Ordering::Acquire));
        assert!(!client.keyboards.lock().unwrap().contains_key(&6));
        let deleted = receive_messages(&mut peer, 1);
        let mut deleted_id = wire::Cursor::new(&deleted.first().unwrap().payload);
        assert_eq!(deleted_id.u32().unwrap(), 6);
        deleted_id.finish().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn seat_versions_gate_names_repeat_and_release() {
        let stem = format!(
            "td-keyboard-version-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 16, 16, 16 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(13, server, runtime, test_keymap()).unwrap();
        client.bind_global(GLOBAL_SEAT, "wl_seat", 1, 5).unwrap();
        let seat_events = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                seat_events.first().unwrap().object,
                seat_events.first().unwrap().opcode
            ),
            (5, 0)
        );

        let mut get_keyboard = wire::Builder::new();
        get_keyboard.u32(6);
        client
            .dispatch(request(5, 1, get_keyboard).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut scratch = [0u8; 4096];
        let received = sys::recv_with_fds(&peer, &mut scratch).unwrap();
        assert_eq!(received.fds.len(), 1);
        let mut bytes = scratch.get(..received.count).unwrap().to_vec();
        let keymap = wire::take(&mut bytes).unwrap().unwrap();
        assert_eq!((keymap.object, keymap.opcode), (6, 0));
        assert!(bytes.is_empty());
        sys::discard_received(&received.fds);

        assert!(client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err()
            .contains("unsupported wl_keyboard"));
        let mut get_pointer = wire::Builder::new();
        get_pointer.u32(8);
        client
            .dispatch(request(5, 0, get_pointer).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(client
            .dispatch(
                request(8, 1, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err()
            .contains("unsupported wl_pointer"));
        let mut touch = wire::Builder::new();
        touch.u32(9);
        assert!(client
            .dispatch(request(5, 2, touch).unwrap(), &mut VecDeque::new())
            .unwrap_err()
            .contains("wl_touch"));
        assert_eq!(client.protocol_error_code, WL_SEAT_ERROR_MISSING_CAPABILITY);
        assert!(client
            .dispatch(
                request(5, 3, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err()
            .contains("unsupported wl_seat"));

        client.bind_global(GLOBAL_SEAT, "wl_seat", 5, 7).unwrap();
        receive_messages(&mut peer, 2);
        let mut get_pointer = wire::Builder::new();
        get_pointer.u32(10);
        client
            .dispatch(request(7, 0, get_pointer).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(10, 1, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let pointer_deleted = receive_messages(&mut peer, 1);
        let mut pointer_deleted = wire::Cursor::new(&pointer_deleted.first().unwrap().payload);
        assert_eq!(pointer_deleted.u32().unwrap(), 10);
        pointer_deleted.finish().unwrap();
        client
            .dispatch(
                request(7, 3, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let deleted = receive_messages(&mut peer, 1);
        let mut args = wire::Cursor::new(&deleted.first().unwrap().payload);
        assert_eq!(args.u32().unwrap(), 7);
        args.finish().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn missing_touch_capability_uses_the_wl_seat_error_code() {
        let stem = format!(
            "td-seat-error-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(14, server, runtime, test_keymap()).unwrap();
        client.bind_global(GLOBAL_SEAT, "wl_seat", 7, 5).unwrap();
        receive_messages(&mut peer, 2);

        let mut touch = wire::Builder::new();
        touch.u32(6);
        let mut bytes = touch.message(5, 2).unwrap();
        let error = dispatch_buffered(&mut client, &mut bytes, &mut VecDeque::new()).unwrap_err();
        assert!(error.contains("wl_touch"));
        let events = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                events.first().unwrap().object,
                events.first().unwrap().opcode
            ),
            (1, 0)
        );
        let mut error = wire::Cursor::new(&events.first().unwrap().payload);
        assert_eq!(error.u32().unwrap(), 5);
        assert_eq!(error.u32().unwrap(), WL_SEAT_ERROR_MISSING_CAPABILITY);
        assert!(error.string().unwrap().contains("wl_touch"));
        error.finish().unwrap();

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn threaded_server_delivers_and_tears_down_bound_keyboard_and_pointer() {
        let stem = format!(
            "td-keyboard-threaded-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let thread_runtime = Arc::clone(&runtime);
        let worker = thread::spawn(move || serve_client(server, 91, thread_runtime, test_keymap()));

        let mut get_registry = wire::Builder::new();
        get_registry.u32(2);
        send(&mut peer, 1, 1, get_registry);
        receive_messages(&mut peer, GLOBAL_COUNT);

        let mut bind_compositor = wire::Builder::new();
        bind_compositor.u32(GLOBAL_COMPOSITOR);
        bind_compositor.string("wl_compositor").unwrap();
        bind_compositor.u32(4);
        bind_compositor.u32(3);
        send(&mut peer, 2, 0, bind_compositor);
        let mut create_surface = wire::Builder::new();
        create_surface.u32(4);
        send(&mut peer, 3, 0, create_surface);

        let mut bind_seat = wire::Builder::new();
        bind_seat.u32(GLOBAL_SEAT);
        bind_seat.string("wl_seat").unwrap();
        bind_seat.u32(7);
        bind_seat.u32(5);
        send(&mut peer, 2, 0, bind_seat);
        receive_messages(&mut peer, 2);

        let mut get_keyboard = wire::Builder::new();
        get_keyboard.u32(6);
        send(&mut peer, 5, 1, get_keyboard);
        let mut bytes = Vec::new();
        let mut initial = Vec::new();
        let mut descriptors = Vec::new();
        let mut scratch = [0u8; 4096];
        while initial.len() < 2 {
            let received = sys::recv_with_fds(&peer, &mut scratch).unwrap();
            assert!(received.count > 0);
            bytes.extend_from_slice(scratch.get(..received.count).unwrap());
            descriptors.extend(received.fds);
            while let Some(message) = wire::take(&mut bytes).unwrap() {
                initial.push(message);
            }
        }
        assert_eq!(
            initial
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            [(6, 0), (6, 5)]
        );
        assert_eq!(descriptors.len(), 1);
        sys::discard_received(&descriptors);

        let mut get_pointer = wire::Builder::new();
        get_pointer.u32(7);
        send(&mut peer, 5, 0, get_pointer);

        let surface = SurfaceKey {
            client: 91,
            object: 4,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                surface,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let focus = receive_messages(&mut peer, 2);
        assert_eq!(
            focus
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            [(6, 1), (6, 4)]
        );
        let mut enter = wire::Cursor::new(&focus.first().unwrap().payload);
        assert_ne!(enter.u32().unwrap(), 0);
        assert_eq!(enter.u32().unwrap(), surface.object);
        assert_eq!(enter.u32().unwrap(), 0);
        enter.finish().unwrap();

        let rect = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&surface)
            .unwrap()
            .rect;
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                72,
                i32::try_from(rect.x).unwrap(),
                i32::try_from(rect.y).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let pointer = receive_messages(&mut peer, 2);
        assert_eq!(
            pointer
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            [(7, 0), (7, 5)]
        );
        let mut enter = wire::Cursor::new(&pointer.first().unwrap().payload);
        assert_ne!(enter.u32().unwrap(), 0);
        assert_eq!(enter.u32().unwrap(), surface.object);
        assert_eq!(enter.i32().unwrap(), 0);
        assert_eq!(enter.i32().unwrap(), 0);
        enter.finish().unwrap();

        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                73,
                0,
                0,
                &[PointerButtonInput {
                    time: 73,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        let pointer = receive_messages(&mut peer, 2);
        assert_eq!(
            pointer
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            [(7, 3), (7, 5)]
        );
        let mut button = wire::Cursor::new(&pointer.first().unwrap().payload);
        assert_ne!(button.u32().unwrap(), 0);
        assert_eq!(button.u32().unwrap(), 73);
        assert_eq!(button.u32().unwrap(), 272);
        assert_eq!(button.u32().unwrap(), 1);
        button.finish().unwrap();

        send(&mut peer, 7, 1, wire::Builder::new());
        let deleted = receive_messages(&mut peer, 1);
        let mut deleted = wire::Cursor::new(&deleted.first().unwrap().payload);
        assert_eq!(deleted.u32().unwrap(), 7);
        deleted.finish().unwrap();

        runtime
            .lock()
            .unwrap()
            .key(KeyInput {
                time: 73,
                key: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        let key = receive_messages(&mut peer, 1);
        assert_eq!(
            (key.first().unwrap().object, key.first().unwrap().opcode),
            (6, 3)
        );
        let mut args = wire::Cursor::new(&key.first().unwrap().payload);
        assert_ne!(args.u32().unwrap(), 0);
        assert_eq!(args.u32().unwrap(), 73);
        assert_eq!(args.u32().unwrap(), 30);
        assert_eq!(args.u32().unwrap(), 1);
        args.finish().unwrap();

        peer.shutdown(Shutdown::Both).unwrap();
        assert!(worker.join().unwrap().is_ok());
        assert!(runtime.lock().unwrap().keyboard_snapshot().focus.is_none());
        assert!(runtime.lock().unwrap().pointer_snapshot().focus.is_none());
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn duplicate_keyboard_subscription_releases_the_runtime_lock() {
        let stem = format!(
            "td-keyboard-subscribe-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let subscription = runtime.lock().unwrap().subscribe_keyboard(92).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let error = serve_client(server, 92, Arc::clone(&runtime), test_keymap()).unwrap_err();
        assert!(error.contains("keyboard subscriber 92 already exists"));

        let (_, stop) = subscription.split();
        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(92);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn keymap_file_is_unlinked_mode_0600_and_read_only() {
        let directory = test_directory("keymap-file-test");
        let keymap = keymap_file(&directory).unwrap();
        assert_eq!(
            usize::try_from(keymap.size).unwrap(),
            XKB_KEYMAP.len().saturating_add(1)
        );
        assert_eq!(
            keymap.file.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(keymap.file.write_all_at(b"x", 0).is_err());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        let second = keymap.shared();
        assert!(Arc::ptr_eq(&keymap.file, &second.file));
        drop(keymap);
        drop(second);
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn keymap_directory_rejects_a_relative_socket_without_a_parent() {
        assert!(keymap_directory(Path::new("wayland-0")).is_err());
        assert_eq!(
            keymap_directory(Path::new("/run/user/1000/wayland-0")).unwrap(),
            Path::new("/run/user/1000")
        );
    }

    #[test]
    fn descriptor_send_treats_peer_departure_as_a_clean_disconnect() {
        let (server, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let directory = test_directory("descriptor-disconnect-test");
        let keymap = keymap_file(&directory).unwrap();
        fs::remove_dir(directory).unwrap();
        let mut outbound = Outbound::for_test(server);
        assert!(outbound
            .send_with_fd(b"event", keymap.file.as_raw_fd())
            .is_ok());
        assert!(outbound.disconnected);
    }

    /// A deadline an hour long whose clock moves `step` further on every
    /// reading, with a one-millisecond slice. A test that finishes has
    /// therefore not waited for the deadline; the clock expired it.
    fn stepped_deadline(step: Duration) -> (WriteDeadline, Arc<AtomicUsize>) {
        let readings = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&readings);
        let base = Instant::now();
        let now = move || {
            let reading = counted.fetch_add(1, Ordering::SeqCst);
            base + step * u32::try_from(reading).unwrap()
        };
        let deadline = WriteDeadline {
            budget: Duration::from_secs(3600),
            slice: Duration::from_millis(1),
            now: Arc::new(now),
        };
        (deadline, readings)
    }

    /// Fills `server`'s send queue toward `_peer` until it takes no more.
    fn fill_send_queue(server: &UnixStream) {
        server.set_nonblocking(true).unwrap();
        let chunk = [0u8; 4096];
        loop {
            match (&*server).write(&chunk) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill send queue: {error}"),
            }
        }
        server.set_nonblocking(false).unwrap();
    }

    #[test]
    fn a_client_socket_carries_the_slice_as_its_send_timeout_only() {
        let (server, _peer) = UnixStream::pair().unwrap();
        let inspection = server.try_clone().unwrap();
        let _outbound = Outbound::for_test(server);
        // The kernel keeps the timeout in jiffies, so it reads back rounded.
        let slice = inspection.write_timeout().unwrap().unwrap();
        assert!(
            slice >= CLIENT_WRITE_SLICE && slice < CLIENT_WRITE_SLICE * 2,
            "{slice:?}"
        );
        assert_eq!(inspection.read_timeout().unwrap(), None);
        let public = WriteDeadline::for_access(ClientAccess::Public);
        let portal = WriteDeadline::for_access(ClientAccess::Portal);
        assert_eq!(public.budget, CLIENT_WRITE_DEADLINE);
        assert_eq!(portal.budget, PORTAL_CLIENT_IO_TIMEOUT);
        assert!(CLIENT_WRITE_SLICE < CLIENT_WRITE_DEADLINE);
    }

    #[test]
    fn a_stalled_event_disconnects_at_its_deadline_and_nothing_follows() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        let (deadline, readings) = stepped_deadline(Duration::from_secs(3600));
        let mut outbound = Outbound::new(server, deadline).unwrap();
        let error = outbound.send(&vec![0u8; 8 * 1024 * 1024]).unwrap_err();
        assert!(
            error.contains("write Wayland event: client left the event stalled for 3600000ms"),
            "{error}"
        );
        assert!(outbound.disconnected);
        // One reading starts the stall and the next is past the budget.
        assert_eq!(readings.load(Ordering::SeqCst), 2);
        assert!(outbound.send(b"must-not-follow-a-partial-frame").is_ok());
        // The socket was shut, which is what wakes the dispatch reader: the
        // peer drains the partial prefix and then reads end-of-stream.
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut drained = Vec::new();
        peer.read_to_end(&mut drained).unwrap();
        assert!(drained.len() < 8 * 1024 * 1024);
    }

    #[test]
    fn an_event_that_never_stalls_never_reads_the_clock() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        let (deadline, readings) = stepped_deadline(Duration::from_secs(3600));
        let mut outbound = Outbound::new(server, deadline).unwrap();
        outbound.send(b"small event").unwrap();
        assert_eq!(readings.load(Ordering::SeqCst), 0);
        let mut received = [0u8; 11];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"small event");
    }

    #[test]
    fn a_multi_chunk_event_to_a_reading_client_never_reads_the_clock() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        let (deadline, readings) = stepped_deadline(Duration::from_secs(3600));
        let mut outbound = Outbound::new(server, deadline).unwrap();
        // Well inside the socket's buffer, so no call can block: every
        // chunk is taken whole and none may be mistaken for a stall.
        let message: Vec<u8> = (0..3 * CLIENT_WRITE_CHUNK + 5)
            .map(|index| index as u8)
            .collect();
        outbound.send(&message).unwrap();
        assert_eq!(readings.load(Ordering::SeqCst), 0);
        let mut received = vec![0u8; message.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, message);
    }

    #[test]
    fn a_slow_reader_outlasts_many_slices_while_its_deadline_holds() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        // A clock that never moves: however many slices expire, the budget
        // is never spent, so expiring slices alone must not disconnect.
        let base = Instant::now();
        let deadline = WriteDeadline {
            budget: Duration::from_secs(3600),
            slice: Duration::from_millis(1),
            now: Arc::new(move || base),
        };
        let mut outbound = Outbound::new(server, deadline).unwrap();
        let length = 1024 * 1024;
        let reader = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let mut received = vec![0u8; length];
            peer.read_exact(&mut received).unwrap();
            received
        });
        let message: Vec<u8> = (0..length).map(|index| index as u8).collect();
        outbound.send(&message).unwrap();
        assert!(!outbound.disconnected);
        assert_eq!(reader.join().unwrap(), message);
    }

    #[test]
    fn a_dribbling_reader_still_meets_an_absolute_per_event_deadline() {
        let (server, peer) = UnixStream::pair().unwrap();
        fill_send_queue(&server);
        peer.set_nonblocking(true).unwrap();
        // The peer drains a burst at every stall the writer reports, so it
        // makes progress between every pair of stalls without any timing
        // assumption. The clock moves half the budget per reading, so the
        // third stall is past it however much was drained: a per-syscall
        // timeout would have been renewed by every burst.
        let readings = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(AtomicUsize::new(0));
        let (counted, drained_by_clock) = (Arc::clone(&readings), Arc::clone(&drained));
        let base = Instant::now();
        let now = move || {
            let reading = counted.fetch_add(1, Ordering::SeqCst);
            let mut burst = [0u8; 64 * 1024];
            if let Ok(count) = (&peer).read(&mut burst) {
                drained_by_clock.fetch_add(count, Ordering::SeqCst);
            }
            base + Duration::from_secs(1800) * u32::try_from(reading).unwrap()
        };
        let deadline = WriteDeadline {
            budget: Duration::from_secs(3600),
            slice: Duration::from_millis(1),
            now: Arc::new(now),
        };
        let mut outbound = Outbound::new(server, deadline).unwrap();
        let error = outbound.send(&vec![0u8; 8 * 1024 * 1024]).unwrap_err();
        assert!(error.contains("client left the event stalled"), "{error}");
        assert_eq!(readings.load(Ordering::SeqCst), 3);
        assert!(drained.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn a_descriptor_event_longer_than_one_chunk_arrives_whole_with_its_descriptor() {
        let (server, peer) = UnixStream::pair().unwrap();
        let directory = test_directory("descriptor-chunk-test");
        let keymap = keymap_file(&directory).unwrap();
        fs::remove_dir(directory).unwrap();
        let (deadline, readings) = stepped_deadline(Duration::from_secs(3600));
        let mut outbound = Outbound::new(server, deadline).unwrap();
        let message: Vec<u8> = (0..3 * CLIENT_WRITE_CHUNK + 5)
            .map(|index| index as u8)
            .collect();
        outbound
            .send_with_fd(&message, keymap.file.as_raw_fd())
            .unwrap();
        outbound.send(b"next").unwrap();
        let mut received = Vec::new();
        let mut fds = Vec::new();
        let mut incoming = [0u8; 64 * 1024];
        while received.len() < message.len() + 4 {
            let got = sys::recv_with_fds(&peer, &mut incoming).unwrap();
            assert_ne!(got.count, 0);
            received.extend_from_slice(&incoming[..got.count]);
            fds.extend(got.fds);
        }
        assert_eq!(&received[..message.len()], &message[..]);
        assert_eq!(&received[message.len()..], b"next");
        assert_eq!(fds.len(), 1);
        sys::discard_received(&fds);
        assert_eq!(readings.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_stalled_descriptor_event_disconnects_without_sending_its_descriptor() {
        let (server, peer) = UnixStream::pair().unwrap();
        fill_send_queue(&server);
        let directory = test_directory("descriptor-stall-test");
        let keymap = keymap_file(&directory).unwrap();
        fs::remove_dir(directory).unwrap();
        let (deadline, readings) = stepped_deadline(Duration::from_secs(3600));
        let mut outbound = Outbound::new(server, deadline).unwrap();
        let error = outbound
            .send_with_fd(b"keymap event", keymap.file.as_raw_fd())
            .unwrap_err();
        assert!(
            error.contains("send Wayland descriptor event: client left the event stalled"),
            "{error}"
        );
        assert!(outbound.disconnected);
        assert_eq!(readings.load(Ordering::SeqCst), 2);
        // Everything the peer can read is the filler, then end-of-stream:
        // no byte of the event and no descriptor ever left.
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut incoming = [0u8; 64 * 1024];
        loop {
            let received = sys::recv_with_fds(&peer, &mut incoming).unwrap();
            assert!(
                received.fds.is_empty(),
                "a descriptor left: {:?}",
                received.fds
            );
            if received.count == 0 {
                break;
            }
            assert!(incoming[..received.count].iter().all(|byte| *byte == 0));
        }
    }

    /// The whole connection, not just the writer: a client that sends
    /// requests and never reads their replies loses its connection at the
    /// deadline, and `serve_client_with_access` returning is what releases
    /// the accept loop's slot permit.
    #[test]
    fn a_client_that_stops_reading_is_disconnected_and_its_slot_released() {
        let stem = format!(
            "td-write-deadline-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, peer) = UnixStream::pair().unwrap();
        let (deadline, _readings) = stepped_deadline(Duration::from_secs(3600));
        let thread_runtime = Arc::clone(&runtime);
        let worker = thread::spawn(move || {
            serve_client_with_access(
                server,
                93,
                thread_runtime,
                test_keymap(),
                ClientAccess::Public,
                deadline,
            )
        });
        // Every sync is answered with a done and a delete_id this peer never
        // reads. It stops writing when the server shuts the socket.
        let mut requests = peer.try_clone().unwrap();
        let writer = thread::spawn(move || {
            for callback in 2..200_000u32 {
                let mut sync = wire::Builder::new();
                sync.u32(callback);
                if requests.write_all(&sync.message(1, 0).unwrap()).is_err() {
                    return;
                }
            }
            panic!("the server took 200000 unanswered syncs without disconnecting");
        });
        let error = worker.join().unwrap().unwrap_err();
        assert!(error.contains("client left the event stalled"), "{error}");
        writer.join().unwrap();
        drop(peer);
        let _ = fs::remove_file(framebuffer_path);
    }

    #[test]
    fn surface_delete_id_follows_its_queued_keyboard_leave() {
        let stem = format!(
            "td-keyboard-surface-barrier-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let subscription = runtime.lock().unwrap().subscribe_keyboard(88).unwrap();
        let (receiver, stop) = subscription.split();
        let surface = SurfaceKey {
            client: 88,
            object: 7,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                surface,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let revision = runtime.lock().unwrap().keyboard_snapshot().revision;

        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client
            .objects
            .insert(surface.object, Object::Surface(SurfaceState::default()));
        client.keyboards.lock().unwrap().insert(
            9,
            KeyboardRegistration {
                after_revision: revision,
            },
        );
        let worker_stop = stop.clone();
        let worker_keyboards = Arc::clone(&client.keyboards);
        let worker_pending_deletes = Arc::clone(&client.pending_deletes);
        let worker_outbound = Arc::clone(&client.outbound);
        let worker = thread::spawn(move || {
            seat_worker(
                receiver,
                worker_stop,
                worker_keyboards,
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(None)),
                worker_pending_deletes,
                Arc::new(DataObjectState::new(DataObjects::default())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(PortalManagerState::default())),
                worker_outbound,
            )
        });

        client
            .dispatch(
                request(surface.object, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let events = receive_messages(&mut peer, 2);
        assert_eq!(
            events
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 2), (1, 1)]
        );
        let mut leave = wire::Cursor::new(&events.first().unwrap().payload);
        leave.u32().unwrap();
        assert_eq!(leave.u32().unwrap(), surface.object);
        leave.finish().unwrap();
        let mut deleted = wire::Cursor::new(&events.get(1).unwrap().payload);
        assert_eq!(deleted.u32().unwrap(), surface.object);
        deleted.finish().unwrap();
        assert!(client
            .insert(surface.object, Object::Region(Arc::new(InputRegion::new())),)
            .is_ok());

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(88);
        assert!(worker.join().unwrap().is_ok());
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn surface_delete_id_follows_its_queued_modal_grab_leave_and_frame() {
        let stem = format!(
            "td-pointer-surface-barrier-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let subscription = runtime
            .lock()
            .unwrap()
            .subscribe_input_with_activity(
                88,
                Arc::clone(&client.keyboard_active),
                Arc::clone(&client.pointer_active),
            )
            .unwrap();
        let (receiver, stop) = subscription.split();
        let surface = SurfaceKey {
            client: 88,
            object: 7,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                surface,
                Surface::from_shm_pixels(32, 32, vec![1; 32 * 32 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let rect = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&surface)
            .unwrap()
            .rect;
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                1,
                i32::try_from(rect.x).unwrap(),
                i32::try_from(rect.y).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let press = PointerButtonInput {
            time: 2,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        runtime
            .lock()
            .unwrap()
            .pointer_frame(2, 0, 0, &[press], PointerScroll::default())
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .launcher(crate::launcher::LauncherAction::Open)
            .unwrap();
        let revision = runtime.lock().unwrap().pointer_snapshot().revision;
        client
            .objects
            .insert(surface.object, Object::Surface(SurfaceState::default()));
        client.pointers.lock().unwrap().insert(
            9,
            PointerRegistration {
                after_revision: revision,
                version: 7,
            },
        );
        client.pointer_active.store(true, Ordering::Release);
        let worker_stop = stop.clone();
        let worker_pointers = Arc::clone(&client.pointers);
        let worker_authority = Arc::clone(&client.pointer_authority);
        let worker_pending_deletes = Arc::clone(&client.pending_deletes);
        let worker_outbound = Arc::clone(&client.outbound);
        let worker = thread::spawn(move || {
            seat_worker(
                receiver,
                worker_stop,
                Arc::new(Mutex::new(BTreeMap::new())),
                worker_pointers,
                Arc::new(Mutex::new(BTreeMap::new())),
                worker_authority,
                worker_pending_deletes,
                Arc::new(DataObjectState::new(DataObjects::default())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(PortalManagerState::default())),
                worker_outbound,
            )
        });

        client
            .dispatch(
                request(surface.object, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let events = receive_messages(&mut peer, 3);
        assert_eq!(
            events
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 1), (9, 5), (1, 1)]
        );
        let mut leave = wire::Cursor::new(&events.first().unwrap().payload);
        leave.u32().unwrap();
        assert_eq!(leave.u32().unwrap(), surface.object);
        leave.finish().unwrap();
        let mut deleted = wire::Cursor::new(&events.get(2).unwrap().payload);
        assert_eq!(deleted.u32().unwrap(), surface.object);
        deleted.finish().unwrap();
        assert!(client
            .insert(surface.object, Object::Region(Arc::new(InputRegion::new())),)
            .is_ok());

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(88);
        assert!(worker.join().unwrap().is_ok());
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn surface_destroy_does_not_wait_for_the_seat_worker() {
        let stem = format!(
            "td-keyboard-surface-nonblocking-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let subscription = runtime.lock().unwrap().subscribe_keyboard(89).unwrap();
        let (receiver, stop) = subscription.split();
        let surface = SurfaceKey {
            client: 89,
            object: 7,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                surface,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();

        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(89, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client
            .objects
            .insert(surface.object, Object::Surface(SurfaceState::default()));
        client
            .dispatch(
                request(surface.object, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let reservation = client
            .pending_deletes
            .lock()
            .unwrap()
            .get(&surface.object)
            .cloned()
            .unwrap();
        let blocked_delete = reservation.lock().unwrap();
        assert!(client
            .insert(8, Object::Region(Arc::new(InputRegion::new())))
            .is_ok());
        drop(blocked_delete);
        assert!(client
            .insert(surface.object, Object::Region(Arc::new(InputRegion::new())),)
            .unwrap_err()
            .contains("before delete_id"));

        let deliveries: Vec<KeyboardDelivery> = (0..4).map(|_| receiver.recv().unwrap()).collect();
        assert!(matches!(
            deliveries.get(2),
            Some(KeyboardDelivery::Event(RoutedKeyboardEvent {
                event: KeyboardEvent::Leave { surface: left },
                ..
            })) if *left == surface
        ));
        assert!(matches!(
            deliveries.get(3),
            Some(KeyboardDelivery::DeleteId(7))
        ));

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(89);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn surface_delete_without_a_worker_clears_its_id_reservation() {
        let stem = format!(
            "td-keyboard-surface-direct-delete-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(90, server, runtime, test_keymap()).unwrap();
        client
            .objects
            .insert(7, Object::Surface(SurfaceState::default()));

        client
            .dispatch(
                request(7, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let events = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                events.first().unwrap().object,
                events.first().unwrap().opcode
            ),
            (1, 1)
        );
        assert!(client
            .insert(7, Object::Region(Arc::new(InputRegion::new())))
            .is_ok());
        assert!(client.pending_deletes.lock().unwrap().is_empty());

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn seat_worker_filters_keyboard_history_and_preserves_order() {
        let stem = format!(
            "td-keyboard-worker-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 32, 32, 32 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(88).unwrap();
        let (receiver, stop) = subscription.split();
        let first = SurfaceKey {
            client: 88,
            object: 7,
        };
        runtime
            .commit(
                first,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let snapshot = runtime.keyboard_snapshot();
        let mut registrations = BTreeMap::new();
        registrations.insert(
            9,
            KeyboardRegistration {
                after_revision: snapshot.revision,
            },
        );
        registrations.insert(
            10,
            KeyboardRegistration {
                after_revision: snapshot.revision,
            },
        );
        let registrations = Arc::new(Mutex::new(registrations));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let worker_stop = stop.clone();
        let worker_registrations = Arc::clone(&registrations);
        let worker_outbound = Arc::clone(&outbound);
        let worker = thread::spawn(move || {
            seat_worker(
                receiver,
                worker_stop,
                worker_registrations,
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(DataObjectState::new(DataObjects::default())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(PortalManagerState::default())),
                worker_outbound,
            )
        });

        runtime
            .key(KeyInput {
                time: 54,
                key: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        let key_events = receive_messages(&mut peer, 2);
        let key_event = key_events.first().unwrap();
        assert_eq!((key_event.object, key_event.opcode), (9, 3));
        let mut key = wire::Cursor::new(&key_event.payload);
        let serial = key.u32().unwrap();
        assert_ne!(serial, 0);
        assert_eq!(key.u32().unwrap(), 54);
        assert_eq!(key.u32().unwrap(), 30);
        assert_eq!(key.u32().unwrap(), 1);
        key.finish().unwrap();
        let second_key_event = key_events.get(1).unwrap();
        assert_eq!((second_key_event.object, second_key_event.opcode), (10, 3));
        let mut second_key = wire::Cursor::new(&second_key_event.payload);
        assert_eq!(second_key.u32().unwrap(), serial);
        assert_eq!(second_key.u32().unwrap(), 54);
        assert_eq!(second_key.u32().unwrap(), 30);
        assert_eq!(second_key.u32().unwrap(), 1);
        second_key.finish().unwrap();

        let second = SurfaceKey {
            client: 88,
            object: 8,
        };
        runtime
            .commit(
                second,
                Surface::from_shm_pixels(1, 1, vec![4, 5, 6, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let focus = receive_messages(&mut peer, 6);
        assert_eq!(
            focus
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 2), (10, 2), (9, 1), (10, 1), (9, 4), (10, 4)]
        );
        let mut leave = wire::Cursor::new(&focus.first().unwrap().payload);
        let leave_serial = leave.u32().unwrap();
        assert_eq!(leave.u32().unwrap(), first.object);
        leave.finish().unwrap();
        let mut second_leave = wire::Cursor::new(&focus.get(1).unwrap().payload);
        assert_eq!(second_leave.u32().unwrap(), leave_serial);
        assert_eq!(second_leave.u32().unwrap(), first.object);
        second_leave.finish().unwrap();
        let mut enter = wire::Cursor::new(&focus.get(2).unwrap().payload);
        let enter_serial = enter.u32().unwrap();
        assert_eq!(enter.u32().unwrap(), second.object);
        assert_eq!(enter.u32().unwrap(), 4);
        assert_eq!(enter.u32().unwrap(), 30);
        enter.finish().unwrap();
        let mut second_enter = wire::Cursor::new(&focus.get(3).unwrap().payload);
        assert_eq!(second_enter.u32().unwrap(), enter_serial);
        assert_eq!(second_enter.u32().unwrap(), second.object);
        assert_eq!(second_enter.u32().unwrap(), 4);
        assert_eq!(second_enter.u32().unwrap(), 30);
        second_enter.finish().unwrap();

        stop.stop();
        runtime.unsubscribe_keyboard(88);
        assert!(worker.join().unwrap().is_ok());
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn pointer_worker_encodes_frames_versions_and_shared_serials() {
        let stem = format!(
            "td-pointer-worker-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let pointer_active = Arc::new(AtomicBool::new(true));
        let subscription = runtime
            .subscribe_input_with_activity(88, Arc::new(AtomicBool::new(false)), pointer_active)
            .unwrap();
        let (receiver, stop) = subscription.split();
        let surface = SurfaceKey {
            client: 88,
            object: 7,
        };
        runtime
            .commit(
                surface,
                Surface::from_shm_pixels(32, 32, vec![1; 32 * 32 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let rect = runtime.layout_snapshot().get(&surface).unwrap().rect;
        let pointers = Arc::new(Mutex::new(BTreeMap::from([
            (
                9,
                PointerRegistration {
                    after_revision: 0,
                    version: 7,
                },
            ),
            (
                10,
                PointerRegistration {
                    after_revision: 0,
                    version: 4,
                },
            ),
        ])));
        let pointer_authority = Arc::new(Mutex::new(None));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let worker_stop = stop.clone();
        let worker_pointers = Arc::clone(&pointers);
        let worker_authority = Arc::clone(&pointer_authority);
        let worker_outbound = Arc::clone(&outbound);
        let worker = thread::spawn(move || {
            seat_worker(
                receiver,
                worker_stop,
                Arc::new(Mutex::new(BTreeMap::new())),
                worker_pointers,
                Arc::new(Mutex::new(BTreeMap::new())),
                worker_authority,
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(DataObjectState::new(DataObjects::default())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(PortalManagerState::default())),
                worker_outbound,
            )
        });

        runtime
            .pointer_frame(
                40,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let enter = receive_messages(&mut peer, 3);
        assert_eq!(
            enter
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 0), (9, 5), (10, 0)]
        );
        let mut first = wire::Cursor::new(&enter.first().unwrap().payload);
        let serial = first.u32().unwrap();
        assert_ne!(serial, 0);
        assert_eq!(first.u32().unwrap(), surface.object);
        assert_eq!(first.i32().unwrap(), 2 * 256);
        assert_eq!(first.i32().unwrap(), 3 * 256);
        first.finish().unwrap();
        let mut second = wire::Cursor::new(&enter.get(2).unwrap().payload);
        assert_eq!(second.u32().unwrap(), serial);
        assert_eq!(second.u32().unwrap(), surface.object);
        assert_eq!(second.i32().unwrap(), 2 * 256);
        assert_eq!(second.i32().unwrap(), 3 * 256);
        second.finish().unwrap();
        assert_eq!(
            *pointer_authority.lock().unwrap(),
            Some(PointerEnterAuthority {
                serial,
                surface: surface.object,
                after_revision: 1,
            })
        );

        runtime
            .pointer_frame(41, 1, 2, &[], PointerScroll::default())
            .unwrap();
        let motion = receive_messages(&mut peer, 3);
        assert_eq!(
            motion
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 2), (9, 5), (10, 2)]
        );
        let mut first = wire::Cursor::new(&motion.first().unwrap().payload);
        assert_eq!(first.u32().unwrap(), 41);
        assert_eq!(first.i32().unwrap(), 3 * 256);
        assert_eq!(first.i32().unwrap(), 5 * 256);
        first.finish().unwrap();

        let button = PointerButtonInput {
            time: 42,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(42, 0, 0, &[button], PointerScroll::default())
            .unwrap();
        let buttons = receive_messages(&mut peer, 3);
        assert_eq!(
            buttons
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 3), (9, 5), (10, 3)]
        );
        let mut first = wire::Cursor::new(&buttons.first().unwrap().payload);
        let serial = first.u32().unwrap();
        assert_eq!(first.u32().unwrap(), 42);
        assert_eq!(first.u32().unwrap(), 272);
        assert_eq!(first.u32().unwrap(), 1);
        first.finish().unwrap();
        let mut second = wire::Cursor::new(&buttons.get(2).unwrap().payload);
        assert_eq!(second.u32().unwrap(), serial);
        assert_eq!(second.u32().unwrap(), 42);
        assert_eq!(second.u32().unwrap(), 272);
        assert_eq!(second.u32().unwrap(), 1);
        second.finish().unwrap();

        // A WHEEL over the same seat, driven from a report rather than a
        // hand-built frame: this is the only place a scroll is observed on
        // the wire from end to end, which is where the qualifiers' position
        // relative to `wl_pointer.frame` can actually be seen. The version 7
        // object gets the triple and its frame; the version 4 object gets the
        // axis alone and no frame at all.
        runtime
            .pointer_frame(
                41,
                0,
                0,
                &[],
                PointerScroll {
                    vertical: 1,
                    horizontal: 0,
                },
            )
            .unwrap();
        let scrolled = receive_messages(&mut peer, 5);
        assert_eq!(
            scrolled
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [
                (9, WL_POINTER_AXIS_SOURCE),
                (9, WL_POINTER_AXIS_DISCRETE),
                (9, 4),
                (9, 5),
                (10, 4),
            ]
        );
        // The value is the protocol's, so a wheel pushed away from the
        // operator arrives as a downward scroll — the sign flip surviving
        // every layer between the device and the socket.
        let mut axis = wire::Cursor::new(&scrolled.get(2).unwrap().payload);
        assert_eq!(axis.u32().unwrap(), 41);
        assert_eq!(axis.u32().unwrap(), 0, "vertical");
        assert_eq!(axis.i32().unwrap(), -10 * 256);
        axis.finish().unwrap();
        // No serial: the protocol gives one to the events a client may quote
        // back as authority, and a notch is not one of those.
        let mut bare = wire::Cursor::new(&scrolled.get(4).unwrap().payload);
        assert_eq!(bare.u32().unwrap(), 41);
        assert_eq!(bare.u32().unwrap(), 0);
        assert_eq!(bare.i32().unwrap(), -10 * 256);
        bare.finish().unwrap();

        stop.stop();
        runtime.unsubscribe_keyboard(88);
        assert!(worker.join().unwrap().is_ok());
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn queued_split_transition_preserves_a_new_pointer_initial_authority() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let pointers = BTreeMap::from([
            (
                9,
                PointerRegistration {
                    after_revision: 0,
                    version: 7,
                },
            ),
            (
                10,
                PointerRegistration {
                    after_revision: 7,
                    version: 7,
                },
            ),
        ]);
        let target = PointerTarget {
            surface: SurfaceKey {
                client: 88,
                object: 7,
            },
            x: 3,
            y: 5,
        };
        let leave = RoutedPointerFrame {
            revision: 6,
            client: 88,
            events: vec![PointerEvent::Leave {
                surface: SurfaceKey {
                    client: 88,
                    object: 6,
                },
            }],
        };
        let enter = RoutedPointerFrame {
            revision: 7,
            client: 88,
            events: vec![PointerEvent::Enter { target }],
        };
        let mut authority = Some(PointerEnterAuthority {
            serial: 4242,
            surface: target.surface.object,
            after_revision: 7,
        });

        send_pointer_frame(&outbound, &pointers, &mut authority, &leave).unwrap();
        let leave_events = receive_messages(&mut peer, 2);
        assert_eq!(
            leave_events
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 1), (9, 5)]
        );
        assert_eq!(
            authority,
            Some(PointerEnterAuthority {
                serial: 4242,
                surface: target.surface.object,
                after_revision: 7,
            })
        );

        send_pointer_frame(&outbound, &pointers, &mut authority, &enter).unwrap();
        let enter_events = receive_messages(&mut peer, 2);
        assert_eq!(
            enter_events
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [(9, 0), (9, 5)]
        );
        let mut enter_event = wire::Cursor::new(&enter_events.first().unwrap().payload);
        assert_eq!(enter_event.u32().unwrap(), 4242);
        assert_eq!(enter_event.u32().unwrap(), target.surface.object);
        assert_eq!(enter_event.i32().unwrap(), 3 * 256);
        assert_eq!(enter_event.i32().unwrap(), 5 * 256);
        enter_event.finish().unwrap();
        assert_eq!(
            authority,
            Some(PointerEnterAuthority {
                serial: 4242,
                surface: target.surface.object,
                after_revision: 7,
            })
        );
    }

    #[test]
    fn a_tilting_wheel_names_its_source_once_for_the_whole_frame() {
        // `axis_source` "carries the source information for all events within
        // that frame", so it belongs to the FRAME rather than to an axis — and
        // a tilting wheel is what tells the two apart, being two axis events
        // under one `wl_pointer.frame`. Sent per axis it would assert the same
        // source twice.
        use crate::pointer::{AxisStep, PointerAxis};
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let pointers = BTreeMap::from([(
            9,
            PointerRegistration {
                after_revision: 0,
                version: 5,
            },
        )]);
        let surface = SurfaceKey {
            client: 88,
            object: 7,
        };
        let both = RoutedPointerFrame {
            revision: 3,
            client: 88,
            events: vec![
                PointerEvent::Axis {
                    surface,
                    time: 12,
                    step: AxisStep::of(PointerAxis::Vertical, -1),
                },
                PointerEvent::Axis {
                    surface,
                    time: 12,
                    step: AxisStep::of(PointerAxis::Horizontal, 2),
                },
            ],
        };
        let mut authority = None;
        send_pointer_frame(&outbound, &pointers, &mut authority, &both).unwrap();
        let events = receive_messages(&mut peer, 6);
        assert_eq!(
            events
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [
                (9, WL_POINTER_AXIS_SOURCE),
                (9, WL_POINTER_AXIS_DISCRETE),
                (9, 4),
                (9, WL_POINTER_AXIS_DISCRETE),
                (9, 4),
                (9, 5),
            ],
            "the source is not once per frame"
        );

        // Each axis still names ITSELF, so the one source is not standing in
        // for a discrete event too.
        let mut first = wire::Cursor::new(&events.get(1).unwrap().payload);
        assert_eq!(first.u32().unwrap(), 0, "vertical");
        assert_eq!(first.i32().unwrap(), -1);
        first.finish().unwrap();
        let mut second = wire::Cursor::new(&events.get(3).unwrap().payload);
        assert_eq!(second.u32().unwrap(), 1, "horizontal");
        assert_eq!(second.i32().unwrap(), 2);
        second.finish().unwrap();

        // A frame with ONE axis still carries a source, or the branch above
        // would pass by never sending one at all.
        let alone = RoutedPointerFrame {
            revision: 4,
            client: 88,
            events: vec![PointerEvent::Axis {
                surface,
                time: 13,
                step: AxisStep::of(PointerAxis::Vertical, 1),
            }],
        };
        send_pointer_frame(&outbound, &pointers, &mut authority, &alone).unwrap();
        assert_eq!(
            receive_messages(&mut peer, 4)
                .iter()
                .map(|event| (event.object, event.opcode))
                .collect::<Vec<_>>(),
            [
                (9, WL_POINTER_AXIS_SOURCE),
                (9, WL_POINTER_AXIS_DISCRETE),
                (9, 4),
                (9, 5),
            ]
        );
    }

    #[test]
    fn initial_pointer_enter_gates_frame_at_version_five() {
        let target = PointerTarget {
            surface: SurfaceKey {
                client: 8,
                object: 4,
            },
            x: 3,
            y: 5,
        };
        for (version, count) in [(4, 1), (5, 2)] {
            let (server, mut peer) = UnixStream::pair().unwrap();
            let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
            send_pointer_initial(
                &outbound,
                9,
                version,
                8,
                PointerSnapshot {
                    revision: 7,
                    focus: Some(target),
                },
                Some(33),
            )
            .unwrap();
            let events = receive_messages(&mut peer, count);
            assert_eq!(
                events.first().map(|event| (event.object, event.opcode)),
                Some((9, 0))
            );
            if version >= 5 {
                assert_eq!(
                    events.get(1).map(|event| (event.object, event.opcode)),
                    Some((9, 5))
                );
            }
        }
    }

    #[test]
    fn seat_worker_distinguishes_overflow_from_requested_stop() {
        let stem = format!(
            "td-keyboard-stop-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(99).unwrap();
        let (receiver, stop) = subscription.split();
        runtime.unsubscribe_keyboard(99);
        let (server, _peer) = UnixStream::pair().unwrap();
        let error = seat_worker(
            receiver,
            stop,
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(DataObjectState::new(DataObjects::default())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(PortalManagerState::default())),
            Arc::new(Mutex::new(Outbound::for_test(server))),
        )
        .unwrap_err();
        assert!(error.contains("before client teardown"));
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn bound_seat_worker_disconnects_after_queue_overflow() {
        let stem = format!(
            "td-keyboard-overflow-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(99).unwrap();
        let (receiver, stop) = subscription.split();
        runtime
            .commit(
                SurfaceKey {
                    client: 99,
                    object: 7,
                },
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        for time in 0..=crate::runtime::MAX_PENDING_KEYBOARD_DELIVERIES {
            runtime
                .key(KeyInput {
                    time: u32::try_from(time).unwrap(),
                    key: 30,
                    state: if time % 2 == 0 {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                })
                .unwrap();
        }

        let registrations = Arc::new(Mutex::new(BTreeMap::from([(
            9,
            KeyboardRegistration { after_revision: 0 },
        )])));
        let (server, _peer) = UnixStream::pair().unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let error = supervise_seat_worker(
            99,
            receiver,
            stop,
            registrations,
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(DataObjectState::new(DataObjects::default())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(PortalManagerState::default())),
            Arc::clone(&outbound),
        )
        .unwrap_err();
        assert!(error.contains("before client teardown"));
        assert!(outbound.lock().unwrap().disconnected);
        runtime.unsubscribe_keyboard(99);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn stopped_seat_worker_clears_queued_delete_reservations() {
        let stem = format!(
            "td-keyboard-stop-delete-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(99).unwrap();
        let (receiver, stop) = subscription.split();
        let pending = Arc::new(Mutex::new(BTreeMap::new()));
        for id in [7, 8] {
            pending.lock().unwrap().insert(id, Arc::new(Mutex::new(())));
            assert!(runtime.queue_keyboard_delete(99, id).unwrap());
        }
        stop.stop();
        let (server, _peer) = UnixStream::pair().unwrap();
        assert!(seat_worker(
            receiver,
            stop,
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(None)),
            Arc::clone(&pending),
            Arc::new(DataObjectState::new(DataObjects::default())),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(Mutex::new(PortalManagerState::default())),
            Arc::new(Mutex::new(Outbound::for_test(server))),
        )
        .is_ok());
        assert!(pending.lock().unwrap().is_empty());
        runtime.unsubscribe_keyboard(99);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn shm_commit_and_transient_remap_preserve_pixels_and_workspace() {
        let stem = format!(
            "td-wayland-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            64,
            crate::scene::least_output_height(2),
            64 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        runtime.lock().unwrap().repaint().unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let thread_runtime = Arc::clone(&runtime);
        let keymap = test_keymap();
        let worker = thread::spawn(move || serve_client(server, 7, thread_runtime, keymap));

        let mut get_registry = wire::Builder::new();
        get_registry.u32(2);
        send(&mut client, 1, 1, get_registry);

        let mut bind_compositor = wire::Builder::new();
        bind_compositor.u32(GLOBAL_COMPOSITOR);
        bind_compositor.string("wl_compositor").unwrap();
        bind_compositor.u32(4);
        bind_compositor.u32(3);
        send(&mut client, 2, 0, bind_compositor);

        let mut bind_shm = wire::Builder::new();
        bind_shm.u32(GLOBAL_SHM);
        bind_shm.string("wl_shm").unwrap();
        bind_shm.u32(1);
        bind_shm.u32(4);
        send(&mut client, 2, 0, bind_shm);

        let mut create_surface = wire::Builder::new();
        create_surface.u32(5);
        send(&mut client, 3, 0, create_surface);

        let mut bind_xdg = wire::Builder::new();
        bind_xdg.u32(GLOBAL_XDG_WM_BASE);
        bind_xdg.string("xdg_wm_base").unwrap();
        bind_xdg.u32(1);
        bind_xdg.u32(8);
        send(&mut client, 2, 0, bind_xdg);

        let mut get_xdg_surface = wire::Builder::new();
        get_xdg_surface.u32(9);
        get_xdg_surface.u32(5);
        send(&mut client, 8, 2, get_xdg_surface);

        let mut get_toplevel = wire::Builder::new();
        get_toplevel.u32(10);
        send(&mut client, 9, 1, get_toplevel);
        let mut initial_detach = wire::Builder::new();
        initial_detach.u32(0);
        initial_detach.i32(0);
        initial_detach.i32(0);
        send(&mut client, 5, 1, initial_detach);
        send(&mut client, 5, 6, wire::Builder::new());

        let mut received = Vec::new();
        let mut scratch = [0u8; 4096];
        let configure = loop {
            let count = client.read(&mut scratch).unwrap();
            assert!(count > 0);
            received.extend_from_slice(scratch.get(..count).unwrap());
            let mut serial = None;
            while let Some(message) = wire::take(&mut received).unwrap() {
                if message.object == 9 && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    serial = Some(args.u32().unwrap());
                    args.finish().unwrap();
                }
            }
            if let Some(serial) = serial {
                break serial;
            }
        };
        let mut ack = wire::Builder::new();
        ack.u32(configure);
        send(&mut client, 9, 4, ack);

        let mut pixels = Vec::new();
        for _ in 0..16 * 16 {
            pixels.extend_from_slice(&[0x11u8, 0x22, 0x33, 0]);
        }
        fs::write(&pool_path, &pixels).unwrap();
        let pool = File::open(&pool_path).unwrap();
        let mut create_pool = wire::Builder::new();
        create_pool.u32(6);
        create_pool.i32(i32::try_from(pixels.len()).unwrap());
        let create_pool = create_pool.message(4, 0).unwrap();
        sys::send_with_fd(&client, &create_pool, pool.as_raw_fd()).unwrap();

        let mut create_buffer = wire::Builder::new();
        create_buffer.u32(7);
        create_buffer.i32(0);
        create_buffer.i32(16);
        create_buffer.i32(16);
        create_buffer.i32(16 * 4);
        create_buffer.u32(SHM_XRGB8888);
        send(&mut client, 6, 0, create_buffer);

        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        send(&mut client, 5, 1, attach);
        send(&mut client, 5, 6, wire::Builder::new());

        let mut saw_release = false;
        while !saw_release {
            let count = client.read(&mut scratch).unwrap();
            assert!(count > 0);
            received.extend_from_slice(scratch.get(..count).unwrap());
            while let Some(message) = wire::take(&mut received).unwrap() {
                if message.object == 7 && message.opcode == 0 {
                    saw_release = true;
                }
            }
        }
        let frame = fs::read(&framebuffer_path).unwrap();
        assert!(frame.as_chunks::<4>().0.contains(&[0x11, 0x22, 0x33, 0]));

        runtime
            .lock()
            .unwrap()
            .command(Command::MoveToWorkspace(2))
            .unwrap();
        let mut saw_hidden = false;
        let hidden_configure = loop {
            let count = client.read(&mut scratch).unwrap();
            assert!(count > 0);
            received.extend_from_slice(scratch.get(..count).unwrap());
            let mut serial = None;
            while let Some(message) = wire::take(&mut received).unwrap() {
                if message.object == 10 && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    assert!(args.i32().unwrap() > 0);
                    assert!(args.i32().unwrap() > 0);
                    let state_bytes = args.u32().unwrap();
                    for _ in 0..state_bytes / 4 {
                        args.u32().unwrap();
                    }
                    saw_hidden = state_bytes == 0;
                    args.finish().unwrap();
                } else if message.object == 9 && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    let candidate = args.u32().unwrap();
                    args.finish().unwrap();
                    if saw_hidden {
                        serial = Some(candidate);
                    }
                    saw_hidden = false;
                }
            }
            if let Some(serial) = serial {
                break serial;
            }
        };
        let mut ack = wire::Builder::new();
        ack.u32(hidden_configure);
        send(&mut client, 9, 4, ack);

        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        send(&mut client, 5, 1, detach);
        send(&mut client, 5, 6, wire::Builder::new());

        let mut remap_detach = wire::Builder::new();
        remap_detach.u32(0);
        remap_detach.i32(0);
        remap_detach.i32(0);
        send(&mut client, 5, 1, remap_detach);
        send(&mut client, 5, 6, wire::Builder::new());
        let mut saw_initial = false;
        let initial_configure = loop {
            let count = client.read(&mut scratch).unwrap();
            assert!(count > 0);
            received.extend_from_slice(scratch.get(..count).unwrap());
            let mut serial = None;
            while let Some(message) = wire::take(&mut received).unwrap() {
                if message.object == 10 && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    saw_initial = args.i32().unwrap() == 0 && args.i32().unwrap() == 0;
                    assert_eq!(args.u32().unwrap(), 0);
                    args.finish().unwrap();
                } else if message.object == 9 && message.opcode == 0 {
                    let mut args = wire::Cursor::new(&message.payload);
                    let candidate = args.u32().unwrap();
                    args.finish().unwrap();
                    if saw_initial {
                        serial = Some(candidate);
                    }
                    saw_initial = false;
                }
            }
            if let Some(serial) = serial {
                break serial;
            }
        };
        let mut ack = wire::Builder::new();
        ack.u32(initial_configure);
        send(&mut client, 9, 4, ack);

        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        send(&mut client, 5, 1, attach);
        send(&mut client, 5, 6, wire::Builder::new());
        let mut saw_second_release = false;
        while !saw_second_release {
            let count = client.read(&mut scratch).unwrap();
            assert!(count > 0);
            received.extend_from_slice(scratch.get(..count).unwrap());
            while let Some(message) = wire::take(&mut received).unwrap() {
                if message.object == 7 && message.opcode == 0 {
                    saw_second_release = true;
                }
            }
        }
        let inactive_frame = fs::read(&framebuffer_path).unwrap();
        assert!(!inactive_frame
            .as_chunks::<4>()
            .0
            .contains(&[0x11, 0x22, 0x33, 0]));
        runtime
            .lock()
            .unwrap()
            .command(Command::SwitchWorkspace(2))
            .unwrap();
        let restored_frame = fs::read(&framebuffer_path).unwrap();
        assert!(restored_frame
            .as_chunks::<4>()
            .0
            .contains(&[0x11, 0x22, 0x33, 0]));

        drop(client);
        worker.join().unwrap().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
        fs::remove_file(pool_path).unwrap();
    }

    /// YouTube's fullscreen button sends `xdg_toplevel.set_fullscreen`: a
    /// request the layout may honour or decline, as is `unset_fullscreen`,
    /// and never a protocol error. Honoured or declined, xdg-shell owes a
    /// mapped window a configure, which is what it waits on to finish the
    /// transition.
    #[test]
    fn set_fullscreen_and_unset_fullscreen_are_answered_with_a_configure() {
        const XDG_TOPLEVEL_STATE_FULLSCREEN: u32 = 2;
        let dir = crate::temp_dir::TempDir::new("td-wayland-fullscreen").unwrap();
        let framebuffer = Framebuffer::test_file(
            &dir.path().join("fb"),
            64,
            crate::scene::least_output_height(2),
            64 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        runtime.lock().unwrap().repaint().unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let thread_runtime = Arc::clone(&runtime);
        let keymap = test_keymap();
        let worker = thread::spawn(move || serve_client(server, 7, thread_runtime, keymap));

        let mut get_registry = wire::Builder::new();
        get_registry.u32(2);
        send(&mut client, 1, 1, get_registry);
        let mut bind_compositor = wire::Builder::new();
        bind_compositor.u32(GLOBAL_COMPOSITOR);
        bind_compositor.string("wl_compositor").unwrap();
        bind_compositor.u32(4);
        bind_compositor.u32(3);
        send(&mut client, 2, 0, bind_compositor);
        let mut bind_shm = wire::Builder::new();
        bind_shm.u32(GLOBAL_SHM);
        bind_shm.string("wl_shm").unwrap();
        bind_shm.u32(1);
        bind_shm.u32(4);
        send(&mut client, 2, 0, bind_shm);
        let mut create_surface = wire::Builder::new();
        create_surface.u32(5);
        send(&mut client, 3, 0, create_surface);
        let mut bind_xdg = wire::Builder::new();
        bind_xdg.u32(GLOBAL_XDG_WM_BASE);
        bind_xdg.string("xdg_wm_base").unwrap();
        bind_xdg.u32(1);
        bind_xdg.u32(8);
        send(&mut client, 2, 0, bind_xdg);
        let mut get_xdg_surface = wire::Builder::new();
        get_xdg_surface.u32(9);
        get_xdg_surface.u32(5);
        send(&mut client, 8, 2, get_xdg_surface);
        let mut get_toplevel = wire::Builder::new();
        get_toplevel.u32(10);
        send(&mut client, 9, 1, get_toplevel);
        let mut initial_detach = wire::Builder::new();
        initial_detach.u32(0);
        initial_detach.i32(0);
        initial_detach.i32(0);
        send(&mut client, 5, 1, initial_detach);
        send(&mut client, 5, 6, wire::Builder::new());

        let mut received = Vec::new();
        // The next xdg_surface.configure's serial and whether the
        // xdg_toplevel.configure before it carried FULLSCREEN, refusing any
        // wl_display.error on the way.
        let mut next = |client: &mut UnixStream, step: &str| -> (u32, bool) {
            let mut scratch = [0u8; 4096];
            let mut fullscreen = false;
            loop {
                while let Some(message) = wire::take(&mut received).unwrap() {
                    assert!(
                        !(message.object == 1 && message.opcode == 0),
                        "wl_display.error during {step}: {:?}",
                        message.payload
                    );
                    if message.object == 10 && message.opcode == 0 {
                        let mut args = wire::Cursor::new(&message.payload);
                        args.i32().unwrap();
                        args.i32().unwrap();
                        let state_bytes = args.u32().unwrap();
                        fullscreen = false;
                        for _ in 0..state_bytes / 4 {
                            fullscreen |= args.u32().unwrap() == XDG_TOPLEVEL_STATE_FULLSCREEN;
                        }
                    } else if message.object == 9 && message.opcode == 0 {
                        let mut args = wire::Cursor::new(&message.payload);
                        return (args.u32().unwrap(), fullscreen);
                    }
                }
                let count = client
                    .read(&mut scratch)
                    .unwrap_or_else(|error| panic!("waiting for {step}: {error}"));
                assert!(
                    count > 0,
                    "the compositor closed the connection during {step}"
                );
                received.extend_from_slice(scratch.get(..count).unwrap());
            }
        };
        let ack = |client: &mut UnixStream, serial: u32| {
            let mut ack = wire::Builder::new();
            ack.u32(serial);
            send(client, 9, 4, ack);
        };
        let (initial, _) = next(&mut client, "the initial configure");
        ack(&mut client, initial);

        // Map the window with one buffer, so it is the focused tile.
        let pixels = [0x11u8, 0x22, 0x33, 0].repeat(16 * 16);
        let pool_path = dir.path().join("pool");
        fs::write(&pool_path, &pixels).unwrap();
        let pool = File::open(&pool_path).unwrap();
        let mut create_pool = wire::Builder::new();
        create_pool.u32(6);
        create_pool.i32(i32::try_from(pixels.len()).unwrap());
        let create_pool = create_pool.message(4, 0).unwrap();
        sys::send_with_fd(&client, &create_pool, pool.as_raw_fd()).unwrap();
        let mut create_buffer = wire::Builder::new();
        create_buffer.u32(7);
        create_buffer.i32(0);
        create_buffer.i32(16);
        create_buffer.i32(16);
        create_buffer.i32(16 * 4);
        create_buffer.u32(SHM_XRGB8888);
        send(&mut client, 6, 0, create_buffer);
        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        send(&mut client, 5, 1, attach);
        send(&mut client, 5, 6, wire::Builder::new());
        let (mapped, fullscreen) = next(&mut client, "the mapped configure");
        assert!(!fullscreen);
        ack(&mut client, mapped);

        // Honoured: the window in use takes the screen.
        let mut set_fullscreen = wire::Builder::new();
        set_fullscreen.u32(0);
        send(&mut client, 10, 11, set_fullscreen);
        let (entered, fullscreen) = next(&mut client, "set_fullscreen's configure");
        assert!(fullscreen, "the configure did not carry FULLSCREEN");
        ack(&mut client, entered);

        // Declined (it already is): still answered, still fullscreen.
        let mut again = wire::Builder::new();
        again.u32(0);
        send(&mut client, 10, 11, again);
        let (declined, fullscreen) = next(&mut client, "a declined set_fullscreen's configure");
        assert!(declined > entered && fullscreen);
        ack(&mut client, declined);

        send(&mut client, 10, 12, wire::Builder::new());
        let (left, fullscreen) = next(&mut client, "unset_fullscreen's configure");
        assert!(left > declined && !fullscreen);
        ack(&mut client, left);

        drop(client);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn td_ui_demo_completes_the_real_server_handshake_and_frame() {
        let stem = format!(
            "td-ui-demo-integration-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 640, 400 + BAR_HEIGHT, 640 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        runtime.lock().unwrap().repaint().unwrap();
        let (server, client) = UnixStream::pair().unwrap();
        let thread_runtime = Arc::clone(&runtime);
        let keymap = test_keymap();
        let worker = thread::spawn(move || serve_client(server, 77, thread_runtime, keymap));

        let mut connected = crate::client::present_for_test(client, &std::env::temp_dir()).unwrap();
        let frame = fs::read(&framebuffer_path).unwrap();
        assert!(frame.as_chunks::<4>().0.contains(&[0x78, 0x46, 0xe8, 0]));
        assert_eq!(
            runtime.lock().unwrap().surface_size(SurfaceKey {
                client: 77,
                object: 7,
            }),
            Some((
                640 - 2 * crate::scene::GAP,
                400 - 2 * crate::scene::GAP - crate::scene::TITLE_HEIGHT
            ))
        );

        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: 88,
                    object: 1,
                },
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        connected
            .wait_for(
                (
                    (640 - 3 * crate::scene::GAP) / 2,
                    400 - 2 * crate::scene::GAP - crate::scene::TITLE_HEIGHT,
                ),
                false,
                false,
            )
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().surface_size(SurfaceKey {
                client: 77,
                object: 7,
            }),
            Some((
                (640 - 3 * crate::scene::GAP) / 2,
                400 - 2 * crate::scene::GAP - crate::scene::TITLE_HEIGHT
            ))
        );

        runtime
            .lock()
            .unwrap()
            .command(Command::Focus(Direction::Left))
            .unwrap();
        connected
            .wait_for(
                (
                    (640 - 3 * crate::scene::GAP) / 2,
                    400 - 2 * crate::scene::GAP - crate::scene::TITLE_HEIGHT,
                ),
                true,
                false,
            )
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .command(Command::ToggleFullscreen)
            .unwrap();
        connected.wait_for((640, 400), true, true).unwrap();
        runtime
            .lock()
            .unwrap()
            .command(Command::SwitchWorkspace(2))
            .unwrap();
        connected.wait_for((640, 400), false, false).unwrap();
        runtime
            .lock()
            .unwrap()
            .command(Command::SwitchWorkspace(1))
            .unwrap();
        connected.wait_for((640, 400), true, true).unwrap();
        let before_input = fs::read(&framebuffer_path).unwrap();
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                100,
                40,
                // Past the status bar, so the LOCAL coordinate the client is
                // asserted to receive is still (40, 40).
                40 + i32::try_from(BAR_HEIGHT).unwrap(),
                &[PointerButtonInput {
                    time: 100,
                    button: 0x110,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        // Motion owes a paint rather than taking one; the reader batch flushes.
        assert_eq!(fs::read(&framebuffer_path).unwrap(), before_input);
        runtime.lock().unwrap().flush_paint().unwrap();
        let compositor_pointer_frame = fs::read(&framebuffer_path).unwrap();
        assert_ne!(compositor_pointer_frame, before_input);
        connected
            .wait_for_pointer((40 * 256, 40 * 256), 0x110)
            .unwrap();
        let pointer_frame = fs::read(&framebuffer_path).unwrap();
        assert_ne!(pointer_frame, compositor_pointer_frame);

        runtime
            .lock()
            .unwrap()
            .key(KeyInput {
                time: 101,
                key: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        connected
            .wait_for_key(30, crate::ui::UiKeyState::Pressed)
            .unwrap();
        let frame = fs::read(&framebuffer_path).unwrap();
        assert_ne!(frame, pointer_frame);

        drop(connected);
        worker.join().unwrap().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// `Super+q`'s request reaches the focused client as the protocol's
    /// `xdg_toplevel.close`, on the real connection, and only once.
    #[test]
    fn a_close_request_reaches_the_focused_toplevel_on_the_wire() {
        let dir = crate::temp_dir::TempDir::new("td-wayland-close").unwrap();
        let framebuffer_path = dir.path().join("fb");
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 640, 400 + BAR_HEIGHT, 640 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        runtime.lock().unwrap().repaint().unwrap();
        let (server, client) = UnixStream::pair().unwrap();
        let thread_runtime = Arc::clone(&runtime);
        let keymap = test_keymap();
        let worker = thread::spawn(move || serve_client(server, 77, thread_runtime, keymap));
        let mut connected = crate::client::present_for_test(client, dir.path()).unwrap();
        assert_eq!(
            runtime.lock().unwrap().focused_toplevel(),
            Some(SurfaceKey {
                client: 77,
                object: 7,
            })
        );
        assert!(runtime.lock().unwrap().close_focused());
        // A size the demo is never given: the wait ends only at an event
        // the demo refuses, which is the close.
        let error = connected.wait_for((1, 1), true, true).unwrap_err();
        assert_eq!(error, "compositor requested that the demo close");
        assert!(runtime.lock().unwrap().take_close_requests(77).is_empty());
        drop(connected);
        worker.join().unwrap().unwrap();
    }

    /// `set_title` was read for wire validity and dropped, so nothing the
    /// compositor held could name a window. This drives the real request
    /// through `dispatch` rather than calling `Scene::set_title`, because what
    /// broke before was the ARM and not the storage.
    #[test]
    fn set_title_and_observed_app_id_reach_separate_runtime_state() {
        let stem = format!(
            "td-wayland-set-title-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 800, 600, 800 * 4).unwrap();
        let mut observed_runtime = Runtime::new(framebuffer);
        let (wake, ready) = std::sync::mpsc::sync_channel(1);
        observed_runtime
            .watch_application(
                "org.td.terminal".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let runtime = Arc::new(Mutex::new(observed_runtime));
        let key = SurfaceKey {
            client: 88,
            object: 5,
        };
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client
            .insert(
                9,
                Object::XdgSurface {
                    surface: 5,
                    wm_base: 50,
                    role_object: Some(RoleObject::Toplevel(10)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                10,
                Object::XdgToplevel {
                    xdg_surface: 9,
                    decoration: None,
                },
            )
            .unwrap();

        let mut title = wire::Builder::new();
        title.string("TD-TERM").unwrap();
        client
            .dispatch(request(10, 2, title).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().title(key),
            Some("TD-TERM".to_string())
        );

        // The title follows the toplevel, so a second one replaces it.
        let mut renamed = wire::Builder::new();
        renamed.string("TD-TERM - BUILD").unwrap();
        client
            .dispatch(request(10, 2, renamed).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().title(key),
            Some("TD-TERM - BUILD".to_string())
        );

        // set_app_id remains separate from the title. Its exact match only
        // makes this surface a candidate for the boot observer.
        let mut app_id = wire::Builder::new();
        app_id.string("org.td.terminal").unwrap();
        client
            .dispatch(request(10, 3, app_id).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().title(key),
            Some("TD-TERM - BUILD".to_string())
        );
        let mut locked = runtime.lock().unwrap();
        locked.begin_compound_commit().unwrap();
        locked
            .apply_commit(
                key,
                Some({
                    let mut pixels = Vec::with_capacity(40_000);
                    for _ in 0..100 {
                        pixels.extend([0xff, 0x00, 0xff, 0].repeat(50));
                        pixels.extend([0x00, 0xff, 0x00, 0].repeat(50));
                    }
                    Surface::from_shm_pixels(100, 100, pixels, SHM_XRGB8888).unwrap()
                }),
                None,
                None,
            )
            .unwrap();
        assert!(ready.try_recv().is_err());
        locked.finish_compound_commit().unwrap();
        drop(locked);
        let evidence = ready.try_recv().unwrap();
        assert_eq!(evidence.app_id, "org.td.terminal");
        assert_eq!(evidence.content_rgbs, APPLICATION_CONTENT_RGBS);
        assert_eq!(evidence.content_pixels, [5_000; 2]);

        // Destroying the TOPLEVEL takes the name, where unmapping its surface
        // does not. The wl_surface outlives the role object, so a toplevel
        // created on it next must not inherit this one's name.
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(runtime.lock().unwrap().title(key), None);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A client, its runtime, and a toplevel on a surface with no pixels — the
    /// state the decoration and window-geometry tests both start from, which is
    /// why it is named for the window rather than for either interface. The peer
    /// is returned so a test can read what the compositor sent, and the
    /// framebuffer path so it can be cleaned up.
    fn toplevel_fixture(stem: &str) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf) {
        let stem = format!(
            "td-wayland-{stem}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        // A REAL shell object, and deliberately not 12: the decoration tests
        // give that id a decoration, so a fixture claiming it as the surface's
        // xdg_wm_base would have the error tests agreeing with a number that
        // names the wrong interface. Two fixtures with two shell objects is
        // also what makes "the error names the surface's OWN one" testable.
        client.insert(50, Object::XdgWmBase).unwrap();
        client
            .insert(
                9,
                Object::XdgSurface {
                    surface: 5,
                    wm_base: 50,
                    role_object: Some(RoleObject::Toplevel(10)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                10,
                Object::XdgToplevel {
                    xdg_surface: 9,
                    decoration: None,
                },
            )
            .unwrap();
        client.insert(11, Object::DecorationManager).unwrap();
        (client, peer, runtime, framebuffer_path)
    }

    fn install_foreign_toplevel(
        client: &mut Client,
        surface: u32,
        xdg_surface: u32,
        toplevel: u32,
        wm_base: u32,
    ) {
        client
            .insert(
                surface,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Xdg(xdg_surface)),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        client.insert(wm_base, Object::XdgWmBase).unwrap();
        client
            .insert(
                xdg_surface,
                Object::XdgSurface {
                    surface,
                    wm_base,
                    role_object: Some(RoleObject::Toplevel(toplevel)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                toplevel,
                Object::XdgToplevel {
                    xdg_surface,
                    decoration: None,
                },
            )
            .unwrap();
    }

    /// `get_toplevel_decoration(id, toplevel)` on the manager at object 11.
    fn get_decoration(client: &mut Client, id: u32, toplevel: u32) -> Result<(), String> {
        let mut request_body = wire::Builder::new();
        request_body.u32(id);
        request_body.u32(toplevel);
        client.dispatch(request(11, 1, request_body).unwrap(), &mut VecDeque::new())
    }

    /// The mode carried by the next `configure`, which is the only event this
    /// interface has — so a message arriving on the decoration object at all is
    /// one of these.
    fn configured_mode(peer: &mut UnixStream, decoration: u32) -> u32 {
        let messages = receive_messages(peer, 1);
        let message = messages.first().unwrap();
        assert_eq!(message.object, decoration);
        assert_eq!(message.opcode, DECORATION_CONFIGURE);
        let mut payload = wire::Cursor::new(&message.payload);
        let mode = payload.u32().unwrap();
        payload.finish().unwrap();
        mode
    }

    /// The other half of the pair below: this one drives the real bind arm and
    /// the descriptor LOOKUP, which the encoding test bypasses.
    ///
    /// It can only ever see `FIRST`/`Normal`/scale 1, so it cannot tell the
    /// descriptor from the literals it replaced — that is the encoding test's
    /// job. What it holds is that `send_output` asks the RUNTIME: the mode
    /// carries 120x(80+BAR_HEIGHT), which is the test backend's size and
    /// appears in no literal, so a `send_output` that built a fixed descriptor
    /// of its own would fail here.
    #[test]
    fn binding_wl_output_reports_the_runtimes_own_output() {
        let stem = format!(
            "td-wayland-output-bind-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let described = runtime.lock().unwrap().output();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(90, server, runtime, test_keymap()).unwrap();

        client
            .bind_global(GLOBAL_OUTPUT, "wl_output", 4, 7)
            .unwrap();

        let events = receive_messages(&mut peer, 6);
        assert_eq!(
            events.iter().map(|m| m.opcode).collect::<Vec<u16>>(),
            vec![0, 1, 3, 4, 5, 2]
        );
        let mut mode = wire::Cursor::new(&events[1].payload);
        assert_eq!(mode.u32().unwrap(), 3);
        let width = mode.i32().unwrap();
        let height = mode.i32().unwrap();
        mode.i32().unwrap();
        mode.finish().unwrap();
        assert_eq!(usize::try_from(width).unwrap(), described.dimensions.width);
        assert_eq!(
            usize::try_from(height).unwrap(),
            described.dimensions.height
        );
        assert_eq!(
            (width, height),
            (120, 80 + i32::try_from(BAR_HEIGHT).unwrap())
        );
    }

    /// applications/hardware-rendering.md's output-identity row: the wl_output events are the
    /// DESCRIPTOR's values.
    ///
    /// Encoded against an output the one backend cannot report — a rotated,
    /// scale-3 second output — because at `FIRST`/`Normal`/scale 1 every
    /// field this commit changed is satisfied by the literal it replaced, and
    /// a test that cannot tell the two apart proves nothing about the change.
    ///
    /// The mode assertion is the sharpest: 800x600 is the SCANOUT size, and a
    /// `send_output` that sent the logical size would put 200x266 on the wire
    /// here, so this pins the choice the commit had to make rather than
    /// merely reporting it.
    #[test]
    fn the_output_events_carry_the_descriptors_values_not_literals() {
        let stem = format!(
            "td-wayland-output-desc-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(89, server, runtime, test_keymap()).unwrap();

        let described = Output {
            id: crate::output::OutputId::new(7),
            dimensions: OutputDimensions {
                width: 800,
                height: 600,
            },
            scale: crate::output::OutputScale::new(3).unwrap(),
            transform: crate::output::OutputTransform::Rotate90,
        };
        let object = 7;
        client.send_described_output(object, 4, &described).unwrap();

        // geometry, mode, scale, name, description, done.
        let events = receive_messages(&mut peer, 6);
        assert_eq!(
            events.iter().map(|m| m.opcode).collect::<Vec<u16>>(),
            vec![0, 1, 3, 4, 5, 2]
        );

        let mut geometry = wire::Cursor::new(&events[0].payload);
        for _ in 0..5 {
            geometry.i32().unwrap();
        }
        geometry.string().unwrap();
        geometry.string().unwrap();
        assert_eq!(geometry.i32().unwrap(), 1);
        geometry.finish().unwrap();

        let mut mode = wire::Cursor::new(&events[1].payload);
        assert_eq!(mode.u32().unwrap(), 3);
        assert_eq!((mode.i32().unwrap(), mode.i32().unwrap()), (800, 600));
        mode.i32().unwrap();
        mode.finish().unwrap();

        let mut scale = wire::Cursor::new(&events[2].payload);
        assert_eq!(scale.i32().unwrap(), 3);
        scale.finish().unwrap();

        let mut name = wire::Cursor::new(&events[3].payload);
        assert_eq!(name.string().unwrap(), "TD-7");
        name.finish().unwrap();

        let mut description = wire::Cursor::new(&events[4].payload);
        assert_eq!(description.string().unwrap(), "td software framebuffer");
        description.finish().unwrap();
        wire::Cursor::new(&events[5].payload).finish().unwrap();
    }

    /// applications/wayland-gap.md states td's advertised globals as a fact about
    /// this function, and a table in a document cannot notice when the code
    /// moves under it. This is that claim as a test: the SET, the order, the
    /// name each is advertised under and the version each is offered at.
    #[test]
    fn the_registry_advertises_exactly_the_globals_td_serves() {
        let stem = format!(
            "td-wayland-globals-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, runtime, test_keymap()).unwrap();
        client.advertise_globals(2).unwrap();

        let globals = receive_messages(&mut peer, GLOBAL_COUNT);
        let advertised: Vec<(u32, String, u32)> = globals
            .iter()
            .map(|message| {
                let mut payload = wire::Cursor::new(&message.payload);
                let name = payload.u32().unwrap();
                let interface = payload.string().unwrap();
                let version = payload.u32().unwrap();
                payload.finish().unwrap();
                (name, interface, version)
            })
            .collect();
        assert_eq!(
            advertised,
            vec![
                (GLOBAL_COMPOSITOR, "wl_compositor".to_string(), 4),
                (GLOBAL_SUBCOMPOSITOR, "wl_subcompositor".to_string(), 1),
                (GLOBAL_SHM, "wl_shm".to_string(), 1),
                (GLOBAL_OUTPUT, "wl_output".to_string(), 4),
                (GLOBAL_XDG_WM_BASE, "xdg_wm_base".to_string(), 1),
                (
                    GLOBAL_DECORATION,
                    "zxdg_decoration_manager_v1".to_string(),
                    1
                ),
                (
                    GLOBAL_DATA_DEVICE_MANAGER,
                    "wl_data_device_manager".to_string(),
                    DATA_DEVICE_MANAGER_VERSION
                ),
                (
                    GLOBAL_XDG_EXPORTER,
                    "zxdg_exporter_v2".to_string(),
                    XDG_FOREIGN_VERSION
                ),
                (
                    GLOBAL_XDG_IMPORTER,
                    "zxdg_importer_v2".to_string(),
                    XDG_FOREIGN_VERSION
                ),
                (GLOBAL_SEAT, "wl_seat".to_string(), SEAT_VERSION),
            ]
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    #[test]
    fn the_private_registry_alone_advertises_and_binds_the_portal_manager() {
        let stem = format!(
            "td-wayland-private-globals-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));

        let (public_server, _public_peer) = UnixStream::pair().unwrap();
        let mut public =
            Client::new(88, public_server, Arc::clone(&runtime), test_keymap()).unwrap();
        assert!(public
            .bind_global(GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1", 1, 20,)
            .is_err());

        let (portal_server, mut portal_peer) = UnixStream::pair().unwrap();
        portal_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut portal = Client::new_portal(89, portal_server, runtime, test_keymap()).unwrap();
        portal.advertise_globals(2).unwrap();
        let globals = receive_messages(&mut portal_peer, PRIVATE_GLOBAL_COUNT);
        let manager = globals.last().unwrap();
        let mut payload = wire::Cursor::new(&manager.payload);
        assert_eq!(payload.u32().unwrap(), GLOBAL_PORTAL_MANAGER);
        assert_eq!(payload.string().unwrap(), "td_portal_manager_v1");
        assert_eq!(payload.u32().unwrap(), 2);
        payload.finish().unwrap();
        // The portal ships with the compositor: only the version both
        // speak binds.
        assert!(portal
            .bind_global(GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1", 1, 21)
            .is_err());
        portal
            .bind_global(GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1", 2, 20)
            .unwrap();
        assert!(matches!(
            portal.objects.get(&20),
            Some(Object::PortalManager { .. })
        ));

        let _ = fs::remove_file(framebuffer_path);
    }

    #[test]
    fn private_portal_peer_admission_is_exactly_uid_991() {
        assert_eq!(require_portal_peer(PORTAL_UID), Ok(()));
        assert!(require_portal_peer(0).is_err());
        assert!(require_portal_peer(1000).is_err());
        assert!(require_portal_peer(PORTAL_UID + 1).is_err());
    }

    #[test]
    fn session_admission_precedes_public_protocol_and_portal_timeouts() {
        for access in [ClientAccess::Public, ClientAccess::Portal] {
            let (stream, _peer) = UnixStream::pair().unwrap();
            let uid = sys::peer_uid(&stream).unwrap();
            let inspection = stream.try_clone().unwrap();
            let timeout = Duration::from_millis(25);
            let prepared =
                prepare_client_stream(stream, access, timeout, SocketPolicy::HumanSession);
            assert_eq!(
                prepared.is_ok(),
                uid == if access == ClientAccess::Public {
                    1000
                } else {
                    PORTAL_UID
                }
            );
            let expected = if uid == PORTAL_UID && access == ClientAccess::Portal {
                Some(timeout)
            } else {
                None
            };
            assert_eq!(inspection.read_timeout().unwrap(), expected);
            assert_eq!(inspection.write_timeout().unwrap(), None);
        }
    }

    #[test]
    fn client_stream_preparation_composes_peer_authentication_and_timeouts() {
        let timeout = Duration::from_millis(25);
        let (public, _public_peer) = UnixStream::pair().unwrap();
        let public =
            prepare_client_stream(public, ClientAccess::Public, timeout, SocketPolicy::Private)
                .unwrap();
        assert_eq!(public.read_timeout().unwrap(), None);
        assert_eq!(public.write_timeout().unwrap(), None);

        let (portal, _portal_peer) = UnixStream::pair().unwrap();
        let uid = sys::peer_uid(&portal).unwrap();
        let inspection = portal.try_clone().unwrap();
        let prepared =
            prepare_client_stream(portal, ClientAccess::Portal, timeout, SocketPolicy::Private);
        if uid == PORTAL_UID {
            let prepared = prepared.unwrap();
            assert_eq!(prepared.read_timeout().unwrap(), Some(timeout));
            assert_eq!(prepared.write_timeout().unwrap(), None);
        } else {
            let error = prepared.unwrap_err();
            assert!(error.contains(&format!("reject peer uid {uid}")), "{error}");
            assert_eq!(inspection.read_timeout().unwrap(), None);
            assert_eq!(inspection.write_timeout().unwrap(), None);
        }
    }

    #[test]
    fn portal_manager_parents_and_dismisses_a_constructed_toplevel_on_the_wire() {
        let stem = format!(
            "td-wayland-portal-dialog-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let mut runtime_state = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 89,
            object: 5,
        };
        runtime_state
            .commit(
                parent,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        runtime_state
            .commit(
                dialog,
                Surface::from_shm_pixels(1, 1, vec![4, 5, 6, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        runtime_state
            .export_foreign_toplevel(parent, "portal-parent".to_string())
            .unwrap();
        let runtime = Arc::new(Mutex::new(runtime_state));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client =
            Client::new_portal(89, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let surface = SurfaceState {
            role: Some(SurfaceRole::Xdg(6)),
            ..SurfaceState::default()
        };
        client.insert(5, Object::Surface(surface)).unwrap();
        client
            .insert(
                6,
                Object::XdgSurface {
                    surface: 5,
                    wm_base: 8,
                    role_object: Some(RoleObject::Toplevel(7)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                7,
                Object::XdgToplevel {
                    xdg_surface: 6,
                    decoration: None,
                },
            )
            .unwrap();
        client.create_portal_manager(20).unwrap();
        let subscription = runtime.lock().unwrap().subscribe_keyboard(89).unwrap();
        let (receiver, stop) = subscription.split();
        let worker_stop = stop.clone();
        let worker = thread::spawn({
            let keyboards = Arc::clone(&client.keyboards);
            let pointers = Arc::clone(&client.pointers);
            let popups = Arc::clone(&client.popups);
            let pointer_authority = Arc::clone(&client.pointer_authority);
            let pending_deletes = Arc::clone(&client.pending_deletes);
            let data = Arc::clone(&client.data_objects);
            let imports = Arc::clone(&client.foreign_imports);
            let managers = Arc::clone(&client.portal_managers);
            let outbound = Arc::clone(&client.outbound);
            move || {
                seat_worker(
                    receiver,
                    worker_stop,
                    keyboards,
                    pointers,
                    popups,
                    pointer_authority,
                    pending_deletes,
                    data,
                    imports,
                    managers,
                    outbound,
                )
            }
        });

        let mut get = wire::Builder::new();
        get.u32(5);
        get.string("portal-parent").unwrap();
        get.u32(0);
        client
            .dispatch(request(20, 0, get).unwrap(), &mut VecDeque::new())
            .unwrap();
        let state = receive_messages(&mut peer, 1);
        let mut payload = wire::Cursor::new(&state.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 5);
        assert_eq!(payload.u32().unwrap(), PORTAL_DIALOG_PARENTED);
        payload.finish().unwrap();
        assert_eq!(
            runtime.lock().unwrap().effective_toplevel_parent(dialog),
            Some(parent)
        );

        runtime
            .lock()
            .unwrap()
            .destroy_foreign_export("portal-parent");
        let state = receive_messages(&mut peer, 1);
        let mut payload = wire::Cursor::new(&state.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 5);
        assert_eq!(payload.u32().unwrap(), PORTAL_DIALOG_STANDALONE);
        payload.finish().unwrap();
        assert_eq!(
            runtime.lock().unwrap().effective_toplevel_parent(dialog),
            None
        );

        runtime
            .lock()
            .unwrap()
            .export_foreign_toplevel(parent, "portal-parent".to_string())
            .unwrap();
        let mut get = wire::Builder::new();
        get.u32(5);
        get.string("portal-parent").unwrap();
        get.u32(0);
        client
            .dispatch(request(20, 0, get).unwrap(), &mut VecDeque::new())
            .unwrap();
        let state = receive_messages(&mut peer, 1);
        let mut payload = wire::Cursor::new(&state.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 5);
        assert_eq!(payload.u32().unwrap(), PORTAL_DIALOG_PARENTED);
        payload.finish().unwrap();

        let mut dismiss = wire::Builder::new();
        dismiss.u32(5);
        client
            .dispatch(request(20, 1, dismiss).unwrap(), &mut VecDeque::new())
            .unwrap();
        let state = receive_messages(&mut peer, 1);
        let mut payload = wire::Cursor::new(&state.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 5);
        assert_eq!(payload.u32().unwrap(), PORTAL_DIALOG_DISMISSED);
        payload.finish().unwrap();
        assert_eq!(
            runtime.lock().unwrap().effective_toplevel_parent(dialog),
            None
        );

        let mut get = wire::Builder::new();
        get.u32(5);
        get.string("portal-parent").unwrap();
        get.u32(0);
        client
            .dispatch(request(20, 0, get).unwrap(), &mut VecDeque::new())
            .unwrap();
        let state = receive_messages(&mut peer, 1);
        let mut payload = wire::Cursor::new(&state.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 5);
        assert_eq!(payload.u32().unwrap(), PORTAL_DIALOG_PARENTED);
        payload.finish().unwrap();
        assert_eq!(client.portal_managers.lock().unwrap().dialogs.len(), 1);
        for object in [7, 6, 5] {
            client
                .dispatch(
                    request(object, 0, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        }
        assert!(client.portal_managers.lock().unwrap().dialogs.is_empty());

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(89);
        worker.join().unwrap().unwrap();
        let _ = fs::remove_file(framebuffer_path);
    }

    /// An answer reaches only the choice object it is for, once: a
    /// destroyed and reused id, or a second answer, sends nothing.
    #[test]
    fn a_choice_answer_reaches_only_its_live_object_once() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let live = PortalChoiceIdentity {
            client: 89,
            object: 21,
            generation: 2,
        };
        let stale = PortalChoiceIdentity {
            generation: 1,
            ..live
        };
        let managers = Arc::new(Mutex::new(PortalManagerState {
            choice: Some(live),
            ..PortalManagerState::default()
        }));
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        send_portal_choice(&managers, &outbound, stale, &ChoiceAnswer::Cancelled).unwrap();
        let chosen = ChoiceAnswer::Chosen("firefox");
        send_portal_choice(&managers, &outbound, live, &chosen).unwrap();
        send_portal_choice(&managers, &outbound, live, &ChoiceAnswer::Refused).unwrap();
        let answers = receive_messages(&mut peer, 1);
        let answer = answers.first().unwrap();
        assert_eq!((answer.object, answer.opcode), (21, PORTAL_CHOICE_CHOSEN));
        let mut payload = wire::Cursor::new(&answer.payload);
        assert_eq!(payload.string().unwrap(), "firefox");
        payload.finish().unwrap();
        let mut rest = [0u8; 64];
        assert!(peer.read(&mut rest).is_err(), "a second answer was sent");
        assert!(managers.lock().unwrap().choice.is_none());
    }

    /// `choose_handler` is held to the card's bounds as a protocol error, so
    /// a compromised portal's text never reaches the runtime, and a valid
    /// one makes a choice object its destruction withdraws.
    #[test]
    fn choose_handler_admits_only_bounded_requests() {
        let dir = crate::temp_dir::TempDir::new("td-server-open-with").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let choose = |names: &str, caller: &str, file: &str| {
            let mut body = wire::Builder::new();
            body.u32(21);
            body.string(names).unwrap();
            body.string(caller).unwrap();
            body.string(file).unwrap();
            request(20, 3, body).unwrap()
        };
        for (id, (names, caller, file)) in (100..).zip([
            ("pdf firefox", "mail", "a b.pdf"),
            ("pdf firefox", "mail", ".."),
            ("pdf firefox", "Mail!", "a.pdf"),
            ("", "mail", "a.pdf"),
            ("a b c d e", "mail", "a.pdf"),
        ]) {
            let (stream, _peer) = UnixStream::pair().unwrap();
            let mut portal =
                Client::new_portal(id, stream, Arc::clone(&runtime), test_keymap()).unwrap();
            portal
                .bind_global(GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1", 2, 20)
                .unwrap();
            let refused = portal.dispatch(choose(names, caller, file), &mut VecDeque::new());
            assert!(refused.is_err(), "{names:?} {caller:?} {file:?}");
            assert_eq!(
                portal.protocol_error_code,
                PORTAL_MANAGER_ERROR_INVALID_CHOICE
            );
            assert!(portal.objects.get(&21).is_none());
        }
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut portal =
            Client::new_portal(89, stream, Arc::clone(&runtime), test_keymap()).unwrap();
        portal
            .bind_global(GLOBAL_PORTAL_MANAGER, "td_portal_manager_v1", 2, 20)
            .unwrap();
        portal
            .dispatch(choose("pdf firefox", "", "a.pdf"), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            portal.objects.get(&21),
            Some(Object::PortalChoice { .. })
        ));
        // A second request while the first is unanswered is refused on its
        // own object, and the first keeps its claim to an answer.
        let live = portal.portal_managers.lock().unwrap().choice;
        let mut second = wire::Builder::new();
        second.u32(22);
        second.string("firefox").unwrap();
        second.string("").unwrap();
        second.string("b.pdf").unwrap();
        portal
            .dispatch(request(20, 3, second).unwrap(), &mut VecDeque::new())
            .unwrap();
        let answers = receive_messages(&mut peer, 1);
        let answer = answers.first().unwrap();
        assert_eq!((answer.object, answer.opcode), (22, PORTAL_CHOICE_REFUSED));
        assert_eq!(portal.portal_managers.lock().unwrap().choice, live);
        assert_eq!(live.map(|identity| identity.object), Some(21));
        portal
            .dispatch(
                request(22, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(portal.portal_managers.lock().unwrap().choice, live);
        portal
            .dispatch(
                request(21, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(portal.objects.get(&21).is_none());
        assert!(portal.portal_managers.lock().unwrap().choice.is_none());
    }

    #[test]
    fn portal_revocation_delivery_ignores_a_reused_manager_id() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let stale = PortalManagerIdentity {
            client: 89,
            object: 20,
            generation: 1,
        };
        let live = PortalManagerIdentity {
            generation: 2,
            ..stale
        };
        let managers = Arc::new(Mutex::new(PortalManagerState {
            managers: BTreeMap::from([(20, live)]),
            dialogs: BTreeMap::from([(6, (live, 4))]),
            choice: None,
        }));
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        send_portal_dialogs_standalone(
            &managers,
            &outbound,
            &[
                PortalDialogNotice {
                    manager: stale,
                    surface: 5,
                    revision: 3,
                },
                PortalDialogNotice {
                    manager: live,
                    surface: 6,
                    revision: 3,
                },
                PortalDialogNotice {
                    manager: live,
                    surface: 6,
                    revision: 4,
                },
            ],
        )
        .unwrap();
        let states = receive_messages(&mut peer, 1);
        let state = states.first().unwrap();
        assert_eq!((state.object, state.opcode), (20, PORTAL_DIALOG_STATE));
        let mut payload = wire::Cursor::new(&state.payload);
        assert_eq!(payload.u32().unwrap(), 6);
        assert_eq!(payload.u32().unwrap(), PORTAL_DIALOG_STANDALONE);
        payload.finish().unwrap();
        assert!(managers.lock().unwrap().dialogs.is_empty());
    }

    #[test]
    fn portal_revocation_delivery_precedes_manager_id_reuse() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let stale = PortalManagerIdentity {
            client: 89,
            object: 20,
            generation: 1,
        };
        let live = PortalManagerIdentity {
            generation: 2,
            ..stale
        };
        let managers = Arc::new(Mutex::new(PortalManagerState {
            managers: BTreeMap::from([(20, stale)]),
            dialogs: BTreeMap::from([(5, (stale, 3))]),
            choice: None,
        }));
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));

        // Stop the old event at the last lock boundary. Once delivery holds
        // the manager gate, a destroy/recreate request must not pass it and
        // recycle object 20 before the old event reaches the wire.
        let outbound_guard = outbound.lock().unwrap();
        let delivery = thread::spawn({
            let managers = Arc::clone(&managers);
            let outbound = Arc::clone(&outbound);
            move || {
                send_portal_dialogs_standalone(
                    &managers,
                    &outbound,
                    &[PortalDialogNotice {
                        manager: stale,
                        surface: 5,
                        revision: 3,
                    }],
                )
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if managers.try_lock().is_err() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }

        let (attempted_tx, attempted_rx) = mpsc::channel();
        let (reused_tx, reused_rx) = mpsc::channel();
        let reuse = thread::spawn({
            let managers = Arc::clone(&managers);
            let outbound = Arc::clone(&outbound);
            move || -> Result<(), String> {
                attempted_tx
                    .send(())
                    .map_err(|_| "manager-reuse attempt receiver closed".to_string())?;
                let mut managers = managers
                    .lock()
                    .map_err(|_| "portal-manager registration lock poisoned".to_string())?;
                managers.managers.insert(20, live);
                managers.dialogs.insert(6, (live, 4));
                reused_tx
                    .send(())
                    .map_err(|_| "manager-reuse receiver closed".to_string())?;
                let mut event = wire::Builder::new();
                event.u32(6);
                event.u32(PORTAL_DIALOG_PARENTED);
                let message = event.message(20, PORTAL_DIALOG_STATE)?;
                outbound
                    .lock()
                    .map_err(|_| "Wayland outbound lock poisoned".to_string())?
                    .send(&message)
            }
        });
        attempted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            reused_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        drop(outbound_guard);
        delivery.join().unwrap().unwrap();
        reuse.join().unwrap().unwrap();
        reused_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let states = receive_messages(&mut peer, 2);
        assert_eq!(states.len(), 2);
        let mut old = wire::Cursor::new(&states.first().unwrap().payload);
        assert_eq!(old.u32().unwrap(), 5);
        assert_eq!(old.u32().unwrap(), PORTAL_DIALOG_STANDALONE);
        old.finish().unwrap();
        let mut new = wire::Cursor::new(&states.get(1).unwrap().payload);
        assert_eq!(new.u32().unwrap(), 6);
        assert_eq!(new.u32().unwrap(), PORTAL_DIALOG_PARENTED);
        new.finish().unwrap();
        let managers = managers.lock().unwrap();
        assert_eq!(managers.managers.get(&20), Some(&live));
        assert_eq!(managers.dialogs.get(&6), Some(&(live, 4)));
    }

    #[test]
    fn xdg_foreign_parents_across_clients_and_revokes_on_the_wire() {
        let stem = format!(
            "td-wayland-foreign-wire-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (owner_stream, mut owner_peer) = UnixStream::pair().unwrap();
        let (importer_stream, mut importer_peer) = UnixStream::pair().unwrap();
        owner_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        importer_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut owner = Client::new(1, owner_stream, Arc::clone(&runtime), test_keymap()).unwrap();
        let mut importer =
            Client::new(2, importer_stream, Arc::clone(&runtime), test_keymap()).unwrap();
        install_foreign_toplevel(&mut owner, 5, 6, 7, 8);
        install_foreign_toplevel(&mut importer, 5, 6, 7, 8);
        {
            let mut runtime = runtime.lock().unwrap();
            runtime
                .commit(
                    SurfaceKey {
                        client: 1,
                        object: 5,
                    },
                    Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
                )
                .unwrap();
            runtime
                .commit(
                    SurfaceKey {
                        client: 2,
                        object: 5,
                    },
                    Surface::from_shm_pixels(1, 1, vec![4, 5, 6, 0], SHM_XRGB8888).unwrap(),
                )
                .unwrap();
        }
        owner.insert(20, Object::XdgExporter).unwrap();
        importer.insert(20, Object::XdgImporter).unwrap();

        let subscription = runtime.lock().unwrap().subscribe_keyboard(2).unwrap();
        let (receiver, stop) = subscription.split();
        let worker_stop = stop.clone();
        let worker = thread::spawn({
            let imports = Arc::clone(&importer.foreign_imports);
            let outbound = Arc::clone(&importer.outbound);
            move || {
                seat_worker(
                    receiver,
                    worker_stop,
                    Arc::new(Mutex::new(BTreeMap::new())),
                    Arc::new(Mutex::new(BTreeMap::new())),
                    Arc::new(Mutex::new(BTreeMap::new())),
                    Arc::new(Mutex::new(None)),
                    Arc::new(Mutex::new(BTreeMap::new())),
                    Arc::new(DataObjectState::new(DataObjects::default())),
                    imports,
                    Arc::new(Mutex::new(PortalManagerState::default())),
                    outbound,
                )
            }
        });

        let mut export = wire::Builder::new();
        export.u32(21);
        export.u32(5);
        owner
            .dispatch(request(20, 1, export).unwrap(), &mut VecDeque::new())
            .unwrap();
        let handles = receive_messages(&mut owner_peer, 1);
        let handle_event = handles.first().unwrap();
        assert_eq!(
            (handle_event.object, handle_event.opcode),
            (21, XDG_EXPORTED_HANDLE)
        );
        let mut payload = wire::Cursor::new(&handle_event.payload);
        let handle = payload.string().unwrap();
        payload.finish().unwrap();
        assert_eq!(handle.len(), 32);
        assert!(handle.bytes().all(|byte| byte.is_ascii_hexdigit()));

        let mut import = wire::Builder::new();
        import.u32(21);
        import.string(&handle).unwrap();
        importer
            .dispatch(request(20, 1, import).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut parent = wire::Builder::new();
        parent.u32(5);
        importer
            .dispatch(request(21, 1, parent).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .effective_toplevel_parent(SurfaceKey {
                    client: 2,
                    object: 5,
                }),
            Some(SurfaceKey {
                client: 1,
                object: 5,
            })
        );
        assert_eq!(
            runtime.lock().unwrap().focused_toplevel(),
            Some(SurfaceKey {
                client: 2,
                object: 5,
            })
        );

        owner
            .dispatch(
                request(21, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let destroyed = receive_messages(&mut importer_peer, 1);
        let destroyed = destroyed.first().unwrap();
        assert_eq!(
            (destroyed.object, destroyed.opcode),
            (21, XDG_IMPORTED_DESTROYED)
        );
        assert!(destroyed.payload.is_empty());

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(2);
        worker.join().unwrap().unwrap();
        let _ = fs::remove_file(&framebuffer_path);
    }

    #[test]
    fn local_toplevel_parent_replaces_unsets_and_rejects_cycles_on_the_wire() {
        let (mut client, _peer, runtime, framebuffer_path) =
            toplevel_fixture("local-toplevel-parent");
        install_foreign_toplevel(&mut client, 12, 13, 14, 15);
        {
            let mut runtime = runtime.lock().unwrap();
            for (object, color) in [(5, [1, 2, 3, 0]), (12, [4, 5, 6, 0])] {
                runtime
                    .commit(
                        SurfaceKey { client: 88, object },
                        Surface::from_shm_pixels(1, 1, color.to_vec(), SHM_XRGB8888).unwrap(),
                    )
                    .unwrap();
            }
        }

        let mut set_parent = wire::Builder::new();
        set_parent.u32(14);
        client
            .dispatch(request(10, 1, set_parent).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .effective_toplevel_parent(SurfaceKey {
                    client: 88,
                    object: 5,
                }),
            Some(SurfaceKey {
                client: 88,
                object: 12,
            })
        );

        let mut unset = wire::Builder::new();
        unset.u32(0);
        client
            .dispatch(request(10, 1, unset).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .effective_toplevel_parent(SurfaceKey {
                    client: 88,
                    object: 5,
                }),
            None
        );

        let mut restore = wire::Builder::new();
        restore.u32(14);
        client
            .dispatch(request(10, 1, restore).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut cycle = wire::Builder::new();
        cycle.u32(10);
        let error = client
            .dispatch(request(14, 1, cycle).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("parent"));
        assert_eq!(client.protocol_error_object, Some(14));
        assert_eq!(
            client.protocol_error_code,
            XDG_TOPLEVEL_ERROR_INVALID_PARENT
        );
        let _ = fs::remove_file(&framebuffer_path);
    }

    #[test]
    fn an_unknown_or_oversized_foreign_handle_is_immediately_destroyed() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("foreign-invalid-handle");
        client.insert(20, Object::XdgImporter).unwrap();
        for (object, handle) in [
            (21, "unknown".to_string()),
            (22, "x".repeat(MAX_FOREIGN_HANDLE_BYTES.saturating_add(1))),
        ] {
            let mut import = wire::Builder::new();
            import.u32(object);
            import.string(&handle).unwrap();
            client
                .dispatch(request(20, 1, import).unwrap(), &mut VecDeque::new())
                .unwrap();
            let destroyed = receive_messages(&mut peer, 1);
            let destroyed = destroyed.first().unwrap();
            assert_eq!(
                (destroyed.object, destroyed.opcode),
                (object, XDG_IMPORTED_DESTROYED)
            );
            assert!(destroyed.payload.is_empty());
        }
        let mut stale_parent = wire::Builder::new();
        stale_parent.u32(999);
        client
            .dispatch(request(22, 1, stale_parent).unwrap(), &mut VecDeque::new())
            .unwrap();
        let _ = fs::remove_file(&framebuffer_path);
    }

    #[test]
    fn xdg_foreign_rejects_surfaces_that_are_not_toplevels() {
        let (mut client, _peer, runtime, framebuffer_path) =
            toplevel_fixture("foreign-invalid-surface");
        client.insert(20, Object::XdgExporter).unwrap();
        client
            .insert(30, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut export = wire::Builder::new();
        export.u32(21);
        export.u32(30);
        let error = client
            .dispatch(request(20, 1, export).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("non-toplevel"));
        assert_eq!(client.protocol_error_object, Some(20));
        assert_eq!(
            client.protocol_error_code,
            XDG_FOREIGN_ERROR_INVALID_SURFACE
        );

        client.protocol_error_object = None;
        client.insert(22, Object::XdgImporter).unwrap();
        runtime
            .lock()
            .unwrap()
            .export_foreign_toplevel(
                SurfaceKey {
                    client: 1,
                    object: 5,
                },
                "valid-parent".to_string(),
            )
            .unwrap();
        let mut import = wire::Builder::new();
        import.u32(23);
        import.string("valid-parent").unwrap();
        client
            .dispatch(request(22, 1, import).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut parent = wire::Builder::new();
        parent.u32(30);
        let error = client
            .dispatch(request(23, 1, parent).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("non-toplevel"));
        assert_eq!(client.protocol_error_object, Some(23));
        assert_eq!(
            client.protocol_error_code,
            XDG_FOREIGN_ERROR_INVALID_SURFACE
        );
        let _ = fs::remove_file(&framebuffer_path);
    }

    #[test]
    fn a_reused_import_id_does_not_receive_its_stale_destruction() {
        let (mut client, mut peer, runtime, framebuffer_path) =
            toplevel_fixture("foreign-import-generation");
        client.insert(20, Object::XdgImporter).unwrap();
        runtime
            .lock()
            .unwrap()
            .export_foreign_toplevel(
                SurfaceKey {
                    client: 1,
                    object: 5,
                },
                "live".to_string(),
            )
            .unwrap();
        let create = |client: &mut Client| {
            let mut import = wire::Builder::new();
            import.u32(21);
            import.string("live").unwrap();
            client
                .dispatch(request(20, 1, import).unwrap(), &mut VecDeque::new())
                .unwrap();
            match client.objects.get(&21) {
                Some(Object::XdgImported { identity }) => *identity,
                _ => panic!("imported object was not created"),
            }
        };
        let stale = create(&mut client);
        client
            .dispatch(
                request(21, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let retired = receive_messages(&mut peer, 1);
        assert_eq!((retired[0].object, retired[0].opcode), (1, 1));
        let live = create(&mut client);
        assert_ne!(stale.generation, live.generation);

        send_foreign_destroyed(&client.foreign_imports, &client.outbound, &[stale]).unwrap();
        peer.set_nonblocking(true).unwrap();
        assert!(drain_messages(&mut peer).is_empty());
        peer.set_nonblocking(false).unwrap();
        send_foreign_destroyed(&client.foreign_imports, &client.outbound, &[live]).unwrap();
        let destroyed = receive_messages(&mut peer, 1);
        assert_eq!(
            (destroyed[0].object, destroyed[0].opcode),
            (21, XDG_IMPORTED_DESTROYED)
        );
        let _ = fs::remove_file(&framebuffer_path);
    }

    fn bind_data_device_stack(
        peer: &mut UnixStream,
        seat: u32,
        manager: u32,
        device: u32,
        expect_initial_selection: bool,
    ) {
        let mut registry = wire::Builder::new();
        registry.u32(2);
        send(peer, 1, 1, registry);
        receive_messages(peer, GLOBAL_COUNT);

        let mut bind_seat = wire::Builder::new();
        bind_seat.u32(GLOBAL_SEAT);
        bind_seat.string("wl_seat").unwrap();
        bind_seat.u32(3);
        bind_seat.u32(seat);
        send(peer, 2, 0, bind_seat);
        receive_messages(peer, 2);

        let mut bind_manager = wire::Builder::new();
        bind_manager.u32(GLOBAL_DATA_DEVICE_MANAGER);
        bind_manager.string("wl_data_device_manager").unwrap();
        bind_manager.u32(DATA_DEVICE_MANAGER_VERSION);
        bind_manager.u32(manager);
        send(peer, 2, 0, bind_manager);

        let mut get_device = wire::Builder::new();
        get_device.u32(device);
        get_device.u32(seat);
        send(peer, manager, 1, get_device);
        if expect_initial_selection {
            let initial = receive_messages(peer, 1);
            let event = initial.first().unwrap();
            assert_eq!(
                (event.object, event.opcode),
                (device, WL_DATA_DEVICE_SELECTION)
            );
            let mut payload = wire::Cursor::new(&event.payload);
            assert_eq!(payload.u32().unwrap(), 0);
            payload.finish().unwrap();
        }
    }

    fn advertised_selection(messages: &[wire::Message], device: u32, mime_type: &str) -> u32 {
        assert_eq!(messages.len(), 3);
        let introduced = messages.first().unwrap();
        assert_eq!(
            (introduced.object, introduced.opcode),
            (device, WL_DATA_DEVICE_DATA_OFFER)
        );
        let mut payload = wire::Cursor::new(&introduced.payload);
        let offer = payload.u32().unwrap();
        assert!(offer >= WL_SERVER_ID_START);
        payload.finish().unwrap();

        let mime = messages.get(1).unwrap();
        assert_eq!((mime.object, mime.opcode), (offer, WL_DATA_OFFER_OFFER));
        let mut payload = wire::Cursor::new(&mime.payload);
        assert_eq!(payload.string().unwrap(), mime_type);
        payload.finish().unwrap();

        let selection = messages.get(2).unwrap();
        assert_eq!(
            (selection.object, selection.opcode),
            (device, WL_DATA_DEVICE_SELECTION)
        );
        let mut payload = wire::Cursor::new(&selection.payload);
        assert_eq!(payload.u32().unwrap(), offer);
        payload.finish().unwrap();
        offer
    }

    /// One real source connection and one real destination connection. This
    /// pins the whole selection route: focus-scoped offers, server-created ids,
    /// MIME advertisement, an SCM_RIGHTS endpoint forwarded to the source,
    /// offer retirement, and cancellation when a second client replaces the
    /// source.
    #[test]
    fn selection_crosses_focus_and_forwards_one_descriptor_to_its_source() {
        let stem = format!(
            "td-data-device-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let source_client = 401;
        let destination_client = 402;
        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: source_client,
                    object: 90,
                },
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();

        let (source_server, mut source_peer) = UnixStream::pair().unwrap();
        let (destination_server, mut destination_peer) = UnixStream::pair().unwrap();
        source_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        destination_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let source_runtime = Arc::clone(&runtime);
        let source_worker = thread::spawn(move || {
            serve_client(source_server, source_client, source_runtime, test_keymap())
        });
        let destination_runtime = Arc::clone(&runtime);
        let destination_worker = thread::spawn(move || {
            serve_client(
                destination_server,
                destination_client,
                destination_runtime,
                test_keymap(),
            )
        });

        bind_data_device_stack(&mut source_peer, 10, 11, 12, true);
        bind_data_device_stack(&mut destination_peer, 10, 11, 12, false);

        let mut create_source = wire::Builder::new();
        create_source.u32(13);
        send(&mut source_peer, 11, 0, create_source);
        let mut offer_mime = wire::Builder::new();
        offer_mime.string("text/plain;charset=utf-8").unwrap();
        send(&mut source_peer, 13, 0, offer_mime);
        let mut set_selection = wire::Builder::new();
        set_selection.u32(13);
        set_selection.u32(77);
        send(&mut source_peer, 12, 1, set_selection);
        let mut sync = wire::Builder::new();
        sync.u32(15);
        send(&mut source_peer, 1, 0, sync);
        let selection_and_sync = receive_messages(&mut source_peer, 5);
        advertised_selection(
            selection_and_sync.get(..3).unwrap(),
            12,
            "text/plain;charset=utf-8",
        );
        assert_eq!(
            (
                selection_and_sync.get(3).unwrap().object,
                selection_and_sync.get(3).unwrap().opcode
            ),
            (15, WL_CALLBACK_DONE)
        );
        assert_eq!(
            (
                selection_and_sync.get(4).unwrap().object,
                selection_and_sync.get(4).unwrap().opcode
            ),
            (1, 1)
        );

        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: destination_client,
                    object: 91,
                },
                Surface::from_shm_pixels(1, 1, vec![4, 5, 6, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let destination_offer = advertised_selection(
            &receive_messages(&mut destination_peer, 3),
            12,
            "text/plain;charset=utf-8",
        );

        let (transfer, mut observer) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut receive = wire::Builder::new();
        receive.string("text/plain;charset=utf-8").unwrap();
        let receive = receive.message(destination_offer, 1).unwrap();
        sys::send_with_fd(&destination_peer, &receive, transfer.as_raw_fd()).unwrap();
        drop(transfer);

        let mut received_bytes = Vec::new();
        let mut descriptors = Vec::new();
        let sent = loop {
            let mut scratch = [0u8; 4096];
            let received = sys::recv_with_fds(&source_peer, &mut scratch).unwrap();
            received_bytes.extend_from_slice(scratch.get(..received.count).unwrap());
            descriptors.extend(received.fds);
            if let Some(message) = wire::take(&mut received_bytes).unwrap() {
                break message;
            }
        };
        assert!(received_bytes.is_empty());
        assert_eq!((sent.object, sent.opcode), (13, WL_DATA_SOURCE_SEND));
        let mut payload = wire::Cursor::new(&sent.payload);
        assert_eq!(payload.string().unwrap(), "text/plain;charset=utf-8");
        payload.finish().unwrap();
        assert_eq!(descriptors.len(), 1);
        let descriptor = descriptors.remove(0);
        let mut source_endpoint = sys::ReceivedFd::adopt(descriptor).unwrap().into_file();
        source_endpoint.write_all(b"clipboard bytes").unwrap();
        drop(source_endpoint);
        let mut transferred = Vec::new();
        observer.read_to_end(&mut transferred).unwrap();
        assert_eq!(transferred, b"clipboard bytes");

        send(
            &mut destination_peer,
            destination_offer,
            2,
            wire::Builder::new(),
        );

        let mut replacement = wire::Builder::new();
        replacement.u32(14);
        send(&mut destination_peer, 11, 0, replacement);
        let mut replacement_mime = wire::Builder::new();
        replacement_mime.string("text/html").unwrap();
        send(&mut destination_peer, 14, 0, replacement_mime);
        let mut replace_selection = wire::Builder::new();
        replace_selection.u32(14);
        replace_selection.u32(88);
        send(&mut destination_peer, 12, 1, replace_selection);
        advertised_selection(&receive_messages(&mut destination_peer, 3), 12, "text/html");
        let cancelled = receive_messages(&mut source_peer, 1);
        let cancelled = cancelled.first().unwrap();
        assert_eq!(
            (cancelled.object, cancelled.opcode),
            (13, WL_DATA_SOURCE_CANCELLED)
        );
        assert!(cancelled.payload.is_empty());

        drop(source_peer);
        drop(destination_peer);
        source_worker.join().unwrap().unwrap();
        destination_worker.join().unwrap().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The selection is MIME-neutral: a picture copied by one client is
    /// pasted whole by another. Every type the source offers reaches the
    /// destination in order, the second of them is asked for, and a binary
    /// payload far past a socket buffer, NULs and all, arrives byte for byte
    /// through the forwarded descriptor.
    #[test]
    fn a_pictures_every_type_is_offered_and_its_bytes_cross_whole() {
        const TYPES: &[&str] = &["text/html", "image/png", "image/jpeg"];
        let stem = format!(
            "td-data-device-picture-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (source_client, destination_client) = (403, 404);
        let focus = |client: u64, object: u32| {
            runtime
                .lock()
                .unwrap()
                .commit(
                    SurfaceKey { client, object },
                    Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
                )
                .unwrap();
        };
        focus(source_client, 90);

        let (source_server, mut source_peer) = UnixStream::pair().unwrap();
        let (destination_server, mut destination_peer) = UnixStream::pair().unwrap();
        for peer in [&source_peer, &destination_peer] {
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        }
        let workers = [
            (source_server, source_client),
            (destination_server, destination_client),
        ]
        .map(|(server, client)| {
            let runtime = Arc::clone(&runtime);
            thread::spawn(move || serve_client(server, client, runtime, test_keymap()))
        });

        bind_data_device_stack(&mut source_peer, 10, 11, 12, true);
        bind_data_device_stack(&mut destination_peer, 10, 11, 12, false);

        let mut create_source = wire::Builder::new();
        create_source.u32(13);
        send(&mut source_peer, 11, 0, create_source);
        for mime in TYPES {
            let mut offer = wire::Builder::new();
            offer.string(mime).unwrap();
            send(&mut source_peer, 13, 0, offer);
        }
        let mut set_selection = wire::Builder::new();
        set_selection.u32(13);
        set_selection.u32(77);
        send(&mut source_peer, 12, 1, set_selection);
        // The owner is focused, so it sees its own selection offered.
        receive_messages(&mut source_peer, 2 + TYPES.len());

        focus(destination_client, 91);
        let advertised = receive_messages(&mut destination_peer, 2 + TYPES.len());
        let introduced = advertised.first().unwrap();
        assert_eq!(
            (introduced.object, introduced.opcode),
            (12, WL_DATA_DEVICE_DATA_OFFER)
        );
        let mut payload = wire::Cursor::new(&introduced.payload);
        let offer = payload.u32().unwrap();
        payload.finish().unwrap();
        assert!(offer >= WL_SERVER_ID_START);
        let offered: Vec<String> = advertised
            .get(1..=TYPES.len())
            .unwrap()
            .iter()
            .map(|message| {
                assert_eq!(
                    (message.object, message.opcode),
                    (offer, WL_DATA_OFFER_OFFER)
                );
                let mut payload = wire::Cursor::new(&message.payload);
                let mime = payload.string().unwrap().to_string();
                payload.finish().unwrap();
                mime
            })
            .collect();
        assert_eq!(offered, TYPES);
        let selection = advertised.last().unwrap();
        assert_eq!(
            (selection.object, selection.opcode),
            (12, WL_DATA_DEVICE_SELECTION)
        );
        let mut payload = wire::Cursor::new(&selection.payload);
        assert_eq!(payload.u32().unwrap(), offer);
        payload.finish().unwrap();

        let (transfer, mut observer) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut receive = wire::Builder::new();
        receive.string("image/png").unwrap();
        let receive = receive.message(offer, 1).unwrap();
        sys::send_with_fd(&destination_peer, &receive, transfer.as_raw_fd()).unwrap();
        drop(transfer);

        let mut received_bytes = Vec::new();
        let mut descriptors = Vec::new();
        let sent = loop {
            let mut scratch = [0u8; 4096];
            let received = sys::recv_with_fds(&source_peer, &mut scratch).unwrap();
            // End of stream returns at once, past any read timeout.
            assert!(received.count > 0, "the source's connection closed");
            received_bytes.extend_from_slice(scratch.get(..received.count).unwrap());
            descriptors.extend(received.fds);
            if let Some(message) = wire::take(&mut received_bytes).unwrap() {
                break message;
            }
        };
        assert!(received_bytes.is_empty());
        assert_eq!((sent.object, sent.opcode), (13, WL_DATA_SOURCE_SEND));
        let mut payload = wire::Cursor::new(&sent.payload);
        assert_eq!(payload.string().unwrap(), "image/png");
        payload.finish().unwrap();
        assert_eq!(descriptors.len(), 1);
        let mut source_endpoint = sys::ReceivedFd::adopt(descriptors.remove(0))
            .unwrap()
            .into_file();

        // A megabyte of every byte value, PNG's signature first: far past
        // what a socket buffers, so the source writes while it is read.
        let picture: Vec<u8> = b"\x89PNG\r\n\x1a\n"
            .iter()
            .copied()
            .chain((0..1 << 20).map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 24) as u8))
            .collect();
        let written = picture.clone();
        let writer = thread::spawn(move || {
            source_endpoint.write_all(&written).unwrap();
        });
        let mut transferred = Vec::new();
        observer.read_to_end(&mut transferred).unwrap();
        writer.join().unwrap();
        assert_eq!(transferred.len(), picture.len());
        // The first byte that differs, not a megabyte of both.
        assert_eq!(
            transferred.iter().zip(&picture).position(|(a, b)| a != b),
            None
        );

        drop(source_peer);
        drop(destination_peer);
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn selection_precedes_enter_and_owner_departure_sends_null_to_focused_peer() {
        let stem = format!(
            "td-selection-order-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        runtime
            .commit(
                first,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        runtime
            .set_selection(
                1,
                Some(SelectionSource {
                    identity: DataSourceIdentity {
                        client: 1,
                        object: 20,
                        generation: 1,
                    },
                    mime_types: Arc::new(vec!["text/plain".to_string()]),
                }),
            )
            .unwrap();

        let keyboard_active = Arc::new(AtomicBool::new(true));
        let pointer_active = Arc::new(AtomicBool::new(false));
        let data_active = Arc::new(AtomicBool::new(true));
        let subscription = runtime
            .subscribe_seat_with_activity(2, keyboard_active, pointer_active, data_active)
            .unwrap();
        let (receiver, stop) = subscription.split();
        let after_revision = runtime.keyboard_snapshot().revision;
        let data_revision = runtime.selection_for_client(2).1;
        let data = Arc::new(DataObjectState::new(DataObjects {
            devices: BTreeMap::from([(
                12,
                DataDeviceRegistration {
                    version: 3,
                    after_revision: data_revision,
                    active_offer: None,
                },
            )]),
            ..DataObjects::default()
        }));
        let keyboards = Arc::new(Mutex::new(BTreeMap::from([(
            9,
            KeyboardRegistration { after_revision },
        )])));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let outbound = Arc::new(Mutex::new(Outbound::for_test(server)));
        let worker_data = Arc::clone(&data);
        let worker_stop = stop.clone();
        let worker = thread::spawn(move || {
            seat_worker(
                receiver,
                worker_stop,
                keyboards,
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(BTreeMap::new())),
                worker_data,
                Arc::new(Mutex::new(BTreeMap::new())),
                Arc::new(Mutex::new(PortalManagerState::default())),
                outbound,
            )
        });

        let second = SurfaceKey {
            client: 2,
            object: 11,
        };
        runtime
            .commit(
                second,
                Surface::from_shm_pixels(1, 1, vec![4, 5, 6, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let gained = receive_messages(&mut peer, 5);
        advertised_selection(gained.get(..3).unwrap(), 12, "text/plain");
        assert_eq!(
            gained
                .get(3..)
                .unwrap()
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            vec![(9, 1), (9, 4)]
        );

        runtime
            .commit(
                SurfaceKey {
                    client: 2,
                    object: 13,
                },
                Surface::from_shm_pixels(1, 1, vec![7, 8, 9, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let within_client = receive_messages(&mut peer, 3);
        assert_eq!(
            within_client
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            vec![(9, 2), (9, 1), (9, 4)]
        );
        assert_eq!(data.lock().unwrap().offers.len(), 1);

        // `serve_client` calls this exact operation when client 1 departs.
        // The focused peer must observe that departed owner's selection clear
        // even though the source object and its connection are already gone.
        runtime.clear_client_selection(1).unwrap();
        let cleared = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                cleared.first().unwrap().object,
                cleared.first().unwrap().opcode
            ),
            (12, WL_DATA_DEVICE_SELECTION)
        );
        let mut payload = wire::Cursor::new(&cleared.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 0);
        payload.finish().unwrap();
        assert!(!data.lock().unwrap().offers.values().next().unwrap().valid);

        stop.stop();
        worker.join().unwrap().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn stalled_data_delivery_blocks_registration_before_the_runtime_lock() {
        let stem = format!(
            "td-data-registration-lock-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client.insert(5, Object::Seat { version: 3 }).unwrap();

        // The seat worker holds this gate across its local socket write. A
        // second get_data_device may wait for that client, but must wait
        // before acquiring Runtime or every other client's compositor work
        // would wait with it.
        let data = Arc::clone(&client.data_objects);
        let stalled_delivery = data.lock_delivery().unwrap();
        let (started, running) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            started.send(()).unwrap();
            finished.send(client.create_data_device(7, 5, 3)).unwrap();
        });
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(
            runtime.try_lock().is_ok(),
            "registration held Runtime while waiting for a stalled data delivery"
        );

        drop(stalled_delivery);
        result
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn data_source_actions_reuse_and_deferred_drag_have_exact_protocol_answers() {
        let stem = format!(
            "td-data-errors-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: 88,
                    object: 90,
                },
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, runtime, test_keymap()).unwrap();
        client.insert(5, Object::Seat { version: 3 }).unwrap();
        client
            .insert(6, Object::DataDeviceManager { version: 3 })
            .unwrap();
        client
            .insert(20, Object::Surface(SurfaceState::default()))
            .unwrap();
        client.create_data_device(7, 5, 3).unwrap();
        receive_messages(&mut peer, 1);

        client.create_data_source(8, 3).unwrap();
        client.set_data_source_actions(8, 1).unwrap();
        client.start_cancelled_drag(8, 20, 0).unwrap();
        let cancelled = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                cancelled.first().unwrap().object,
                cancelled.first().unwrap().opcode
            ),
            (8, WL_DATA_SOURCE_CANCELLED)
        );
        assert!(client.start_cancelled_drag(8, 20, 0).is_err());
        assert_eq!(client.protocol_error_code, WL_DATA_DEVICE_ERROR_USED_SOURCE);
        // A drag source never becomes a selection, however late. used_source
        // and invalid_source are both 1, so the object tells them apart: the
        // device's error names no source.
        client.protocol_error_code = 0;
        client.protocol_error_object = None;
        assert!(client.set_data_device_selection(8).is_err());
        assert_eq!(client.protocol_error_code, WL_DATA_DEVICE_ERROR_USED_SOURCE);
        assert_eq!(client.protocol_error_object, None);

        client.create_data_source(9, 3).unwrap();
        client
            .offer_data_source(9, "text/plain".to_string())
            .unwrap();
        client.set_data_device_selection(9).unwrap();
        advertised_selection(&receive_messages(&mut peer, 3), 7, "text/plain");
        client
            .offer_data_source(9, "application/x-late".to_string())
            .unwrap();
        let Some(Object::DataSource { mime_types, .. }) = client.objects.get(&9) else {
            panic!("data source disappeared")
        };
        assert_eq!(mime_types.as_slice(), &["text/plain".to_string()]);
        // GTK 3's repeat after a late SAVE_TARGETS offer: admitted, and
        // nothing is sent; the next messages read below are the clear's.
        client.set_data_device_selection(9).unwrap();
        client.protocol_error_code = 0;
        client.protocol_error_object = None;
        assert!(client.start_cancelled_drag(9, 20, 0).is_err());
        assert_eq!(client.protocol_error_code, WL_DATA_DEVICE_ERROR_USED_SOURCE);
        assert_eq!(client.protocol_error_object, None);

        client.create_data_source(10, 3).unwrap();
        client.set_data_source_actions(10, 1).unwrap();
        assert!(client.set_data_device_selection(10).is_err());
        assert_eq!(client.protocol_error_object, Some(10));
        assert_eq!(
            client.protocol_error_code,
            WL_DATA_SOURCE_ERROR_INVALID_SOURCE
        );

        client.create_data_source(11, 3).unwrap();
        assert!(client.set_data_source_actions(11, 8).is_err());
        assert_eq!(client.protocol_error_object, Some(11));
        assert_eq!(
            client.protocol_error_code,
            WL_DATA_SOURCE_ERROR_INVALID_ACTION_MASK
        );
        client.create_data_source(12, 3).unwrap();
        assert!(client.start_cancelled_drag(12, 20, 0).is_err());
        assert_eq!(client.protocol_error_object, Some(12));
        assert_eq!(
            client.protocol_error_code,
            WL_DATA_SOURCE_ERROR_INVALID_SOURCE
        );

        client.create_data_source(13, 2).unwrap();
        client.start_cancelled_drag(13, 20, 0).unwrap();
        assert!(matches!(
            client.objects.get(&13),
            Some(Object::DataSource {
                used: DataSourceUse::Drag,
                ..
            })
        ));

        let source_identity = match client.objects.get(&9) {
            Some(Object::DataSource { identity, .. }) => *identity,
            _ => panic!("data source disappeared"),
        };
        client.destroy_data_source(9, source_identity).unwrap();
        let cleared = receive_messages(&mut peer, 2);
        assert_eq!(
            cleared
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>(),
            vec![(7, WL_DATA_DEVICE_SELECTION), (1, 1)]
        );
        let mut payload = wire::Cursor::new(&cleared.first().unwrap().payload);
        assert_eq!(payload.u32().unwrap(), 0);
        payload.finish().unwrap();

        // A source replaced and then set again stays replaced: the repeat
        // neither reinstates it nor sends anything, so the next message read
        // below is the device's release.
        client.create_data_source(14, 3).unwrap();
        client
            .offer_data_source(14, "text/plain".to_string())
            .unwrap();
        client.set_data_device_selection(14).unwrap();
        advertised_selection(&receive_messages(&mut peer, 3), 7, "text/plain");
        client.create_data_source(15, 3).unwrap();
        client
            .offer_data_source(15, "text/plain".to_string())
            .unwrap();
        client.set_data_device_selection(15).unwrap();
        let replaced = receive_messages(&mut peer, 4);
        assert_eq!(
            (
                replaced.first().unwrap().object,
                replaced.first().unwrap().opcode
            ),
            (14, WL_DATA_SOURCE_CANCELLED)
        );
        advertised_selection(replaced.get(1..).unwrap(), 7, "text/plain");
        client.set_data_device_selection(14).unwrap();
        let current = match client.objects.get(&15) {
            Some(Object::DataSource { identity, .. }) => *identity,
            _ => panic!("data source disappeared"),
        };
        let (_, _, selection) = client.runtime.lock().unwrap().selection_for_client(88);
        assert_eq!(selection.map(|selection| selection.identity), Some(current));

        client.remove_data_device(7).unwrap();
        assert!(!client.data_device_active.load(Ordering::Acquire));
        let released = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                released.first().unwrap().object,
                released.first().unwrap().opcode
            ),
            (1, 1)
        );
        assert!(client.insert(WL_SERVER_ID_START, Object::Callback).is_err());

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn an_ignored_background_selection_cancels_its_consumed_source() {
        let stem = format!(
            "td-data-background-selection-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, runtime, test_keymap()).unwrap();
        client.create_data_source(8, 3).unwrap();

        client.set_data_device_selection(8).unwrap();
        let cancelled = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                cancelled.first().unwrap().object,
                cancelled.first().unwrap().opcode
            ),
            (8, WL_DATA_SOURCE_CANCELLED)
        );
        // Set again, the refused source stays refused, and its client hears
        // nothing more: it was already sent `cancelled`.
        client.set_data_device_selection(8).unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut received = [0u8; 16];
        let quiet = peer.read(&mut received).unwrap_err();
        assert_eq!(quiet.kind(), std::io::ErrorKind::WouldBlock);

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn stale_selection_receives_close_the_endpoint_without_disconnect() {
        let stem = format!(
            "td-data-stale-receive-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let source = DataSourceIdentity {
            client: 9,
            object: 8,
            generation: 7,
        };
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(88, server, runtime, test_keymap()).unwrap();
        let offer = WL_SERVER_ID_START;
        client.data_objects.lock().unwrap().offers.insert(
            offer,
            DataOffer {
                version: 3,
                source,
                mime_types: Arc::new(vec!["text/plain".to_string()]),
                valid: true,
            },
        );

        let (endpoint, mut observer) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut fds = VecDeque::from([endpoint.into_raw_fd()]);
        let mut receive = wire::Builder::new();
        receive.string("text/plain").unwrap();
        let receive = request(offer, 1, receive).unwrap();
        client.dispatch_data_offer(&receive, &mut fds).unwrap();
        assert!(fds.is_empty());
        assert_eq!(observer.read(&mut [0u8; 1]).unwrap(), 0);

        client
            .data_objects
            .lock()
            .unwrap()
            .offers
            .get_mut(&offer)
            .unwrap()
            .valid = false;
        let (endpoint, mut observer) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut fds = VecDeque::from([endpoint.into_raw_fd()]);
        let mut receive = wire::Builder::new();
        receive.string("text/plain").unwrap();
        let receive = request(offer, 1, receive).unwrap();
        client.dispatch_data_offer(&receive, &mut fds).unwrap();
        assert!(fds.is_empty());
        assert_eq!(observer.read(&mut [0u8; 1]).unwrap(), 0);

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn destroyed_and_reused_source_ids_drop_stale_events_and_endpoints() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let stem = format!(
            "td-data-source-reuse-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(9, server, runtime, test_keymap()).unwrap();
        client.create_data_source(8, 3).unwrap();
        let stale = match client.objects.get(&8) {
            Some(Object::DataSource { identity, .. }) => *identity,
            _ => panic!("data source disappeared"),
        };
        client.destroy_data_source(8, stale).unwrap();
        let deleted = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                deleted.first().unwrap().object,
                deleted.first().unwrap().opcode
            ),
            (1, 1)
        );
        client.create_data_source(8, 3).unwrap();
        let live = match client.objects.get(&8) {
            Some(Object::DataSource { identity, .. }) => *identity,
            _ => panic!("reused data source disappeared"),
        };
        assert_ne!(stale.generation, live.generation);

        let (endpoint, mut observer) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let endpoint = TransferEndpoint::adopt(endpoint.into_raw_fd()).unwrap();

        send_data_source_cancelled(&client.data_objects, &client.outbound, stale).unwrap();
        send_data_source_data(
            &client.data_objects,
            &client.outbound,
            stale,
            "text/plain",
            &endpoint,
        )
        .unwrap();
        drop(endpoint);
        send_data_source_cancelled(&client.data_objects, &client.outbound, live).unwrap();

        let messages = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                messages.first().unwrap().object,
                messages.first().unwrap().opcode
            ),
            (live.object, WL_DATA_SOURCE_CANCELLED)
        );
        assert_eq!(observer.read(&mut [0u8; 1]).unwrap(), 0);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn focus_loss_invalidates_an_offer_without_destroying_its_object() {
        let offer = WL_SERVER_ID_START;
        let data = DataObjects {
            devices: BTreeMap::from([(
                12,
                DataDeviceRegistration {
                    version: 3,
                    after_revision: 4,
                    active_offer: Some(offer),
                },
            )]),
            offers: BTreeMap::from([(
                offer,
                DataOffer {
                    version: 3,
                    source: DataSourceIdentity {
                        client: 9,
                        object: 8,
                        generation: 1,
                    },
                    mime_types: Arc::new(vec!["text/plain".to_string()]),
                    valid: true,
                },
            )]),
            ..DataObjects::default()
        };
        let shared = Arc::new(DataObjectState::new(data));
        invalidate_data_selection(&shared, 5).unwrap();

        let data = shared.lock().unwrap();
        assert!(!data.offers.get(&offer).unwrap().valid);
        let device = data.devices.get(&12).unwrap();
        assert_eq!(device.after_revision, 5);
        assert_eq!(device.active_offer, None);
    }

    #[test]
    fn data_source_mime_limits_are_aggregate_and_exact() {
        let stem = format!(
            "td-data-mime-limits-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(88, server, runtime, test_keymap()).unwrap();
        client.create_data_source(8, 3).unwrap();

        assert!(client
            .offer_data_source(8, "x".repeat(MAX_MIME_TYPE_BYTES + 1))
            .is_err());
        let mut first = None;
        for index in 0..MAX_DATA_SOURCE_MIME_TYPES {
            let prefix = format!("application/x-td-{index:02};");
            let mime_type = format!("{prefix}{}", "x".repeat(MAX_MIME_TYPE_BYTES - prefix.len()));
            assert_eq!(mime_type.len(), MAX_MIME_TYPE_BYTES);
            client.offer_data_source(8, mime_type.clone()).unwrap();
            if first.is_none() {
                first = Some(mime_type);
            }
        }
        client.offer_data_source(8, first.unwrap()).unwrap();
        assert_eq!(
            client.retained_data_mime_bytes(),
            MAX_DATA_SOURCE_MIME_BYTES
        );
        assert!(client
            .offer_data_source(8, "application/x-one-too-many".to_string())
            .is_err());

        client.create_data_source(9, 3).unwrap();
        assert!(client.offer_data_source(9, "x".to_string()).is_err());
        assert_eq!(
            client.retained_data_mime_bytes(),
            MAX_DATA_SOURCE_MIME_BYTES
        );

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn retained_selection_offers_stop_at_the_server_object_ceiling_atomically() {
        let source = SelectionSource {
            identity: DataSourceIdentity {
                client: 1,
                object: 8,
                generation: 9,
            },
            mime_types: Arc::new(vec!["text/plain".to_string()]),
        };
        let mut data = DataObjects {
            devices: BTreeMap::from([(
                12,
                DataDeviceRegistration {
                    version: 3,
                    after_revision: 0,
                    active_offer: None,
                },
            )]),
            ..DataObjects::default()
        };
        for revision in 1..=u64::try_from(MAX_DATA_OFFERS).unwrap() {
            let messages = data_selection_messages(
                &mut data,
                &SelectionUpdate {
                    revision,
                    source: Some(source.clone()),
                },
                None,
            )
            .unwrap();
            assert_eq!(messages.len(), 3);
        }
        let before = data.devices.get(&12).copied().unwrap();
        assert!(data_selection_messages(
            &mut data,
            &SelectionUpdate {
                revision: before.after_revision + 1,
                source: Some(source),
            },
            None,
        )
        .is_err());
        assert_eq!(data.offers.len(), MAX_DATA_OFFERS);
        let after = data.devices.get(&12).copied().unwrap();
        assert_eq!(after.after_revision, before.after_revision);
        assert_eq!(after.active_offer, before.active_offer);
        assert_eq!(data.offers.values().filter(|offer| offer.valid).count(), 1);
    }

    fn subsurface_fixture(
        label: &str,
    ) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf, PathBuf) {
        subsurface_fixture_mode(label, false)
    }

    fn subsurface_fixture_mode(
        label: &str,
        headless: bool,
    ) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf, PathBuf) {
        let stem = format!(
            "td-subsurface-{label}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(
            &pool_path,
            [
                0x21u8, 0x43, 0x65, 0, 0x76, 0x54, 0x32, 0, 0x19, 0x87, 0x45, 0,
            ],
        )
        .unwrap();
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(if headless {
            Runtime::headless(framebuffer, 7)
        } else {
            Runtime::new(framebuffer)
        }));
        let (server, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        for surface in [5, 6, 7] {
            client
                .insert(surface, Object::Surface(SurfaceState::default()))
                .unwrap();
        }
        client.insert(20, Object::Subcompositor).unwrap();
        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: 88,
                    object: 5,
                },
                Surface::from_shm_pixels(8, 8, [1u8, 2, 90, 0].repeat(64), SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        for (object, offset) in [(40, 0usize), (41, 4), (42, 8)] {
            client
                .insert(
                    object,
                    Object::Buffer(Buffer {
                        serial: u64::from(object),
                        file: Arc::new(File::open(&pool_path).unwrap()),
                        pool_charge: Arc::new(AtomicUsize::new(offset.saturating_add(4))),
                        offset,
                        width: 1,
                        height: 1,
                        stride: 4,
                        format: SHM_XRGB8888,
                    }),
                )
                .unwrap();
        }
        (client, peer, runtime, framebuffer_path, pool_path)
    }

    fn get_subsurface(
        client: &mut Client,
        object: u32,
        surface: u32,
        parent: u32,
    ) -> Result<(), String> {
        let mut body = wire::Builder::new();
        body.u32(object);
        body.u32(surface);
        body.u32(parent);
        client.dispatch(request(20, 1, body).unwrap(), &mut VecDeque::new())
    }

    fn attach_surface(client: &mut Client, surface: u32, buffer: u32) -> Result<(), String> {
        let mut body = wire::Builder::new();
        body.u32(buffer);
        body.i32(0);
        body.i32(0);
        client.dispatch(request(surface, 1, body).unwrap(), &mut VecDeque::new())
    }

    /// A client whose wl_compositor is bound at `version`, with surface 5
    /// mapped through the runtime and surface 6 its subsurface (role 30,
    /// synchronized), and `buffers` as (object, offset, width, height,
    /// stride, format) over one pool holding `pool`.
    fn refill_fixture(
        tag: &str,
        version: u32,
        pool: &[u8],
        buffers: &[(u32, usize, usize, usize, usize, u32)],
    ) -> (
        crate::temp_dir::TempDir,
        Client,
        Arc<Mutex<Runtime>>,
        UnixStream,
    ) {
        let root = crate::temp_dir::TempDir::new(tag).unwrap();
        let pool_path = root.path().join("pool");
        fs::write(&pool_path, pool).unwrap();
        let framebuffer = Framebuffer::test_file(
            &root.path().join("fb"),
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client.insert(2, Object::Compositor { version }).unwrap();
        for surface in [5, 6] {
            let mut body = wire::Builder::new();
            body.u32(surface);
            client
                .dispatch(request(2, 0, body).unwrap(), &mut VecDeque::new())
                .unwrap();
        }
        client.insert(20, Object::Subcompositor).unwrap();
        let parent =
            Surface::from_shm_pixels(8, 8, [1u8, 2, 90, 0].repeat(64), SHM_XRGB8888).unwrap();
        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: 88,
                    object: 5,
                },
                parent,
            )
            .unwrap();
        for (object, offset, width, height, stride, format) in buffers.iter().copied() {
            client
                .insert(
                    object,
                    Object::Buffer(Buffer {
                        serial: u64::from(object),
                        file: Arc::new(File::open(&pool_path).unwrap()),
                        pool_charge: Arc::new(AtomicUsize::new(pool.len())),
                        offset,
                        width,
                        height,
                        stride,
                        format,
                    }),
                )
                .unwrap();
        }
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        (root, client, runtime, peer)
    }

    fn damage_surface(
        client: &mut Client,
        opcode: u16,
        [x, y, width, height]: [i32; 4],
    ) -> Result<(), String> {
        let mut body = wire::Builder::new();
        for value in [x, y, width, height] {
            body.i32(value);
        }
        client.dispatch(request(6, opcode, body).unwrap(), &mut VecDeque::new())
    }

    fn commit_surface_request(client: &mut Client, surface: u32) {
        client
            .dispatch(
                request(surface, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
    }

    /// `base` with each rectangle's pixels taken from `from`, both packed
    /// `width` pixels a row.
    fn patched(base: &[u8], from: &[u8], width: usize, rects: &[[usize; 4]]) -> Vec<u8> {
        let mut expected = base.to_vec();
        for [x0, y0, x1, y1] in rects.iter().copied() {
            for y in y0..y1 {
                let span = (y * width + x0) * 4..(y * width + x1) * 4;
                expected[span.clone()].copy_from_slice(&from[span]);
            }
        }
        expected
    }

    const CHILD: SurfaceKey = SurfaceKey {
        client: 88,
        object: 6,
    };

    #[test]
    fn only_the_damaged_rectangles_of_a_refilled_buffer_are_read() {
        // Two 4x3 XRGB buffers, A at 0 and B at 48, tightly packed.
        let pool: Vec<u8> = (0..96u8).map(|byte| byte.wrapping_mul(7)).collect();
        let shapes = [
            (40, 0, 4, 3, 16, SHM_XRGB8888),
            (41, 48, 4, 3, 16, SHM_XRGB8888),
        ];
        let (root, mut client, runtime, _peer) = refill_fixture("td-damage", 4, &pool, &shapes);
        let (a, b) = (&pool[..48], &pool[48..]);
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let snapshot = |runtime: &Arc<Mutex<Runtime>>| {
            runtime
                .lock()
                .unwrap()
                .surface_bytes(CHILD)
                .unwrap()
                .to_vec()
        };
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(snapshot(&runtime), a, "a first map is read whole");

        attach_surface(&mut client, 6, 41).unwrap();
        damage_surface(&mut client, 2, [1, 1, 2, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        let first = patched(a, b, 4, &[[1, 1, 3, 2]]);
        assert_eq!(snapshot(&runtime), first, "only the damage was read");

        // Clipped to the buffer, and both requests count.
        attach_surface(&mut client, 6, 40).unwrap();
        damage_surface(&mut client, 9, [-5, -5, 7, 6]).unwrap();
        damage_surface(&mut client, 2, [3, 2, 10, 10]).unwrap();
        commit_surface_request(&mut client, 6);
        let second = patched(&first, a, 4, &[[0, 0, 2, 1], [3, 2, 4, 3]]);
        assert_eq!(snapshot(&runtime), second);

        // Damage outside the buffer reads nothing; no damage reads all.
        attach_surface(&mut client, 6, 41).unwrap();
        damage_surface(&mut client, 2, [4, 0, 3, 3]).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(snapshot(&runtime), second);
        attach_surface(&mut client, 6, 41).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(
            snapshot(&runtime),
            b,
            "an undamaged commit was not read whole"
        );
        // Damage without a buffer is dropped at its commit.
        damage_surface(&mut client, 2, [0, 0, 4, 3]).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 40).unwrap();
        damage_surface(&mut client, 2, [0, 0, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(snapshot(&runtime), patched(b, a, 4, &[[0, 0, 1, 1]]));
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn damage_buffer_is_a_version_four_request() {
        let (root, mut client, _runtime, _peer) = refill_fixture("td-damage-v3", 4, &[0; 4], &[]);
        // Bound through the registry at version 3, so its surfaces are too.
        client.insert(70, Object::Registry).unwrap();
        let mut bind = wire::Builder::new();
        bind.u32(GLOBAL_COMPOSITOR);
        bind.string("wl_compositor").unwrap();
        bind.u32(3);
        bind.u32(71);
        client
            .dispatch(request(70, 0, bind).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut create = wire::Builder::new();
        create.u32(72);
        client
            .dispatch(request(71, 0, create).unwrap(), &mut VecDeque::new())
            .unwrap();
        let damage = |client: &mut Client, surface: u32, opcode: u16| {
            let mut body = wire::Builder::new();
            for value in [0, 0, 1, 1] {
                body.i32(value);
            }
            client.dispatch(
                request(surface, opcode, body).unwrap(),
                &mut VecDeque::new(),
            )
        };
        damage(&mut client, 72, 2).unwrap();
        let error = damage(&mut client, 72, 9).unwrap_err();
        assert!(
            error.contains("unsupported wl_surface request 9"),
            "{error}"
        );
        // The fixture's own compositor is version 4.
        damage(&mut client, 6, 9).unwrap();
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn a_toplevel_reads_only_its_damage() {
        let root = crate::temp_dir::TempDir::new("td-damage-toplevel").unwrap();
        let framebuffer =
            Framebuffer::test_file(&root.path().join("fb"), 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        install_foreign_toplevel(&mut client, 5, 9, 10, 50);
        // Two 4x3 XRGB buffers, A at 0 and B at 48.
        let pool: Vec<u8> = (0..96u8).map(|byte| byte.wrapping_mul(11)).collect();
        fs::write(root.path().join("pool"), &pool).unwrap();
        let shm = Pool {
            file: Arc::new(File::open(root.path().join("pool")).unwrap()),
            charge: Arc::new(AtomicUsize::new(pool.len())),
            size: pool.len(),
        };
        for (id, offset) in [(40, 0), (41, 48)] {
            client
                .create_buffer(shm.clone(), id, offset, 4, 3, 16, SHM_XRGB8888)
                .unwrap();
        }
        commit_surface_request(&mut client, 5);
        let (_, serial, _) = receive_configure(&mut peer, &mut Vec::new(), 9, 10);
        let mut ack = wire::Builder::new();
        ack.u32(serial);
        client
            .dispatch(request(9, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();
        let window = SurfaceKey {
            client: 88,
            object: 5,
        };
        attach_surface(&mut client, 5, 40).unwrap();
        commit_surface_request(&mut client, 5);
        attach_surface(&mut client, 5, 41).unwrap();
        let mut body = wire::Builder::new();
        for value in [2, 0, 2, 2] {
            body.i32(value);
        }
        client
            .dispatch(request(5, 2, body).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit_surface_request(&mut client, 5);
        let shown = runtime
            .lock()
            .unwrap()
            .surface_bytes(window)
            .unwrap()
            .to_vec();
        assert_eq!(shown, patched(&pool[..48], &pool[48..], 4, &[[2, 0, 4, 2]]));
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn cached_damage_is_read_once_and_kept_across_a_parent_commit() {
        // Three 4x3 XRGB buffers at 0, 48 and 96.
        let pool: Vec<u8> = (0..144u8).map(|byte| byte.wrapping_mul(13)).collect();
        let shapes = [
            (40, 0, 4, 3, 16, SHM_XRGB8888),
            (41, 48, 4, 3, 16, SHM_XRGB8888),
            (42, 96, 4, 3, 16, SHM_XRGB8888),
        ];
        let (root, mut client, runtime, _peer) =
            refill_fixture("td-damage-rounds", 4, &pool, &shapes);
        let (a, b, c) = (&pool[..48], &pool[48..96], &pool[96..]);
        let shown = |runtime: &Arc<Mutex<Runtime>>| {
            runtime
                .lock()
                .unwrap()
                .surface_bytes(CHILD)
                .unwrap()
                .to_vec()
        };
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        // Round one: B over the first pixel.
        attach_surface(&mut client, 6, 41).unwrap();
        damage_surface(&mut client, 2, [0, 0, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        // Damage sent between the child's commit and the parent's belongs
        // to the child's next commit, not this one.
        damage_surface(&mut client, 2, [3, 2, 1, 1]).unwrap();
        commit_surface_request(&mut client, 5);
        let first = patched(a, b, 4, &[[0, 0, 1, 1]]);
        assert_eq!(shown(&runtime), first);
        // Round two: C over the second pixel, plus the damage held over.
        attach_surface(&mut client, 6, 42).unwrap();
        damage_surface(&mut client, 2, [1, 0, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        let second = patched(&first, c, 4, &[[1, 0, 2, 1], [3, 2, 4, 3]]);
        assert_eq!(shown(&runtime), second, "round one's damage was read again");
        // A cached buffer naming no damage makes the next one read whole.
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 41).unwrap();
        damage_surface(&mut client, 2, [0, 0, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        assert_eq!(shown(&runtime), b);
        // So does a cached detach.
        attach_surface(&mut client, 6, 0).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 42).unwrap();
        damage_surface(&mut client, 2, [0, 0, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        assert_eq!(shown(&runtime), c);
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn more_damage_than_a_region_holds_reads_its_bounding_box() {
        // Two 8x8 XRGB buffers, A at 0 and B at 256.
        let pool: Vec<u8> = (0..512u32).map(|byte| (byte * 7) as u8).collect();
        let shapes = [
            (40, 0, 8, 8, 32, SHM_XRGB8888),
            (41, 256, 8, 8, 32, SHM_XRGB8888),
        ];
        let (root, mut client, runtime, _peer) =
            refill_fixture("td-damage-collapse", 4, &pool, &shapes);
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 41).unwrap();
        // Seventeen distinct single pixels in columns 1..=6 of rows 1..=3,
        // which collapse to their bounding box.
        for index in 0..=crate::buffer::MAX_DAMAGE_RECTS {
            let x = 1 + i32::try_from(index % 6).unwrap();
            let y = 1 + i32::try_from(index / 6).unwrap();
            damage_surface(&mut client, 2, [x, y, 1, 1]).unwrap();
        }
        commit_surface_request(&mut client, 6);
        let shown = runtime
            .lock()
            .unwrap()
            .surface_bytes(CHILD)
            .unwrap()
            .to_vec();
        assert_eq!(
            shown,
            patched(&pool[..256], &pool[256..], 8, &[[1, 1, 7, 4]])
        );
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn a_replaced_cached_commit_carries_its_damage_forward() {
        // Three 4x3 XRGB buffers at 0, 48 and 96.
        let pool: Vec<u8> = (0..144u8).map(|byte| byte.wrapping_mul(5)).collect();
        let shapes = [
            (40, 0, 4, 3, 16, SHM_XRGB8888),
            (41, 48, 4, 3, 16, SHM_XRGB8888),
            (42, 96, 4, 3, 16, SHM_XRGB8888),
        ];
        let (root, mut client, runtime, _peer) =
            refill_fixture("td-damage-cache", 4, &pool, &shapes);
        let (a, c) = (&pool[..48], &pool[96..]);
        // Synchronized: each child commit is cached until the parent's.
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        let shown = runtime
            .lock()
            .unwrap()
            .surface_bytes(CHILD)
            .unwrap()
            .to_vec();
        assert_eq!(shown, a);
        attach_surface(&mut client, 6, 41).unwrap();
        damage_surface(&mut client, 2, [0, 0, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        // B is replaced before it was ever read: its damage still holds.
        attach_surface(&mut client, 6, 42).unwrap();
        damage_surface(&mut client, 9, [2, 2, 1, 1]).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        let shown = runtime
            .lock()
            .unwrap()
            .surface_bytes(CHILD)
            .unwrap()
            .to_vec();
        assert_eq!(shown, patched(a, c, 4, &[[0, 0, 1, 1], [2, 2, 3, 3]]));
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn read_buffer_reads_exactly_the_clipped_damage() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % u64::try_from(bound.max(1)).unwrap()).unwrap()
        };
        let root = crate::temp_dir::TempDir::new("td-read-buffer").unwrap();
        let path = root.path().join("pool");
        let pool: Vec<u8> = (0..4096).map(|_| next(256) as u8).collect();
        fs::write(&path, &pool).unwrap();
        let file = Arc::new(File::open(&path).unwrap());
        for case in 0..2000 {
            let (width, height) = (1 + next(12), 1 + next(12));
            let stride = width * 4 + 4 * next(2) + next(2) * next(4);
            let offset = next(64);
            // Now and then a pool that ends where `create_buffer` lets the
            // buffer end, so a read past it fails short.
            let file = if next(4) == 0 {
                let exact = root.path().join("exact");
                let end = offset + (height - 1) * stride + width * 4;
                fs::write(&exact, &pool[..end]).unwrap();
                Arc::new(File::open(&exact).unwrap())
            } else {
                Arc::clone(&file)
            };
            let buffer = Buffer {
                serial: 1,
                file,
                pool_charge: Arc::new(AtomicUsize::new(pool.len())),
                offset,
                width,
                height,
                stride,
                format: SHM_XRGB8888,
            };
            let mut damage = DamageRegion::default();
            for _ in 0..next(20) {
                let request = |value: usize| i32::try_from(value).unwrap() - 4;
                damage.add(DamageRect::from_request(
                    request(next(20)),
                    request(next(20)),
                    request(next(16)),
                    request(next(16)),
                ));
            }
            let region = damage.clipped(width, height);
            let before: Vec<u8> = (0..width * height * 4).map(|_| next(256) as u8).collect();
            let mut pixels = before.clone();
            read_buffer(&buffer, &mut pixels, &region).unwrap();
            for y in 0..height {
                for x in 0..width {
                    let inside = region.rects().iter().any(|rect| {
                        (rect.x0..rect.x1).contains(&i64::try_from(x).unwrap())
                            && (rect.y0..rect.y1).contains(&i64::try_from(y).unwrap())
                    });
                    let at = (y * width + x) * 4;
                    let source = buffer.offset + y * stride + x * 4;
                    let expected = if inside {
                        &pool[source..source + 4]
                    } else {
                        &before[at..at + 4]
                    };
                    assert_eq!(&pixels[at..at + 4], expected, "case {case} at {x},{y}");
                }
            }
            for rect in region.rects() {
                let span = ReadSpan::of(&buffer, rect).unwrap();
                let full = rect.x0 == 0 && rect.x1 == i64::try_from(width).unwrap();
                let rows = usize::try_from(rect.y1 - rect.y0).unwrap();
                let expected = if full && stride == width * 4 { 1 } else { rows };
                assert_eq!(span.reads, expected, "case {case}: {rect:?}");
            }
        }
        root.cleanup().unwrap();
    }

    #[test]
    fn a_same_shaped_buffer_is_read_into_the_surface_it_replaces() {
        let root = crate::temp_dir::TempDir::new("td-refill").unwrap();
        let pool_path = root.path().join("pool");
        let pool: Vec<u8> = (0u8..56).collect();
        fs::write(&pool_path, &pool).unwrap();
        let framebuffer = Framebuffer::test_file(
            &root.path().join("fb"),
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        for surface in [5, 6] {
            client
                .insert(surface, Object::Surface(SurfaceState::default()))
                .unwrap();
        }
        client.insert(20, Object::Subcompositor).unwrap();
        let parent = SurfaceKey {
            client: 88,
            object: 5,
        };
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        let parent_pixels = [1u8, 2, 90, 0].repeat(64);
        let parent_surface = Surface::from_shm_pixels(8, 8, parent_pixels, SHM_XRGB8888).unwrap();
        runtime
            .lock()
            .unwrap()
            .commit(parent, parent_surface)
            .unwrap();
        // 2x2 XRGB at 0 and 16, 3x2 XRGB at 32, and 2x2 ARGB at 16.
        let shapes = [
            (40, 0usize, 2usize, SHM_XRGB8888),
            (41, 16, 2, SHM_XRGB8888),
            (42, 32, 3, SHM_XRGB8888),
            (43, 16, 2, SHM_ARGB8888),
        ];
        for (object, offset, width, format) in shapes {
            client
                .insert(
                    object,
                    Object::Buffer(Buffer {
                        serial: u64::from(object),
                        file: Arc::new(File::open(&pool_path).unwrap()),
                        pool_charge: Arc::new(AtomicUsize::new(pool.len())),
                        offset,
                        width,
                        height: 2,
                        stride: width * 4,
                        format,
                    }),
                )
                .unwrap();
        }
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        // Synchronized first: each child commit is cached and copied when
        // the parent's applies it, through the same refill.
        let commit = |client: &mut Client, surface: u32| {
            client
                .dispatch(
                    request(surface, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        };
        let mut synchronized = Vec::new();
        for buffer in [40, 41] {
            attach_surface(&mut client, 6, buffer).unwrap();
            commit(&mut client, 6);
            commit(&mut client, 5);
            let runtime = runtime.lock().unwrap();
            let bytes = runtime.surface_bytes(child).unwrap();
            let offset = if buffer == 40 { 0 } else { 16 };
            assert_eq!(bytes, &pool[offset..offset + 16]);
            synchronized.push(bytes.as_ptr());
        }
        assert_eq!(
            synchronized[0], synchronized[1],
            "a cached commit took new storage"
        );
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let show = |client: &mut Client, buffer: u32| {
            attach_surface(client, 6, buffer).unwrap();
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            let runtime = runtime.lock().unwrap();
            let bytes = runtime.surface_bytes(child).unwrap();
            let (_, offset, width, _) = shapes
                .iter()
                .find(|shape| shape.0 == buffer)
                .copied()
                .unwrap();
            assert_eq!(bytes, &pool[offset..offset + width * 8], "buffer {buffer}");
            bytes.as_ptr()
        };
        let first = show(&mut client, 40);
        // Same shape: the bytes the scene held are overwritten in place.
        assert_eq!(
            show(&mut client, 41),
            first,
            "a same-shaped commit took new storage"
        );
        assert_eq!(show(&mut client, 40), first);
        // A new width, then a new format at the old width, each copy into
        // storage of their own, allocated while the old storage is held.
        let wider = show(&mut client, 42);
        assert_ne!(wider, first);
        let argb = show(&mut client, 43);
        assert_ne!(argb, wider);
        assert_eq!(
            show(&mut client, 43),
            argb,
            "a same-shaped ARGB commit took new storage"
        );
        let xrgb = show(&mut client, 41);
        assert_ne!(xrgb, argb, "a format change refilled the old surface");
        // The charge is the buffer's, refilled or copied.
        assert_eq!(client.mapped_total.host_bytes(), 16);
        // A detached surface has nothing to refill.
        attach_surface(&mut client, 6, 0).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(runtime.lock().unwrap().surface_bytes(child).is_none());
        show(&mut client, 40);
        // A pool cut short under a same-shaped commit fails the read and
        // the commit; the snapshot keeps its shape, torn or not.
        fs::OpenOptions::new()
            .write(true)
            .open(&pool_path)
            .unwrap()
            .set_len(20)
            .unwrap();
        attach_surface(&mut client, 6, 41).unwrap();
        assert!(client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .is_err());
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .surface_bytes(child)
                .map(<[u8]>::len),
            Some(16)
        );
        drop(client);
        root.cleanup().unwrap();
    }

    #[test]
    fn client_publications_count_applied_transactions_not_subsurface_caches() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture_mode("client-observer", true);
        let observe = || runtime.lock().unwrap().observe_client(7, 1).unwrap();
        assert!(observe().contains("commit=0 "));
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            observe().contains("commit=0 "),
            "cached child was published early"
        );
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(observe().contains("commit=1 "));
        assert!(observe().ends_with("current=yes\n"));
        attach_surface(&mut client, 6, 41).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(observe().contains("commit=1 "));
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            observe().contains("commit=2 "),
            "desync publication was missed"
        );
        runtime.lock().unwrap().capture_public_ppm().unwrap();
        assert!(
            observe().contains("commit=2 "),
            "compositor paint counted as client commit"
        );
        let Some(Object::Surface(retired)) = client.objects.get_mut(&7) else {
            panic!("missing fixture surface");
        };
        retired.role = Some(SurfaceRole::XdgRetired);
        attach_surface(&mut client, 7, 42).unwrap();
        assert!(
            client
                .dispatch(
                    request(7, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new()
                )
                .is_err(),
            "retired XDG surface accepted a commit"
        );
        runtime.lock().unwrap().capture_public_ppm().unwrap();
        assert!(
            observe().contains("commit=2 "),
            "rejected operation got a number"
        );
        assert!(observe().ends_with("current=no\n"));
        // Production disconnects after the error; direct dispatch can recover
        // here to exercise the independent failed-settlement branch as well.
        attach_surface(&mut client, 6, 40).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(observe().contains("commit=3 "));
        attach_surface(&mut client, 6, 42).unwrap();
        runtime.lock().unwrap().fail_next_repaint();
        assert!(client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new()
            )
            .is_err());
        assert!(
            observe().contains("commit=3 "),
            "failed transaction got a number"
        );
        runtime.lock().unwrap().capture_public_ppm().unwrap();
        assert!(
            observe().ends_with("current=no\n"),
            "paint hid a failed transaction"
        );
        runtime.lock().unwrap().remove_client(88).unwrap();
        assert!(runtime.lock().unwrap().observe_client(7, 1).is_err());
        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    #[test]
    fn client_identity_allocation_never_wraps_or_reuses_a_retired_identity() {
        let next = AtomicU64::new(u64::MAX - 1);
        assert_eq!(allocate_client_id(&next).unwrap(), u64::MAX - 1);
        assert!(allocate_client_id(&next).is_err());
        assert!(allocate_client_id(&next).is_err());
        assert_eq!(next.load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn synchronized_subsurface_state_waits_for_and_tracks_parent_commits() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("sync");
        get_subsurface(&mut client, 30, 6, 5).unwrap();

        let mut position = wire::Builder::new();
        position.i32(2);
        position.i32(3);
        client
            .dispatch(request(30, 1, position).unwrap(), &mut VecDeque::new())
            .unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        let mut frame = wire::Builder::new();
        frame.u32(50);
        client
            .dispatch(request(6, 3, frame).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // State authored after the synchronized commit is the child's next
        // commit. Applying the cache must neither consume nor acknowledge it.
        attach_surface(&mut client, 6, 41).unwrap();
        let mut next_frame = wire::Builder::new();
        next_frame.u32(51);
        client
            .dispatch(request(6, 3, next_frame).unwrap(), &mut VecDeque::new())
            .unwrap();

        assert_eq!(client.mapped_total.host_bytes(), 0);
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x21, 0x43, 0x65, 0]));
        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface {
                cached: CachedSurfaceCommit {
                    pending_buffer: Some(_),
                    frame_callbacks,
                    ..
                },
                ..
            }) if frame_callbacks == &[50]
        ));

        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert_eq!(client.resources.snapshot().copied_shm_bytes, 4);
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x21, 0x43, 0x65, 0]));
        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface {
                position: (2, 3),
                pending_position: None,
                cached: CachedSurfaceCommit {
                    pending_buffer: None,
                    frame_callbacks,
                    ..
                },
                ..
            }) if frame_callbacks.is_empty()
        ));
        assert!(matches!(
            client.objects.get(&6),
            Some(Object::Surface(SurfaceState {
                pending_buffer: Some(PendingBuffer::Buffer { object: 41, .. }),
                frame_callbacks,
                ..
            })) if frame_callbacks == &[51]
        ));
        let events = receive_messages(&mut peer, 3);
        assert_eq!(
            (events[0].object, events[0].opcode),
            (40, WL_BUFFER_RELEASE)
        );
        assert_eq!((events[1].object, events[1].opcode), (50, WL_CALLBACK_DONE));
        assert_eq!((events[2].object, events[2].opcode), (1, 1));

        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));
        let events = receive_messages(&mut peer, 3);
        assert_eq!(
            (events[0].object, events[0].opcode),
            (41, WL_BUFFER_RELEASE)
        );
        assert_eq!((events[1].object, events[1].opcode), (51, WL_CALLBACK_DONE));
        assert_eq!((events[2].object, events[2].opcode), (1, 1));

        let mut below = wire::Builder::new();
        below.u32(5);
        client
            .dispatch(request(30, 3, below).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));

        let mut above = wire::Builder::new();
        above.u32(5);
        client
            .dispatch(request(30, 2, above).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));

        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        attach_surface(&mut client, 6, 41).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));

        attach_surface(&mut client, 6, 0).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        client
            .dispatch(
                request(30, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&6),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::SubsurfaceRetired),
                ..
            }))
        ));
        get_subsurface(&mut client, 31, 6, 5).unwrap();
        assert!(matches!(
            client.objects.get(&6),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Subsurface(31)),
                ..
            }))
        ));
        client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&31),
            Some(Object::Subsurface { surface: None, .. })
        ));
        client
            .dispatch(
                request(31, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.objects.contains_key(&31));

        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    /// A synchronized child's cached buffer comes back on `set_desync`. The
    /// ends of that hold are listed once, in `DESIGN.md`'s subsurface
    /// section; this drives the one that is easiest to forget, and the setup
    /// below reaches none of the others — no parent commit, no replacing
    /// commit, no teardown.
    ///
    /// This is the end of the hold that had no test, and its absence is why
    /// `give_back_buffer`'s doc first enumerated the ends and got the list
    /// wrong. `DESIGN.md`'s subsurface section always said it — "leaving the
    /// last effective synchronized mode applies any cache at once" — so the
    /// behaviour was specified, specified correctly, and unpinned.
    #[test]
    fn set_desync_ends_the_hold_and_gives_the_cached_buffer_back() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("desync-release");
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // Still held: a synchronized child's own commit only caches.
        assert!(drain_messages(&mut peer).is_empty());
        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface { cached, .. }) if cached.committed
        ));

        // wl_subsurface.set_desync, and nothing else.
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        assert!(drain_messages(&mut peer)
            .iter()
            .any(|message| (message.object, message.opcode) == (40, WL_BUFFER_RELEASE)));

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    fn frame(client: &mut Client, surface: u32, callback: u32) {
        let mut body = wire::Builder::new();
        body.u32(callback);
        client
            .dispatch(request(surface, 3, body).unwrap(), &mut VecDeque::new())
            .unwrap();
    }

    /// A compound commit answers in the order it applies: every buffer
    /// given back, parent before child before grandchild, and only then the
    /// frame callbacks in that same order, each followed by its delete_id.
    #[test]
    fn a_compound_commit_gives_back_and_answers_in_application_order() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("compound-order");
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        get_subsurface(&mut client, 31, 7, 6).unwrap();
        for (surface, buffer, callback) in [(7, 42, 52), (6, 41, 51)] {
            attach_surface(&mut client, surface, buffer).unwrap();
            frame(&mut client, surface, callback);
            commit_surface_request(&mut client, surface);
        }
        assert!(drain_messages(&mut peer).is_empty());
        attach_surface(&mut client, 5, 40).unwrap();
        frame(&mut client, 5, 50);
        commit_surface_request(&mut client, 5);
        let events: Vec<(u32, u16)> = receive_messages(&mut peer, 9)
            .iter()
            .map(|event| (event.object, event.opcode))
            .collect();
        assert_eq!(
            events,
            [
                (40, WL_BUFFER_RELEASE),
                (41, WL_BUFFER_RELEASE),
                (42, WL_BUFFER_RELEASE),
                (50, WL_CALLBACK_DONE),
                (1, 1),
                (51, WL_CALLBACK_DONE),
                (1, 1),
                (52, WL_CALLBACK_DONE),
                (1, 1),
            ]
        );
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    impl Client {
        /// Decide surface `id`'s pending commit into steps without applying.
        fn decide_commit(&mut self, id: u32, runtime: &mut Runtime) -> Vec<CommitStep> {
            let Some(Object::Surface(mut state)) = self.objects.get(&id).cloned() else {
                panic!("no surface {id}");
            };
            let commit = PendingCommit {
                buffer: state.pending_buffer.take(),
                input_region: state.pending_input_region.take(),
                opaque_region: state.pending_opaque_region.take(),
                frame_callbacks: std::mem::take(&mut state.frame_callbacks),
                damage: std::mem::take(&mut state.pending_damage),
            };
            let mut steps = Vec::new();
            self.build_surface_commit(id, state, commit, runtime, &mut steps)
                .unwrap();
            self.build_subsurface_parent_commit(id, false, runtime, &mut steps)
                .unwrap();
            steps
        }
    }

    /// A step decided for a surface that went before it applied draws
    /// nothing, and the client is still owed what td accepted: the buffer
    /// back and the frame callback answered.
    #[test]
    fn a_step_for_a_retired_surface_applies_nothing_and_still_answers() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("stale-step");
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        // Desynchronized, so its commit is its own.
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        commit_surface_request(&mut client, 5);
        let _ = drain_messages(&mut peer);
        attach_surface(&mut client, 6, 40).unwrap();
        frame(&mut client, 6, 50);
        let mut locked = runtime.lock().unwrap();
        let steps = client.decide_commit(6, &mut locked);
        locked.retire_surface(child);
        client.apply_test_steps(steps, &mut locked).unwrap();
        assert_eq!(locked.surface_bytes(child), None, "a retired step drew");
        drop(locked);
        client.release_committed_callbacks().unwrap();
        let events: Vec<(u32, u16)> = receive_messages(&mut peer, 3)
            .iter()
            .map(|event| (event.object, event.opcode))
            .collect();
        assert_eq!(
            events,
            [(40, WL_BUFFER_RELEASE), (50, WL_CALLBACK_DONE), (1, 1)]
        );

        // The same commit decided against the current generation draws.
        attach_surface(&mut client, 6, 41).unwrap();
        let mut locked = runtime.lock().unwrap();
        let steps = client.decide_commit(6, &mut locked);
        client.apply_test_steps(steps, &mut locked).unwrap();
        assert_eq!(
            locked.surface_bytes(child),
            Some(&[0x76u8, 0x54, 0x32, 0][..])
        );
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A departed client's transaction applies nothing; a parent that went
    /// configures no children; a child that went is left out of its
    /// parent's configuration while its siblings are placed.
    #[test]
    fn a_transaction_checks_its_client_parent_and_children_before_applying() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("stale-parent");
        let key = |object| SurfaceKey { client: 88, object };
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        for surface in [6, 7] {
            attach_surface(&mut client, surface, 40).unwrap();
            commit_surface_request(&mut client, surface);
        }

        // The parent retired: neither child is associated.
        let mut locked = runtime.lock().unwrap();
        let steps = client.decide_commit(5, &mut locked);
        locked.retire_surface(key(5));
        client.apply_test_steps(steps, &mut locked).unwrap();
        assert_eq!(locked.subsurface_root(key(6)), Some(key(6)));
        assert_eq!(locked.subsurface_root(key(7)), Some(key(7)));

        // One child retired: only its sibling is associated.
        let steps = client.decide_commit(5, &mut locked);
        locked.retire_surface(key(6));
        client.apply_test_steps(steps, &mut locked).unwrap();
        assert_eq!(locked.subsurface_root(key(6)), Some(key(6)));
        assert_eq!(locked.subsurface_root(key(7)), Some(key(5)));

        // The client gone: nothing at all.
        attach_surface(&mut client, 7, 41).unwrap();
        let before = locked.surface_bytes(key(7)).map(<[u8]>::to_vec);
        let steps = client.decide_commit(7, &mut locked);
        locked.unregister_client_resources(88);
        client.apply_test_steps(steps, &mut locked).unwrap();
        assert_eq!(locked.surface_bytes(key(7)).map(<[u8]>::to_vec), before);
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The subsurface roads that take a surface, or the role that put it in
    /// the scene, away each move the generation a decided step is checked
    /// against; creating a surface stamps one; destroying one or the
    /// client's registration going drops it.
    #[test]
    fn each_retirement_moves_the_surface_generation() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("retirements");
        let generation = |object| {
            runtime
                .lock()
                .unwrap()
                .surface_generation(SurfaceKey { client: 88, object })
        };
        // wl_compositor.create_surface stamps a generation.
        client.insert(2, Object::Compositor { version: 4 }).unwrap();
        let mut create = wire::Builder::new();
        create.u32(8);
        client
            .dispatch(request(2, 0, create).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_ne!(generation(8), 0);
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        get_subsurface(&mut client, 31, 7, 6).unwrap();
        let (five, six, seven) = (generation(5), generation(6), generation(7));
        // wl_subsurface.destroy retires the child's role.
        client
            .dispatch(
                request(30, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_ne!(generation(6), six);
        let six = generation(6);
        get_subsurface(&mut client, 32, 6, 5).unwrap();
        // Destroying a parent orphans its child, and drops its own.
        client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_ne!(generation(6), six);
        assert_eq!(generation(6), 0);
        assert_ne!(generation(7), seven);
        assert_eq!(generation(5), five);
        // The client's registration takes the rest with it.
        runtime.lock().unwrap().unregister_client_resources(88);
        assert_eq!((generation(7), generation(8)), (0, 0));
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// Surface 6 as a desynchronized subsurface of the mapped surface 5, so
    /// each of its commits applies on its own, and a dmabuf `wl_buffer` of
    /// `bytes` at object 60.
    fn dmabuf_fixture(
        label: &str,
        bytes: usize,
    ) -> (
        Client,
        UnixStream,
        Arc<Mutex<Runtime>>,
        PathBuf,
        PathBuf,
        u64,
    ) {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture(label);
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        commit_surface_request(&mut client, 5);
        let dmabuf = DmabufObject::new(DmabufBuffer::for_test(1, 1, bytes));
        let serial = dmabuf.serial;
        client.insert(60, Object::Dmabuf(dmabuf)).unwrap();
        let _ = drain_messages(&mut peer);
        (client, peer, runtime, framebuffer_path, pool_path, serial)
    }

    /// A committed dmabuf is not given back at its commit: its lease holds
    /// it while a surface shows it and charges its device bytes. Replaced,
    /// it is given back once the paint without it is on glass — which an
    /// fbdev paint is when it returns — through the configure worker.
    #[test]
    fn a_committed_dmabuf_is_leased_until_the_paint_that_replaced_it() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path, serial) =
            dmabuf_fixture("dmabuf-lease", 4096);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        assert!(drain_messages(&mut peer).is_empty(), "released at commit");
        assert_eq!(runtime.lock().unwrap().leased_bytes(88), 4096);
        assert!(runtime.lock().unwrap().take_lease_releases(88).is_empty());

        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        let events: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|event| (event.object, event.opcode))
            .collect();
        assert_eq!(events, [(40, WL_BUFFER_RELEASE)]);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.leased_bytes(88), 0);
        assert_eq!(
            locked
                .take_lease_releases(88)
                .into_iter()
                .collect::<Vec<_>>(),
            [(60, serial)]
        );
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// One dmabuf shown on two surfaces is one holding: charged once, and
    /// still held while either shows it.
    #[test]
    fn one_dmabuf_on_two_surfaces_is_charged_once() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, serial) =
            dmabuf_fixture("dmabuf-twice", 4096);
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        commit_surface_request(&mut client, 5);
        for surface in [6, 7] {
            attach_surface(&mut client, surface, 60).unwrap();
            commit_surface_request(&mut client, surface);
        }
        assert_eq!(runtime.lock().unwrap().leased_bytes(88), 4096);
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.leased_bytes(88), 4096, "surface 7 still shows it");
        assert!(locked.take_lease_releases(88).is_empty());
        drop(locked);
        attach_surface(&mut client, 7, 41).unwrap();
        commit_surface_request(&mut client, 7);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.leased_bytes(88), 0);
        assert_eq!(
            locked
                .take_lease_releases(88)
                .into_iter()
                .collect::<Vec<_>>(),
            [(60, serial)]
        );
        drop(locked);

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The client's device ceiling bounds what its leases hold, and a
    /// departed client's leases go with it, owing nothing.
    #[test]
    fn leases_are_bounded_by_the_device_ceiling_and_end_with_the_client() {
        let output = OutputDimensions {
            width: 80,
            height: crate::scene::least_output_height(8),
        };
        let limit = client_device_limit(output);
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("dmabuf-ceiling", limit);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(runtime.lock().unwrap().leased_bytes(88), limit);
        client
            .insert(
                61,
                Object::Dmabuf(DmabufObject::new(DmabufBuffer::for_test(1, 1, 4))),
            )
            .unwrap();
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        attach_surface(&mut client, 7, 61).unwrap();
        let error = client
            .dispatch(
                request(7, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("device bytes"), "{error}");
        runtime.lock().unwrap().unregister_client_resources(88);
        assert_eq!(runtime.lock().unwrap().leased_bytes(88), 0);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A role-less surface's copy of a dmabuf holds its lease, and
    /// destroying the surface ends it in the destroying transaction: given
    /// back with no later commit or paint.
    #[test]
    fn destroying_a_roleless_surface_ends_the_lease_its_copy_held() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, serial) =
            dmabuf_fixture("dmabuf-roleless", 4096);
        attach_surface(&mut client, 7, 60).unwrap();
        commit_surface_request(&mut client, 7);
        assert_eq!(runtime.lock().unwrap().leased_bytes(88), 4096);
        client
            .dispatch(
                request(7, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.leased_bytes(88), 0);
        assert_eq!(
            locked
                .take_lease_releases(88)
                .into_iter()
                .collect::<Vec<_>>(),
            [(60, serial)]
        );
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A pipe standing in for a dmabuf's sync file: the next dmabuf commit
    /// waits on it, and writing to the returned end signals it.
    fn test_fence(client: &mut Client) -> std::io::PipeWriter {
        let (reader, writer) = std::io::pipe().unwrap();
        client
            .test_fences
            .push_back(File::from(std::os::fd::OwnedFd::from(reader)));
        writer
    }

    fn signal(fence: &mut std::io::PipeWriter) {
        fence.write_all(b"x").unwrap();
    }

    /// An ARGB8888 buffer, 1x1 over the fixture pool's first pixel, whose
    /// alpha byte is zero.
    fn insert_argb_buffer(client: &mut Client, object: u32, pool_path: &Path) {
        client
            .insert(
                object,
                Object::Buffer(Buffer {
                    serial: u64::from(object),
                    file: Arc::new(File::open(pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_ARGB8888,
                }),
            )
            .unwrap();
    }

    fn set_opaque_region(client: &mut Client, surface: u32, region: u32) {
        let mut body = wire::Builder::new();
        body.u32(region);
        client
            .dispatch(request(surface, 4, body).unwrap(), &mut VecDeque::new())
            .unwrap();
    }

    fn region_add(client: &mut Client, region: u32, rect: [i32; 4]) {
        let mut body = wire::Builder::new();
        for value in rect {
            body.i32(value);
        }
        client
            .dispatch(request(region, 1, body).unwrap(), &mut VecDeque::new())
            .unwrap();
    }

    /// `set_opaque_region` is double-buffered state: copied at the request,
    /// cached by a synchronized child until its parent commits, and an
    /// ARGB8888 buffer it covers composites opaque. A region that does not
    /// cover the buffer, or none, leaves it blending.
    #[test]
    fn an_opaque_region_covering_the_buffer_makes_it_opaque() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("opaque-region");
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        insert_argb_buffer(&mut client, 43, &pool_path);
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        commit_surface_request(&mut client, 5);
        client
            .insert(70, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        region_add(&mut client, 70, [0, 0, 1, 1]);
        attach_surface(&mut client, 6, 43).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Alpha)
        );

        // Synchronized: the child's commit caches the region.
        set_opaque_region(&mut client, 6, 70);
        // Copied at the request: a later change to the wl_region is not
        // the surface's.
        region_add(&mut client, 70, [5, 5, 1, 1]);
        commit_surface_request(&mut client, 6);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Alpha),
            "applied before the parent's commit"
        );
        commit_surface_request(&mut client, 5);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Opaque)
        );

        // A wider buffer the region does not cover blends again.
        client
            .insert(
                44,
                Object::Buffer(Buffer {
                    serial: 44,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(8)),
                    offset: 0,
                    width: 2,
                    height: 1,
                    stride: 8,
                    format: SHM_ARGB8888,
                }),
            )
            .unwrap();
        attach_surface(&mut client, 6, 44).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Alpha)
        );
        attach_surface(&mut client, 6, 43).unwrap();
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Opaque),
            "the region outlives a buffer it did not cover"
        );

        // The empty region.
        set_opaque_region(&mut client, 6, 0);
        commit_surface_request(&mut client, 6);
        commit_surface_request(&mut client, 5);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Alpha)
        );

        // A role-less surface's region is surface state: its copy, moved
        // into the scene by a new wl_subsurface, is measured against it.
        set_opaque_region(&mut client, 7, 70);
        attach_surface(&mut client, 7, 43).unwrap();
        commit_surface_request(&mut client, 7);
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        commit_surface_request(&mut client, 5);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(SurfaceKey {
                client: 88,
                object: 7,
            }),
            Some(crate::buffer::Opacity::Opaque)
        );
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A region change queued behind a held commit applies with it, and a
    /// later state-only commit that merges into the queue keeps it.
    #[test]
    fn an_opaque_region_survives_a_merge_behind_a_held_commit() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("opaque-merge", 4096);
        let other = SurfaceKey {
            client: 88,
            object: 7,
        };
        insert_argb_buffer(&mut client, 43, &pool_path);
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        commit_surface_request(&mut client, 5);
        attach_surface(&mut client, 7, 43).unwrap();
        commit_surface_request(&mut client, 7);
        client
            .insert(70, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        region_add(&mut client, 70, [0, 0, 1, 1]);

        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        // Queued, then the region merged into it, then a state-only commit
        // (its frame callback makes it a step) merged after it.
        frame(&mut client, 7, 80);
        commit_surface_request(&mut client, 7);
        set_opaque_region(&mut client, 7, 70);
        commit_surface_request(&mut client, 7);
        frame(&mut client, 7, 81);
        commit_surface_request(&mut client, 7);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.held_commits(88), 2);
        assert_eq!(
            locked.surface_opacity(other),
            Some(crate::buffer::Opacity::Alpha)
        );
        signal(&mut fence);
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(
            locked.surface_opacity(other),
            Some(crate::buffer::Opacity::Opaque)
        );
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// An expired fence strips only the buffer: the region its commit
    /// changed still applies, so the surface's next buffer is measured
    /// against it.
    #[test]
    fn an_expired_fence_still_applies_the_opaque_region() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("opaque-expiry", 4096);
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        insert_argb_buffer(&mut client, 43, &pool_path);
        client
            .insert(70, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        region_add(&mut client, 70, [0, 0, 1, 1]);
        let _fence = test_fence(&mut client);
        set_opaque_region(&mut client, 6, 70);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        let late = Instant::now() + crate::fence::FENCE_BOUND + Duration::from_secs(1);
        runtime.lock().unwrap().poll_fences(late);
        assert_eq!(runtime.lock().unwrap().surface_size(child), None);
        attach_surface(&mut client, 6, 43).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(child),
            Some(crate::buffer::Opacity::Opaque)
        );
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A destroyed wl_surface takes its region with it: a new surface on
    /// the same id starts with none.
    #[test]
    fn a_destroyed_surface_forgets_its_opaque_region() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("opaque-destroy");
        let key = SurfaceKey {
            client: 88,
            object: 7,
        };
        insert_argb_buffer(&mut client, 43, &pool_path);
        client
            .insert(70, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        region_add(&mut client, 70, [0, 0, 1, 1]);
        set_opaque_region(&mut client, 7, 70);
        attach_surface(&mut client, 7, 43).unwrap();
        commit_surface_request(&mut client, 7);
        client
            .dispatch(
                request(7, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .insert(7, Object::Surface(SurfaceState::default()))
            .unwrap();
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        commit_surface_request(&mut client, 5);
        attach_surface(&mut client, 7, 43).unwrap();
        commit_surface_request(&mut client, 7);
        assert_eq!(
            runtime.lock().unwrap().surface_opacity(key),
            Some(crate::buffer::Opacity::Alpha)
        );
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A dmabuf commit whose fence has not signalled is held: nothing
    /// reaches the scene, and its frame callback waits with it. When the
    /// fence signals the runtime applies it.
    #[test]
    fn a_dmabuf_commit_waits_for_its_fence() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-hold", 4096);
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        frame(&mut client, 6, 50);
        commit_surface_request(&mut client, 6);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.held_commits(88), 1);
        assert_eq!(locked.surface_size(child), None, "shown before its fence");
        assert_eq!(locked.held_frame_callbacks(88), 1);
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 1, "applied before its fence");
        signal(&mut fence);
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(locked.surface_size(child), Some((1, 1)));
        assert_eq!(locked.held_frame_callbacks(88), 0);
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A client's commits apply in order: a later commit waits behind the
    /// held one, and one after that merges into it, giving back the buffer
    /// it replaced unshown. The client's other surfaces wait behind it too.
    #[test]
    fn later_commits_queue_and_merge_behind_a_held_one() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-queue", 4096);
        let key = |object| SurfaceKey { client: 88, object };
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(runtime.lock().unwrap().held_commits(88), 2);
        assert!(drain_messages(&mut peer).is_empty());
        attach_surface(&mut client, 6, 41).unwrap();
        commit_surface_request(&mut client, 6);
        assert_eq!(runtime.lock().unwrap().held_commits(88), 2, "not merged");
        let events: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|event| (event.object, event.opcode))
            .collect();
        assert_eq!(events, [(40, WL_BUFFER_RELEASE)], "the replaced buffer");

        // The same client's other surface waits behind it too: one FIFO,
        // its commit merged into the queued one.
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        attach_surface(&mut client, 7, 42).unwrap();
        commit_surface_request(&mut client, 7);
        assert_eq!(runtime.lock().unwrap().surface_bytes(key(7)), None);
        assert_eq!(runtime.lock().unwrap().held_commits(88), 2, "merged");

        signal(&mut fence);
        let mut locked = runtime.lock().unwrap();
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(
            locked.surface_bytes(key(6)),
            Some(&[0x76u8, 0x54, 0x32, 0][..])
        );
        assert_eq!(
            locked.surface_bytes(key(7)),
            Some(&[0x19u8, 0x87, 0x45, 0][..])
        );
        assert!(locked
            .take_lease_releases(88)
            .iter()
            .any(|(object, _)| *object == 41));
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// Firefox's shape under a stalled fence: a window committing a child
    /// subsurface and itself every frame while the child's first dmabuf
    /// waits. Every later commit merges into the one queued commit, so the
    /// client holds two however long the stall, is never disconnected,
    /// and every frame callback is kept and answered once it applies.
    #[test]
    fn commits_merge_under_a_stalled_fence_and_never_disconnect() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-stall", 4096);
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        let _ = drain_messages(&mut peer);
        let frames = 40u32;
        for round in 0..frames {
            attach_surface(&mut client, 6, 40 + round % 2).unwrap();
            frame(&mut client, 6, 100 + 2 * round);
            commit_surface_request(&mut client, 6);
            frame(&mut client, 5, 101 + 2 * round);
            commit_surface_request(&mut client, 5);
            let locked = runtime.lock().unwrap();
            assert_eq!(locked.held_commits(88), 2);
            assert_eq!(
                locked.held_frame_callbacks(88),
                2 * usize::try_from(round + 1).unwrap()
            );
        }
        // Each replaced shm buffer was given back as it was merged away.
        let released = drain_messages(&mut peer)
            .iter()
            .filter(|event| event.opcode == WL_BUFFER_RELEASE)
            .count();
        assert_eq!(released, usize::try_from(frames - 1).unwrap());
        assert!(!runtime.lock().unwrap().take_disconnect(88));
        signal(&mut fence);
        let mut locked = runtime.lock().unwrap();
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(locked.held_frame_callbacks(88), 0);
        assert_eq!(
            locked.paced_frame_callbacks(88),
            2 * usize::try_from(frames).unwrap()
        );
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// An expired fence applies the rest of its transaction: the parent's
    /// own commit and its child configuration apply, the child keeps what
    /// it showed, the dmabuf goes back through its lease, and the child's
    /// next buffer is read whole. A role-less parent's copy reaches its
    /// dispatch thread as mail.
    #[test]
    fn an_expired_fence_applies_the_rest_of_its_transaction() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("fence-expiry-rest");
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        client
            .insert(
                60,
                Object::Dmabuf(DmabufObject::new(DmabufBuffer::for_test(1, 1, 4096))),
            )
            .unwrap();
        let _fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 5, 40).unwrap();
        commit_surface_request(&mut client, 5);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.held_commits(88), 1);
        let late = Instant::now() + crate::fence::FENCE_BOUND + Duration::from_secs(1);
        locked.poll_fences(late);
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(
            locked.surface_size(child),
            None,
            "the expired buffer showed"
        );
        assert_eq!(
            locked.subsurface_root(child),
            Some(SurfaceKey {
                client: 88,
                object: 5
            })
        );
        assert_eq!(locked.leased_bytes(88), 0);
        assert!(locked.take_read_whole(child));
        drop(locked);
        // The role-less parent's copy arrives before its next request.
        frame(&mut client, 7, 70);
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState {
                inactive_contents: Some(_),
                ..
            }))
        ));
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// One FIFO per client across a popup and its parent: the parent's
    /// commit made while the menu's dmabuf waits applies after it.
    #[test]
    fn a_parent_commit_waits_behind_its_held_popup() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) = mapped_popup("fence-popup");
        client
            .insert(
                60,
                Object::Dmabuf(DmabufObject::new(DmabufBuffer::for_test(1, 1, 4096))),
            )
            .unwrap();
        let mut fence = test_fence(&mut client);
        let mut attach = wire::Builder::new();
        attach.u32(60);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit_surface_request(&mut client, 6);
        frame(&mut client, 5, 71);
        commit(&mut client).unwrap();
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.held_commits(88), 2);
        assert_eq!(locked.held_frame_callbacks(88), 1, "the parent's waits");
        signal(&mut fence);
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(locked.held_frame_callbacks(88), 0);
        drop(locked);
        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// "In a row" means it: a dmabuf commit that applies — at once, its
    /// fence already signalled — ends the run, so two expiries, a good
    /// frame and two more disconnect no one.
    #[test]
    fn an_applied_dmabuf_commit_ends_the_run_of_expired_fences() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-run", 4096);
        let mut fences = Vec::new();
        let mut expire = |client: &mut Client| {
            fences.push(test_fence(client));
            attach_surface(client, 6, 60).unwrap();
            commit_surface_request(client, 6);
            let late = Instant::now() + crate::fence::FENCE_BOUND + Duration::from_secs(1);
            runtime.lock().unwrap().poll_fences(late);
        };
        expire(&mut client);
        expire(&mut client);
        // No fence stands in, so this one applies at once.
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        expire(&mut client);
        expire(&mut client);
        assert!(!runtime.lock().unwrap().take_disconnect(88));
        expire(&mut client);
        assert!(runtime.lock().unwrap().take_disconnect(88));
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A queued null attach survives a later change of state alone: the
    /// surface's latest buffer is none, so it applies emptied.
    #[test]
    fn a_queued_null_attach_survives_a_later_state_only_commit() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-detach", 4096);
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 40).unwrap();
        commit_surface_request(&mut client, 6);
        attach_surface(&mut client, 6, 0).unwrap();
        commit_surface_request(&mut client, 6);
        let mut region = wire::Builder::new();
        region.u32(0);
        client
            .dispatch(request(6, 5, region).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit_surface_request(&mut client, 6);
        signal(&mut fence);
        let mut locked = runtime.lock().unwrap();
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(locked.surface_size(child), None, "the null attach was lost");
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// Under headless automation a commit queued behind a held one applies
    /// without breaking the client's commit numbering, and the client is
    /// not current while one of its commits is held.
    #[test]
    fn headless_numbering_counts_applied_commits_not_held_ones() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture_mode("fence-headless", true);
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        commit_surface_request(&mut client, 5);
        client
            .insert(
                60,
                Object::Dmabuf(DmabufObject::new(DmabufBuffer::for_test(1, 1, 4096))),
            )
            .unwrap();
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        for buffer in [40, 41] {
            attach_surface(&mut client, 6, buffer).unwrap();
            commit_surface_request(&mut client, 6);
        }
        signal(&mut fence);
        let mut locked = runtime.lock().unwrap();
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert!(
            !locked.take_disconnect(88),
            "a held commit broke the numbering"
        );
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }
    /// A synchronized child's dmabuf holds its parent's commit: the fence
    /// is taken at the child's commit and the parent's commit, which
    /// applies the cache, waits on it.
    #[test]
    fn a_held_synchronized_child_holds_its_parents_commit() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("fence-sync");
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        client
            .insert(
                60,
                Object::Dmabuf(DmabufObject::new(DmabufBuffer::for_test(1, 1, 4096))),
            )
            .unwrap();
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        frame(&mut client, 5, 51);
        commit_surface_request(&mut client, 5);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.held_commits(88), 1);
        assert_eq!(locked.surface_size(child), None);
        signal(&mut fence);
        locked.poll_fences(Instant::now());
        assert_eq!(locked.held_commits(88), 0);
        assert_eq!(locked.surface_size(child), Some((1, 1)));
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A fence that does not signal within its bound leaves the surface as it
    /// was, its callbacks still answered and its lease ended. Three in a
    /// row ask the configure worker to disconnect the client, and a
    /// departed client's held commits go with it.
    #[test]
    fn fences_past_their_bound_leave_the_surface_and_three_disconnect() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-expiry", 4096);
        let child = SurfaceKey {
            client: 88,
            object: 6,
        };
        let mut fences = Vec::new();
        for round in 0..crate::fence::MAX_FENCE_EXPIRIES {
            fences.push(test_fence(&mut client));
            attach_surface(&mut client, 6, 60).unwrap();
            frame(&mut client, 6, 50 + u32::from(round));
            commit_surface_request(&mut client, 6);
            let mut locked = runtime.lock().unwrap();
            assert!(!locked.take_disconnect(88));
            let late = Instant::now() + crate::fence::FENCE_BOUND + Duration::from_secs(1);
            locked.poll_fences(late);
            assert_eq!(locked.held_commits(88), 0);
            assert_eq!(
                locked.surface_size(child),
                None,
                "an expired commit applied"
            );
            assert_eq!(locked.paced_frame_callbacks(88), usize::from(round) + 1);
        }
        assert!(runtime.lock().unwrap().take_disconnect(88));

        fences.push(test_fence(&mut client));
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        let mut locked = runtime.lock().unwrap();
        assert_eq!(locked.held_commits(88), 1);
        locked.unregister_client_resources(88);
        assert_eq!(locked.held_commits(88), 0);
        drop(locked);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The waiter's own wait: a real `poll` over the held sync file wakes
    /// when it signals and the commit applies.
    #[test]
    fn the_fence_waiter_applies_a_commit_when_its_fence_signals() {
        // The kernel's export, reachable on a host only for its refusal: a
        // descriptor that is not a dma-buf has no fences to export.
        let not_a_dmabuf = File::open("/dev/null").unwrap();
        let refused = sys::dma_buf_export_sync_file(&not_a_dmabuf).unwrap_err();
        assert!(
            refused.contains("DMA_BUF_IOCTL_EXPORT_SYNC_FILE"),
            "{refused}"
        );
        let (mut client, _peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("fence-waiter", 4096);
        let (wake, writer) = crate::fence::wake_pipe().unwrap();
        runtime.lock().unwrap().set_fence_wake(writer);
        let mut fence = test_fence(&mut client);
        attach_surface(&mut client, 6, 60).unwrap();
        commit_surface_request(&mut client, 6);
        signal(&mut fence);
        let (mut fences, mut polled) = (Vec::new(), Vec::new());
        crate::fence::wait_once(&runtime, &wake, &mut fences, &mut polled).unwrap();
        assert_eq!(runtime.lock().unwrap().held_commits(88), 0);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }
    /// A cursor is drawn from linear bytes, so a dmabuf committed to one is
    /// declined as an oversized image is: never leased, given back at once,
    /// and the cross stands.
    #[test]
    fn a_dmabuf_cursor_is_given_back_at_once_and_never_leased() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path, _) =
            dmabuf_fixture("dmabuf-cursor", 4096);
        client
            .insert(
                8,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Cursor),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        attach_surface(&mut client, 8, 60).unwrap();
        commit_surface_request(&mut client, 8);
        let events: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|event| (event.object, event.opcode))
            .collect();
        assert_eq!(events, [(60, WL_BUFFER_RELEASE)]);
        assert_eq!(runtime.lock().unwrap().leased_bytes(88), 0);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The worker's release names the buffer only while the id still does:
    /// a destroyed `wl_buffer`, or its id given to another buffer, is told
    /// nothing.
    #[test]
    fn a_worker_release_is_sent_only_while_the_id_names_the_buffer() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path, serial) =
            dmabuf_fixture("dmabuf-registry", 4096);
        give_back_from_worker(&client.outbound, &client.buffers, 60, serial).unwrap();
        give_back_from_worker(&client.outbound, &client.buffers, 60, serial + 1).unwrap();
        let events: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|event| (event.object, event.opcode))
            .collect();
        assert_eq!(events, [(60, WL_BUFFER_RELEASE)]);
        client
            .dispatch(
                request(60, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let _ = drain_messages(&mut peer);
        give_back_from_worker(&client.outbound, &client.buffers, 60, serial).unwrap();
        assert!(drain_messages(&mut peer).is_empty());
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }
    #[test]
    fn unroled_contents_replace_detach_and_gain_subsurface_visibility() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("unroled-content");
        let key = SurfaceKey {
            client: 88,
            object: 6,
        };
        for (buffer, color) in [(40, [0x21, 0x43, 0x65, 0]), (41, [0x76, 0x54, 0x32, 0])] {
            attach_surface(&mut client, 6, buffer).unwrap();
            let mut frame = wire::Builder::new();
            frame.u32(50);
            client
                .dispatch(request(6, 3, frame).unwrap(), &mut VecDeque::new())
                .unwrap();
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            let replies = receive_messages(&mut peer, 3);
            assert_eq!(
                replies
                    .iter()
                    .map(|reply| (reply.object, reply.opcode))
                    .collect::<Vec<_>>(),
                [(buffer, WL_BUFFER_RELEASE), (50, WL_CALLBACK_DONE), (1, 1)]
            );
            assert_eq!(client.mapped_total.host_bytes(), 4);
            assert_eq!(runtime.lock().unwrap().surface_size(key), None);
            assert!(!runtime.lock().unwrap().layout_snapshot().contains_key(&key));
            assert!(!fs::read(&framebuffer_path)
                .unwrap()
                .as_chunks::<4>()
                .0
                .contains(&color));
        }
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));
        client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        for buffer in [40, 0, 41] {
            attach_surface(&mut client, 7, buffer).unwrap();
            client
                .dispatch(
                    request(7, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            assert_eq!(
                client.mapped_total.host_bytes(),
                if buffer == 0 { 0 } else { 4 }
            );
        }
        client
            .dispatch(
                request(7, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn xdg_construction_refuses_pending_and_committed_unroled_buffers() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("unroled-xdg");
        client.insert(21, Object::XdgWmBase).unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        for committed in [false, true] {
            if committed {
                client
                    .dispatch(
                        request(6, 6, wire::Builder::new()).unwrap(),
                        &mut VecDeque::new(),
                    )
                    .unwrap();
            }
            let mut xdg = wire::Builder::new();
            xdg.u32(30);
            xdg.u32(6);
            assert!(client
                .dispatch(request(21, 2, xdg).unwrap(), &mut VecDeque::new())
                .unwrap_err()
                .contains("attached or committed buffer"));
            assert_eq!(
                client.protocol_error_code,
                XDG_WM_BASE_ERROR_INVALID_SURFACE_STATE
            );
            assert_eq!(client.protocol_error_object, Some(21));
            assert!(!client.objects.contains_key(&30));
        }
        // Direct dispatch can recover; production disconnects on either error.
        attach_surface(&mut client, 6, 0).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        // A pending null attach on this empty core surface carries no buffer.
        attach_surface(&mut client, 6, 0).unwrap();
        let mut xdg = wire::Builder::new();
        xdg.u32(30);
        xdg.u32(6);
        client
            .dispatch(request(21, 2, xdg).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn resizing_a_large_toplevel_keeps_its_subsurface_within_the_client_budget() {
        let dir = crate::temp_dir::TempDir::new("td-wayland-surface-budget").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 3840, 2160, 3840 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        install_foreign_toplevel(&mut client, 5, 9, 10, 50);
        client
            .insert(6, Object::Surface(SurfaceState::default()))
            .unwrap();
        client.insert(20, Object::Subcompositor).unwrap();
        get_subsurface(&mut client, 30, 6, 5).unwrap();

        let size = 3836 * 2112 * 4;
        let file = File::create(dir.path().join("pool")).unwrap();
        file.set_len(size as u64).unwrap();
        let pool = Pool {
            file: Arc::new(File::open(dir.path().join("pool")).unwrap()),
            charge: Arc::new(AtomicUsize::new(size)),
            size,
        };
        for (id, width, height) in [(40, 1918, 2112), (41, 3158, 544), (42, 3836, 2112)] {
            client
                .create_buffer(pool.clone(), id, 0, width, height, width * 4, SHM_XRGB8888)
                .unwrap();
        }
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let (_, serial, _) = receive_configure(&mut peer, &mut Vec::new(), 9, 10);
        let mut ack = wire::Builder::new();
        ack.u32(serial);
        client
            .dispatch(request(9, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();

        for (surface, buffer) in [(6, 41), (5, 40), (5, 42)] {
            attach_surface(&mut client, surface, buffer).unwrap();
            client
                .dispatch(
                    request(surface, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        }
        assert_eq!(client.mapped_total.host_bytes(), 39_278_336);
        assert_eq!(
            runtime.lock().unwrap().surface_size(SurfaceKey {
                client: 88,
                object: 5
            }),
            Some((3836, 2112))
        );
    }

    #[test]
    fn unroled_content_enforces_client_and_dimension_bounds_before_copying() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("unroled-bounds");
        fs::write(&pool_path, []).unwrap(); // Any attempted copy would fail.
        let byte_limit = client_surface_limit(runtime.lock().unwrap().output().dimensions);
        client.mapped_total = BufferCharge::shm(byte_limit);
        attach_surface(&mut client, 6, 40).unwrap();
        let error = client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("client surfaces need"), "{error}");
        client.mapped_total = BufferCharge::none();
        let Some(Object::Buffer(buffer)) = client.objects.get_mut(&40) else {
            panic!("missing fixture buffer");
        };
        buffer.width = 80 * MAX_SURFACE_OUTPUT_MULTIPLIER + 1;
        attach_surface(&mut client, 6, 40).unwrap();
        let error = client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("scale-1 output bound"), "{error}");
        assert_eq!(client.mapped_total.host_bytes(), 0);
        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn retired_subsurface_accepts_commits_and_restores_current_content() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("retired-commit");
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x21, 0x43, 0x65, 0]));

        client
            .dispatch(
                request(30, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x21, 0x43, 0x65, 0]));
        assert!(matches!(
            client.objects.get(&6),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::SubsurfaceRetired),
                inactive_contents: Some(_),
                ..
            }))
        ));

        attach_surface(&mut client, 6, 41).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));

        get_subsurface(&mut client, 31, 6, 5).unwrap();
        assert!(matches!(
            client.objects.get(&6),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Subsurface(31)),
                inactive_contents: None,
                ..
            }))
        ));
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x76, 0x54, 0x32, 0]));

        // Replacing and destroying a newly recreated role object before its
        // parent's first commit are both legal. The current image remains
        // unmapped, and no active/inactive accounting copy may be stranded.
        client
            .dispatch(
                request(31, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        get_subsurface(&mut client, 32, 6, 5).unwrap();
        client
            .dispatch(
                request(32, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        attach_surface(&mut client, 6, 42).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x19, 0x87, 0x45, 0]));

        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x19, 0x87, 0x45, 0]));
        assert!(matches!(
            client.objects.get(&6),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Subsurface(32)),
                inactive_contents: None,
                ..
            }))
        ));

        client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);

        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    #[test]
    fn inherited_sync_crosses_clean_intermediate_subsurfaces() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("nested-sync");
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        get_subsurface(&mut client, 31, 7, 6).unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        attach_surface(&mut client, 7, 42).unwrap();
        client
            .dispatch(
                request(7, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert!(matches!(
            client.objects.get(&31),
            Some(Object::Subsurface {
                cached: CachedSurfaceCommit {
                    committed: false,
                    ..
                },
                ..
            })
        ));

        let mut position = wire::Builder::new();
        position.i32(7);
        position.i32(9);
        client
            .dispatch(request(31, 1, position).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&31),
            Some(Object::Subsurface {
                position: (7, 9),
                pending_position: None,
                ..
            })
        ));

        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    #[test]
    fn destroying_a_subsurface_parent_unmaps_and_inerts_each_direct_child() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            subsurface_fixture("parent-life");
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        get_subsurface(&mut client, 31, 7, 5).unwrap();
        client
            .dispatch(
                request(30, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(31, 5, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        attach_surface(&mut client, 7, 42).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(7, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 8);
        runtime.lock().unwrap().take_writes();

        client
            .dispatch(
                request(5, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        assert_eq!(runtime.lock().unwrap().take_writes().len(), 1);
        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface {
                surface: Some(6),
                parent: None,
                ..
            })
        ));
        assert!(matches!(
            client.objects.get(&31),
            Some(Object::Subsurface {
                surface: Some(7),
                parent: None,
                ..
            })
        ));
        assert!(!fs::read(&framebuffer_path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .contains(&[0x21, 0x43, 0x65, 0]));

        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    #[test]
    fn orphaned_synchronized_child_commits_and_completes_callbacks_directly() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("orphan-progress");
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        attach_surface(&mut client, 6, 40).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(5, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface {
                parent: None,
                synchronized: false,
                ..
            })
        ));
        attach_surface(&mut client, 6, 41).unwrap();
        let mut frame = wire::Builder::new();
        frame.u32(50);
        client
            .dispatch(request(6, 3, frame).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert!(!client.objects.contains_key(&50));
        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface {
                cached: CachedSurfaceCommit {
                    committed: false,
                    frame_callbacks,
                    ..
                },
                ..
            }) if frame_callbacks.is_empty()
        ));

        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    #[test]
    fn cached_callbacks_are_retired_on_each_subsurface_teardown_path() {
        for (suffix, destroy_object) in [("role", 30), ("child", 6), ("parent", 5)] {
            let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
                subsurface_fixture(&format!("cached-callback-{suffix}"));
            get_subsurface(&mut client, 30, 6, 5).unwrap();
            let mut frame = wire::Builder::new();
            frame.u32(50);
            client
                .dispatch(request(6, 3, frame).unwrap(), &mut VecDeque::new())
                .unwrap();
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            assert!(matches!(client.objects.get(&50), Some(Object::Callback)));

            client
                .dispatch(
                    request(destroy_object, 0, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            assert!(!client.objects.contains_key(&50));
            let events = receive_messages(&mut peer, 2);
            assert_eq!((events[0].object, events[0].opcode), (1, 1));
            let mut args = wire::Cursor::new(&events[0].payload);
            assert_eq!(args.u32().unwrap(), 50);
            args.finish().unwrap();
            client.insert(50, Object::Callback).unwrap();

            let _ = fs::remove_file(framebuffer_path);
            let _ = fs::remove_file(pool_path);
        }
    }

    #[test]
    fn hidden_synchronized_commits_stop_at_the_per_client_bound() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-cached-commit-bound-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();

        for index in 0..=MAX_CACHED_SUBSURFACE_COMMITS {
            let index = u32::try_from(index).unwrap();
            let surface = 10 + index;
            let role = 200 + index;
            let state = SurfaceState {
                role: Some(SurfaceRole::Subsurface(role)),
                ..SurfaceState::default()
            };
            client
                .insert(surface, Object::Surface(state.clone()))
                .unwrap();
            client
                .insert(
                    role,
                    Object::Subsurface {
                        surface: Some(surface),
                        parent: Some(5),
                        position: (0, 0),
                        pending_position: None,
                        synchronized: true,
                        cached: CachedSurfaceCommit::default(),
                    },
                )
                .unwrap();
            let result = client.cache_subsurface_commit(surface, state);
            if usize::try_from(index).unwrap() < MAX_CACHED_SUBSURFACE_COMMITS {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("cached subsurface-commit limit"), "{error}");
            }
        }
        assert_eq!(
            client.cached_subsurface_commits(),
            MAX_CACHED_SUBSURFACE_COMMITS
        );
        assert_eq!(
            client.resources.snapshot().cached_commits,
            MAX_CACHED_SUBSURFACE_COMMITS
        );

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn subsurface_role_cycles_and_foreign_restack_targets_are_protocol_errors() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            subsurface_fixture("errors");
        get_subsurface(&mut client, 30, 6, 5).unwrap();

        let error = get_subsurface(&mut client, 31, 5, 6).unwrap_err();
        assert!(error.contains("cycle"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            WL_SUBCOMPOSITOR_ERROR_BAD_SURFACE
        );
        assert_eq!(client.protocol_error_object, Some(20));
        assert!(!client.objects.contains_key(&31));

        let mut self_reference = wire::Builder::new();
        self_reference.u32(6);
        let error = client
            .dispatch(
                request(30, 2, self_reference).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("not a sibling"), "{error}");
        assert_eq!(client.protocol_error_code, WL_SUBSURFACE_ERROR_BAD_SURFACE);
        assert_eq!(client.protocol_error_object, Some(30));

        let _ = fs::remove_file(framebuffer_path);
        let _ = fs::remove_file(pool_path);
    }

    #[test]
    fn subsurface_depth_admission_matches_synchronization_walk() {
        let stem = format!(
            "td-wayland-subsurface-depth-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(3, server, runtime, test_keymap()).unwrap();
        client.insert(20, Object::Subcompositor).unwrap();

        let root = 100u32;
        client
            .insert(root, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut parent = root;
        let mut role_objects = Vec::new();
        for depth in 1..=MAX_SUBSURFACE_DEPTH {
            let depth = u32::try_from(depth).unwrap();
            let surface = root + depth;
            let role = 200 + depth;
            client
                .insert(surface, Object::Surface(SurfaceState::default()))
                .unwrap();
            get_subsurface(&mut client, role, surface, parent).unwrap();
            role_objects.push(role);
            parent = surface;
        }
        assert!(client.subsurface_is_synchronized(parent));

        let excess_surface = root + u32::try_from(MAX_SUBSURFACE_DEPTH).unwrap() + 1;
        client
            .insert(excess_surface, Object::Surface(SurfaceState::default()))
            .unwrap();
        let error = get_subsurface(&mut client, 400, excess_surface, parent).unwrap_err();
        assert!(error.contains("depth"), "{error}");

        for role in role_objects {
            client
                .dispatch(
                    request(role, 5, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        }
        assert!(!client.subsurface_is_synchronized(parent));

        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The numbers this interface is spoken in, pinned by VALUE. Every other
    /// test here compares what went out against these same constants, so a
    /// constant that agrees with the code and not with the protocol is one they
    /// would all still pass — and the client on the other end, which knows the
    /// real numbers, would read `server_side` as `client_side` and draw its own
    /// titlebar anyway.
    #[test]
    fn the_decoration_protocol_numbers_are_the_protocols() {
        assert_eq!(DECORATION_MODE_CLIENT_SIDE, 1);
        assert_eq!(DECORATION_MODE_SERVER_SIDE, 2);
        assert_eq!(DECORATION_ERROR_UNCONFIGURED_BUFFER, 0);
        assert_eq!(DECORATION_ERROR_ALREADY_CONSTRUCTED, 1);
        assert_eq!(DECORATION_ERROR_ORPHANED, 2);
        assert_eq!(DECORATION_CONFIGURE, 0);
    }

    /// The whole point of the interface for a tiling compositor: the client is
    /// told, before it has drawn anything, that it is not the one drawing the
    /// titlebar.
    #[test]
    fn a_toplevel_is_told_the_compositor_draws_its_decorations() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-configure");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// `set_mode` is a PREFERENCE, and the compositor's answer need not agree.
    /// A client asking to draw its own titlebar is told `server_side` anyway —
    /// which is the case that would double the title band if td deferred to it.
    #[test]
    fn a_client_asking_to_draw_its_own_titlebar_is_still_told_server_side() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-set-mode");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let mut set_mode = wire::Builder::new();
        set_mode.u32(DECORATION_MODE_CLIENT_SIDE);
        client
            .dispatch(request(12, 1, set_mode).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        // unset_mode is the client withdrawing the preference, and is answered
        // the same way: the answer never depended on it.
        client
            .dispatch(
                request(12, 2, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// Answering EVERY ask is what this pins, rather than answering the first:
    /// `configure` is the only way the mode is carried, so a compositor that
    /// stayed silent on a repeat request would leave a client that asked twice
    /// waiting on an event that never comes.
    #[test]
    fn a_mode_td_already_serves_is_still_answered() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-same-mode");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let mut set_mode = wire::Builder::new();
        set_mode.u32(DECORATION_MODE_SERVER_SIDE);
        client
            .dispatch(request(12, 1, set_mode).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A mode outside the enum is the client's mistake and is refused rather
    /// than rounded to the answer td was going to give anyway — which would
    /// tell a client that sent 0 for `server_side` that it had been understood.
    #[test]
    fn a_decoration_mode_outside_the_enum_is_refused() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-bad-mode");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let mut set_mode = wire::Builder::new();
        set_mode.u32(0);
        let error = client
            .dispatch(request(12, 1, set_mode).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("undefined mode 0"), "{error}");
        // Refused INSTEAD of answered: a configure beside the error would tell
        // the client the request it is being disconnected over was understood.
        peer.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut scratch = [0u8; 64];
        assert!(
            peer.read(&mut scratch).is_err(),
            "a refused mode owes no configure"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// `already_constructed`, by its own code rather than as a disconnect with
    /// nothing on it: the client asked for a second decoration on one toplevel.
    #[test]
    fn a_second_decoration_for_one_toplevel_is_refused() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-twice");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let error = get_decoration(&mut client, 13, 10).unwrap_err();
        assert!(error.contains("already has decoration 12"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            DECORATION_ERROR_ALREADY_CONSTRUCTED
        );
        // Refused BEFORE the object was made, so the id the client named is
        // still free — it is holding nothing the compositor also thinks exists.
        assert!(!client.objects.contains_key(&13));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// Destroying the decoration gives the slot back, so the refusal above is
    /// about one being LIVE rather than about one ever having existed.
    #[test]
    fn destroying_a_decoration_lets_the_toplevel_take_another() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-reask");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);
        client
            .dispatch(
                request(12, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        // The destroy is acknowledged with wl_display.delete_id before the next
        // decoration's configure, so the read below must skip it.
        receive_messages(&mut peer, 1);

        get_decoration(&mut client, 13, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 13), DECORATION_MODE_SERVER_SIDE);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// `unconfigured_buffer`. The protocol refuses a decoration for a window
    /// that already has pixels, and the ordinary way to reach it is a client
    /// that mapped itself and asked afterwards — so the buffer this checks for
    /// is a COMMITTED one, which has left the server's pending state and is the
    /// scene's.
    #[test]
    fn decorating_a_window_that_already_has_pixels_is_refused() {
        let (mut client, _peer, runtime, framebuffer_path) = toplevel_fixture("decoration-mapped");
        let key = SurfaceKey {
            client: 88,
            object: 5,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                key,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        assert!(runtime.lock().unwrap().is_mapped(key));

        let error = get_decoration(&mut client, 12, 10).unwrap_err();
        assert!(error.contains("had a buffer"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            DECORATION_ERROR_UNCONFIGURED_BUFFER
        );
        assert!(!client.objects.contains_key(&12));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The same refusal for the other half of "has a buffer": one ATTACHED and
    /// not yet committed, which never reaches the scene and so is invisible to
    /// the query above.
    #[test]
    fn decorating_a_window_with_a_buffer_attached_is_refused_too() {
        let (mut client, _peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-attached");
        let pool_path = framebuffer_path.with_extension("pool");
        fs::write(&pool_path, [1u8, 2, 3, 0]).unwrap();
        client.objects.insert(
            5,
            Object::Surface(SurfaceState {
                pending_buffer: Some(PendingBuffer::Buffer {
                    offset: (0, 0),
                    object: 7,
                    buffer: Buffer {
                        serial: 1,
                        file: Arc::new(File::open(&pool_path).unwrap()),
                        pool_charge: Arc::new(AtomicUsize::new(4)),
                        offset: 0,
                        width: 1,
                        height: 1,
                        stride: 4,
                        format: SHM_XRGB8888,
                    },
                }),
                ..SurfaceState::default()
            }),
        );

        let error = get_decoration(&mut client, 12, 10).unwrap_err();
        assert!(error.contains("had a buffer"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            DECORATION_ERROR_UNCONFIGURED_BUFFER
        );
        assert!(!client.objects.contains_key(&12));

        let _ = fs::remove_file(&pool_path);
        let _ = fs::remove_file(&framebuffer_path);
    }

    /// `orphaned`: the decoration must go before the thing it decorates. The
    /// toplevel is left INTACT by the refusal — it is the object the diagnostic
    /// names, and tearing it down while telling the client it should not have
    /// would leave the two disagreeing about what still exists.
    #[test]
    fn a_toplevel_destroyed_under_its_decoration_is_orphaned() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-orphan");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let error = client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("before its decoration 12"), "{error}");
        assert_eq!(client.protocol_error_code, DECORATION_ERROR_ORPHANED);
        assert!(client.objects.contains_key(&10));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// Destroying them in the order the protocol asks for works, which is what
    /// makes the refusal above about ORDER rather than about decorations
    /// blocking a toplevel from ever being destroyed.
    #[test]
    fn a_decorated_toplevel_is_destroyed_once_its_decoration_is() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-order");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);
        client
            .dispatch(
                request(12, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.objects.contains_key(&10));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// Wayland scopes an error CODE to the INTERFACE of the object it names, so
    /// which object goes out is half the meaning. `already_constructed` is
    /// raised from the MANAGER's request, and the manager defines no errors at
    /// all — a client told code 1 against it can only read an undefined error.
    /// It names the decoration the client just asked for instead, whose proxy
    /// the client already holds.
    #[test]
    fn a_creation_error_names_the_decoration_rather_than_the_manager() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-error-object");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let mut again = wire::Builder::new();
        again.u32(13);
        again.u32(10);
        let mut bytes = again.message(11, 1).unwrap();
        let error = dispatch_buffered(&mut client, &mut bytes, &mut VecDeque::new()).unwrap_err();
        assert!(error.contains("already has decoration 12"), "{error}");

        let events = receive_messages(&mut peer, 1);
        let event = events.first().unwrap();
        assert_eq!((event.object, event.opcode), (1, 0), "wl_display.error");
        let mut payload = wire::Cursor::new(&event.payload);
        assert_eq!(
            payload.u32().unwrap(),
            13,
            "the error names the decoration, not the manager that raised it"
        );
        assert_eq!(payload.u32().unwrap(), DECORATION_ERROR_ALREADY_CONSTRUCTED);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The same rule, on the case where getting it wrong is not merely
    /// undefined but WRONG: `orphaned` is 2, and 2 on an `xdg_toplevel` is
    /// `invalid_size`. Named against the toplevel whose destroy raised it, a
    /// client would be told its window was the wrong size.
    #[test]
    fn the_orphaned_error_names_the_decoration_and_not_the_toplevel() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-orphan-object");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let mut bytes = wire::Builder::new().message(10, 0).unwrap();
        let error = dispatch_buffered(&mut client, &mut bytes, &mut VecDeque::new()).unwrap_err();
        assert!(error.contains("before its decoration 12"), "{error}");

        let events = receive_messages(&mut peer, 1);
        let event = events.first().unwrap();
        assert_eq!((event.object, event.opcode), (1, 0), "wl_display.error");
        let mut payload = wire::Cursor::new(&event.payload);
        assert_eq!(
            payload.u32().unwrap(),
            12,
            "orphaned belongs to the decoration; on the toplevel 2 is invalid_size"
        );
        assert_eq!(payload.u32().unwrap(), DECORATION_ERROR_ORPHANED);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A mode is applied on the `xdg_surface.configure` that FOLLOWS it, and
    /// the client acknowledges that serial — so answering `set_mode` with the
    /// decoration event alone leaves a mapped window waiting and still drawing
    /// its own titlebar. The layout has not moved, so the tracker would
    /// deduplicate the configure away; this is the assertion that it is asked
    /// for anyway.
    #[test]
    fn setting_a_mode_owes_the_surface_configure_the_client_acknowledges() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-reconfigure");
        let Some(Object::XdgSurface { configure, .. }) = client.objects.get(&9).cloned() else {
            panic!("fixture lost its xdg_surface");
        };

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let mapped = ViewStatus::Visible(ToplevelState {
            width: 100,
            height: 100,
            activated: true,
            fullscreen: false,
        });
        configure.lock().unwrap().initial(1).unwrap();
        configure.lock().unwrap().acknowledge(1).unwrap();
        assert!(configure
            .lock()
            .unwrap()
            .update(mapped, 2)
            .unwrap()
            .is_some());
        // Still: the next update is deduplicated, which is what would swallow
        // the configure the mode answer owes.
        assert!(configure
            .lock()
            .unwrap()
            .update(mapped, 3)
            .unwrap()
            .is_none());

        let mut set_mode = wire::Builder::new();
        set_mode.u32(DECORATION_MODE_CLIENT_SIDE);
        client
            .dispatch(request(12, 1, set_mode).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let owed = configure
            .lock()
            .unwrap()
            .update(mapped, 4)
            .unwrap()
            .expect("set_mode owes an xdg_surface.configure for the client to ack");
        assert_eq!(owed.serial, 4);
        // The layout itself is untouched: a window is not resized because its
        // titlebar was discussed.
        assert_eq!((owed.state.width, owed.state.height), (100, 100));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The legal-but-unusual ordering that makes creation need the same answer
    /// `set_mode` does: commit empty, ACKNOWLEDGE the initial configure, and
    /// only then ask for a decoration. `unconfigured_buffer` permits it — no
    /// buffer has been attached — so the mapping configure this would otherwise
    /// ride on has already been spent, and the client would draw its first
    /// frame against a mode it never got an ack-able serial for.
    #[test]
    fn creating_a_decoration_after_the_initial_ack_still_owes_a_configure() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-late-create");
        let Some(Object::XdgSurface { configure, .. }) = client.objects.get(&9).cloned() else {
            panic!("fixture lost its xdg_surface");
        };
        let mapped = ViewStatus::Visible(ToplevelState {
            width: 100,
            height: 100,
            activated: true,
            fullscreen: false,
        });
        configure.lock().unwrap().initial(1).unwrap();
        configure.lock().unwrap().acknowledge(1).unwrap();
        assert!(configure
            .lock()
            .unwrap()
            .update(mapped, 2)
            .unwrap()
            .is_some());
        assert!(configure
            .lock()
            .unwrap()
            .update(mapped, 3)
            .unwrap()
            .is_none());

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        assert!(
            configure
                .lock()
                .unwrap()
                .update(mapped, 4)
                .unwrap()
                .is_some(),
            "creating a decoration owes the configure its mode is applied on"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The protocol says so explicitly, and it is the manager's ONE lifetime
    /// rule: destroying it is not destroying the decorations it made. A client
    /// that binds the manager, decorates its window and drops the manager it no
    /// longer needs must keep the decoration it asked for.
    #[test]
    fn destroying_the_manager_leaves_the_decorations_it_made() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-manager-destroy");

        get_decoration(&mut client, 12, 10).unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        client
            .dispatch(
                request(11, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        receive_messages(&mut peer, 1);
        assert!(!client.objects.contains_key(&11));

        // Still a decoration, and still answering.
        client
            .dispatch(
                request(12, 2, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(configured_mode(&mut peer, 12), DECORATION_MODE_SERVER_SIDE);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The manager refuses an id that is not a toplevel rather than making a
    /// decoration that decorates nothing.
    #[test]
    fn a_decoration_for_something_that_is_not_a_toplevel_is_refused() {
        let (mut client, _peer, _runtime, framebuffer_path) =
            toplevel_fixture("decoration-non-toplevel");

        let error = get_decoration(&mut client, 12, 5).unwrap_err();
        assert!(error.contains("non-toplevel 5"), "{error}");
        assert!(!client.objects.contains_key(&12));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// `set_window_geometry(x, y, width, height)` on the xdg_surface at 9.
    fn set_geometry(
        client: &mut Client,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), String> {
        let mut request_body = wire::Builder::new();
        request_body.i32(x);
        request_body.i32(y);
        request_body.i32(width);
        request_body.i32(height);
        client.dispatch(request(9, 3, request_body).unwrap(), &mut VecDeque::new())
    }

    /// `wl_surface.commit` on the surface at 5, which is what applies the
    /// double-buffered state above.
    fn commit(client: &mut Client) -> Result<(), String> {
        client.dispatch(
            request(5, 6, wire::Builder::new()).unwrap(),
            &mut VecDeque::new(),
        )
    }

    /// The fixture's surface, told which xdg_surface it is under. The fixture
    /// leaves the role unset, and a commit skips the whole XDG path without it.
    fn adopt_role(client: &mut Client) {
        client.objects.insert(
            5,
            Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Xdg(9)),
                ..SurfaceState::default()
            }),
        );
    }

    fn surface_key() -> SurfaceKey {
        SurfaceKey {
            client: 88,
            object: 5,
        }
    }

    /// The geometry is double-buffered state: the request records it and the
    /// wl_surface's own commit is what applies it. A compositor that applied it
    /// on arrival would crop a window to bounds measured for a buffer that has
    /// not been attached yet.
    #[test]
    fn a_window_geometry_waits_for_the_commit_that_applies_it() {
        let (mut client, _peer, runtime, framebuffer_path) = toplevel_fixture("geometry-pending");
        adopt_role(&mut client);

        set_geometry(&mut client, 12, 13, 40, 30).unwrap();
        assert_eq!(runtime.lock().unwrap().window_geometry(surface_key()), None);

        commit(&mut client).unwrap();
        assert_eq!(
            runtime.lock().unwrap().window_geometry(surface_key()),
            Some(WindowGeometry {
                x: 12,
                y: 13,
                width: 40,
                height: 30,
            })
        );

        // The pending slot is spent, so a commit that says nothing about the
        // geometry leaves the one already in force rather than re-applying it.
        commit(&mut client).unwrap();
        assert!(matches!(
            client.objects.get(&9),
            Some(Object::XdgSurface {
                pending_geometry: None,
                ..
            })
        ));
        assert_eq!(
            runtime.lock().unwrap().window_geometry(surface_key()),
            Some(WindowGeometry {
                x: 12,
                y: 13,
                width: 40,
                height: 30,
            })
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// `invalid_size`, by the code the protocol names for it. Every side is
    /// tried in both wrong directions: zero and negative are one refusal in the
    /// code and two different mistakes in a toolkit.
    #[test]
    fn a_window_geometry_with_a_side_that_is_not_positive_is_refused() {
        let (mut client, _peer, runtime, framebuffer_path) = toplevel_fixture("geometry-invalid");
        adopt_role(&mut client);

        for (width, height) in [(0, 30), (40, 0), (-1, 30), (40, -1), (0, 0)] {
            let error = set_geometry(&mut client, 0, 0, width, height).unwrap_err();
            assert!(error.contains("is not positive"), "{error}");
            assert_eq!(
                client.protocol_error_code, XDG_SURFACE_ERROR_INVALID_SIZE,
                "{width}x{height} was refused under the wrong code"
            );
            // Refused before anything was recorded, so a client whose error is
            // somehow survived is not holding a geometry the compositor also
            // thinks is pending.
            assert!(matches!(
                client.objects.get(&9),
                Some(Object::XdgSurface {
                    pending_geometry: None,
                    ..
                })
            ));
        }
        commit(&mut client).unwrap();
        assert_eq!(runtime.lock().unwrap().window_geometry(surface_key()), None);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A commit that takes the buffer AWAY still applies the geometry it
    /// carries. That is the one shape where the crop is applied on its own, and
    /// it matters for the same reason the unmap keeps the previous one: nothing
    /// re-sends a geometry, so one dropped here is a window tiled by its shadow
    /// margins from its next map onwards.
    #[test]
    fn an_unmapping_commit_still_applies_its_geometry() {
        let (mut client, _peer, runtime, framebuffer_path) = toplevel_fixture("geometry-unmap");
        adopt_role(&mut client);
        // wl_surface.attach with a null buffer, which is the unmap.
        let mut attach = wire::Builder::new();
        attach.u32(0);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(5, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();

        set_geometry(&mut client, 7, 8, 21, 22).unwrap();
        commit(&mut client).unwrap();
        assert_eq!(
            runtime.lock().unwrap().window_geometry(surface_key()),
            Some(WindowGeometry {
                x: 7,
                y: 8,
                width: 21,
                height: 22,
            })
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// "A role must be assigned before any other requests are made to the
    /// xdg_surface object", so a geometry set before `get_toplevel` is
    /// `not_constructed` rather than state held for a role nobody has asked
    /// for. It is the FIRST thing checked, before the arguments.
    #[test]
    fn a_geometry_before_the_role_object_is_refused() {
        let (mut client, _peer, runtime, framebuffer_path) = toplevel_fixture("geometry-early");
        // Back to an xdg_surface with no role object, which is what a client
        // has if it sets a geometry this early.
        client.objects.insert(
            9,
            Object::XdgSurface {
                surface: 5,
                wm_base: 50,
                role_object: None,
                assigned: None,
                configure: Arc::new(Mutex::new(ConfigureTracker::new())),
                pending_geometry: None,
            },
        );
        client.objects.remove(&10);

        let error = set_geometry(&mut client, 6, 6, 20, 20).unwrap_err();
        assert!(error.contains("before its role object"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_SURFACE_ERROR_NOT_CONSTRUCTED
        );
        // A geometry that is ALSO the wrong size answers for the role first: a
        // client that has not asked for a window yet is told that rather than
        // told about its arguments.
        let error = set_geometry(&mut client, 0, 0, 0, 20).unwrap_err();
        assert!(error.contains("before its role object"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_SURFACE_ERROR_NOT_CONSTRUCTED
        );
        assert!(matches!(
            client.objects.get(&9),
            Some(Object::XdgSurface {
                pending_geometry: None,
                ..
            })
        ));

        // Nothing to apply once the role does arrive, since nothing was kept.
        let mut request_body = wire::Builder::new();
        request_body.u32(10);
        client
            .dispatch(request(9, 1, request_body).unwrap(), &mut VecDeque::new())
            .unwrap();
        adopt_role(&mut client);
        commit(&mut client).unwrap();
        assert_eq!(runtime.lock().unwrap().window_geometry(surface_key()), None);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The geometry is the xdg_surface's, so the toplevel going does not take
    /// it and the xdg_surface going does. The distinction is reachable: a
    /// client that destroys its toplevel and asks for another on the same
    /// xdg_surface is reusing the window it already measured.
    #[test]
    fn a_geometry_outlives_the_toplevel_and_dies_with_the_xdg_surface() {
        let (mut client, mut peer, runtime, framebuffer_path) =
            toplevel_fixture("geometry-destroy");
        adopt_role(&mut client);
        set_geometry(&mut client, 4, 4, 24, 24).unwrap();
        commit(&mut client).unwrap();
        assert!(runtime
            .lock()
            .unwrap()
            .window_geometry(surface_key())
            .is_some());

        // A second geometry that no commit has applied, so the destroy below is
        // asked about both halves of this state at once.
        set_geometry(&mut client, 5, 5, 25, 25).unwrap();
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            runtime
                .lock()
                .unwrap()
                .window_geometry(surface_key())
                .is_some(),
            "the toplevel took the xdg_surface's geometry with it"
        );
        assert!(
            matches!(
                client.objects.get(&9),
                Some(Object::XdgSurface {
                    pending_geometry: Some(WindowGeometry {
                        x: 5,
                        y: 5,
                        width: 25,
                        height: 25,
                    }),
                    ..
                })
            ),
            "the toplevel took a geometry the client is still owed"
        );

        client
            .dispatch(
                request(9, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(runtime.lock().unwrap().window_geometry(surface_key()), None);

        // Drained rather than asserted about: the destroys above answer with
        // delete_id, which this test is not the one that checks.
        let mut scratch = [0u8; 256];
        let _ = peer.read(&mut scratch);
        let _ = fs::remove_file(&framebuffer_path);
    }

    #[test]
    fn ack_dispatch_wakes_the_latest_configure_after_backpressure() {
        let stem = format!(
            "td-wayland-configure-backpressure-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let key = SurfaceKey {
            client: 88,
            object: 5,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                key,
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();

        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(88, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let tracker = Arc::new(Mutex::new(ConfigureTracker::new()));
        {
            let mut tracker = tracker.lock().unwrap();
            tracker.initial(999).unwrap();
            tracker.acknowledge(999).unwrap();
        }
        client
            .insert(
                9,
                Object::XdgSurface {
                    surface: 5,
                    wm_base: 50,
                    role_object: Some(RoleObject::Toplevel(10)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::clone(&tracker),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                10,
                Object::XdgToplevel {
                    xdg_surface: 9,
                    decoration: None,
                },
            )
            .unwrap();
        client.configurations.lock().unwrap().insert(
            key,
            ConfigureRegistration {
                xdg_surface: 9,
                toplevel: 10,
                tracker: Arc::clone(&tracker),
            },
        );

        let subscription = runtime.lock().unwrap().subscribe(88).unwrap();
        let (receiver, stop) = subscription.split();
        let worker_stop = stop.clone();
        let worker_runtime = Arc::clone(&runtime);
        let configurations = Arc::clone(&client.configurations);
        let outbound = Arc::clone(&client.outbound);
        let deletes = Arc::clone(&client.pending_deletes);
        let worker = thread::spawn(move || {
            configure_worker(
                receiver,
                worker_stop,
                worker_runtime,
                configurations,
                outbound,
                88,
                deletes,
                Arc::new(Mutex::new(BTreeMap::new())),
            )
        });

        // One tile filling the 120x80 tiling area less its gaps and band.
        let tile = (
            i32::try_from(120 - 2 * crate::scene::GAP).unwrap(),
            i32::try_from(80 - 2 * crate::scene::GAP - crate::scene::TITLE_HEIGHT).unwrap(),
        );
        let mut received = Vec::new();
        let (primed_size, primed_serial, primed_activated) =
            receive_configure(&mut peer, &mut received, 9, 10);
        assert_eq!(primed_size, tile);
        assert!(primed_activated);
        {
            let mut tracker = tracker.lock().unwrap();
            tracker.acknowledge(primed_serial).unwrap();
            for offset in 0..crate::configure::MAX_OUTSTANDING {
                let width = i32::try_from(offset).unwrap().saturating_add(1);
                let serial = u32::try_from(offset).unwrap().saturating_add(1000);
                assert!(tracker
                    .update(
                        ViewStatus::Visible(ToplevelState {
                            width,
                            height: 10,
                            activated: false,
                            fullscreen: false,
                        }),
                        serial,
                    )
                    .unwrap()
                    .is_some());
            }
        }

        let mut ack = wire::Builder::new();
        ack.u32(1000);
        client
            .dispatch(request(9, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();
        let (size, serial, activated) = receive_configure(&mut peer, &mut received, 9, 10);
        assert_eq!(size, tile);
        assert!(activated);
        assert_ne!(serial, 0);

        stop.stop();
        worker.join().unwrap().unwrap();
        runtime.lock().unwrap().unsubscribe(88);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn event_write_after_peer_departure_is_clean_disconnect() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-disconnect-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        drop(peer);

        let mut first = wire::Builder::new();
        first.u32(2);
        client.send(1, 1, first).unwrap();
        assert!(client.disconnected().unwrap());
        let mut second = wire::Builder::new();
        second.u32(3);
        client.send(1, 1, second).unwrap();
        assert!(client.send(0, 1, wire::Builder::new()).is_err());

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn disconnected_client_suppresses_later_writes() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-suppress-write-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        client.outbound.lock().unwrap().disconnected = true;
        let mut event = wire::Builder::new();
        event.u32(2);

        client.send(1, 1, event).unwrap();

        let mut received = [0u8; 16];
        let error = peer.read(&mut received).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn unread_event_makes_peer_reset_a_clean_server_exit() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-recv-reset-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (mut server, peer) = UnixStream::pair().unwrap();
        server.write_all(b"unread event").unwrap();
        drop(peer);

        serve_client(server, 1, runtime, test_keymap()).unwrap();

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn queued_request_stops_dispatch_when_its_reply_finds_closed_peer() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-dispatch-disconnect-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        let mut get_registry = wire::Builder::new();
        get_registry.u32(2);
        let mut bytes = get_registry.message(1, 1).unwrap();
        let mut fds = VecDeque::new();
        drop(peer);

        assert_eq!(
            dispatch_buffered(&mut client, &mut bytes, &mut fds).unwrap(),
            DispatchOutcome::Disconnected
        );
        assert!(bytes.is_empty());
        assert!(client.disconnected().unwrap());

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn queued_request_with_closed_peer_makes_clean_server_exit() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-server-disconnect-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        let mut get_registry = wire::Builder::new();
        get_registry.u32(2);
        peer.write_all(&get_registry.message(1, 1).unwrap())
            .unwrap();
        drop(peer);

        serve_client(server, 1, runtime, test_keymap()).unwrap();

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn pool_and_buffer_bounds_fail_closed() {
        let path = std::env::temp_dir().join(format!(
            "td-wayland-bounds-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, vec![0u8; 64]).unwrap();
        let pool = Pool {
            file: Arc::new(File::open(&path).unwrap()),
            charge: Arc::new(AtomicUsize::new(64)),
            size: 64,
        };
        let framebuffer_path = path.with_extension("fb");
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        let directory = File::open(std::env::temp_dir()).unwrap();
        let raw = std::os::fd::IntoRawFd::into_raw_fd(directory);
        let mut descriptors = VecDeque::from([raw]);
        assert_eq!(
            client.create_pool(2, 1, &mut descriptors).unwrap_err(),
            "wl_shm pool must be a regular file"
        );
        assert!(descriptors.is_empty());
        assert!(client
            .create_buffer(pool.clone(), 2, 0, 4, 4, 15, SHM_XRGB8888)
            .is_err());
        assert!(client
            .create_buffer(pool, 2, 0, 4, 5, 16, SHM_XRGB8888)
            .is_err());
        fs::remove_file(path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn shm_pool_accounting_follows_buffers_and_refunds_the_last_reference() {
        let stem = format!(
            "td-wayland-pool-accounting-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [0u8; 4]).unwrap();
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        let mut pools = Vec::new();
        let first_pool_id = 10_u32;
        let overflow_pool_id = first_pool_id
            .checked_add(u32::try_from(MAX_CLIENT_SHM_POOLS).unwrap())
            .unwrap();
        let charged_pool_size = MAX_CLIENT_SHM_BYTES / MAX_CLIENT_SHM_POOLS;
        for id in first_pool_id..=overflow_pool_id {
            let pool = Pool {
                file: Arc::new(File::open(&pool_path).unwrap()),
                charge: Arc::new(AtomicUsize::new(charged_pool_size)),
                size: charged_pool_size,
            };
            pools.push(pool.clone());
            if id < overflow_pool_id {
                client.insert(id, Object::Pool(pool)).unwrap();
            }
        }
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage {
                pools: MAX_CLIENT_SHM_POOLS,
                bytes: MAX_CLIENT_SHM_BYTES,
            }
        );
        assert_eq!(client.resources.snapshot().shm_pools, MAX_CLIENT_SHM_POOLS);
        assert_eq!(client.resources.snapshot().shm_bytes, MAX_CLIENT_SHM_BYTES);

        let first = pools.first().unwrap().clone();
        let buffer_id = overflow_pool_id.checked_add(1).unwrap();
        client
            .create_buffer(first, buffer_id, 0, 1, 1, 4, SHM_XRGB8888)
            .unwrap();
        client.remove_object(first_pool_id).unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage {
                pools: MAX_CLIENT_SHM_POOLS,
                bytes: MAX_CLIENT_SHM_BYTES,
            },
            "destroying a pool object refunded backing a buffer still retains"
        );

        let overflow = pools.get(MAX_CLIENT_SHM_POOLS).unwrap().clone();
        let error = client
            .insert(overflow_pool_id, Object::Pool(overflow.clone()))
            .unwrap_err();
        assert!(
            error.contains(&format!(
                "{} wl_shm pools",
                MAX_CLIENT_SHM_POOLS.saturating_add(1)
            )),
            "{error}"
        );
        client.remove_object(buffer_id).unwrap();
        client
            .insert(overflow_pool_id, Object::Pool(overflow))
            .unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage {
                pools: MAX_CLIENT_SHM_POOLS,
                bytes: MAX_CLIENT_SHM_BYTES,
            }
        );
        assert!(require_shm_usage(ShmUsage {
            pools: MAX_CLIENT_SHM_POOLS,
            bytes: MAX_CLIENT_SHM_BYTES.saturating_add(1),
        })
        .is_err());

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn resized_pool_charge_remains_until_the_last_buffer_reference() {
        let stem = format!(
            "td-wayland-pool-resize-accounting-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [0u8; 64]).unwrap();
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        let pool = Pool {
            file: Arc::new(File::open(&pool_path).unwrap()),
            charge: Arc::new(AtomicUsize::new(8)),
            size: 8,
        };
        client.insert(10, Object::Pool(pool.clone())).unwrap();
        client
            .create_buffer(pool, 20, 0, 1, 1, 4, SHM_XRGB8888)
            .unwrap();

        let mut resize = wire::Builder::new();
        resize.i32(32);
        client
            .dispatch(request(10, 2, resize).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage {
                pools: 1,
                bytes: 32,
            }
        );
        let resized = client
            .objects
            .get(&10)
            .and_then(|object| match object {
                Object::Pool(pool) => Some(pool.clone()),
                _ => None,
            })
            .unwrap();
        client
            .create_buffer(resized, 21, 28, 1, 1, 4, SHM_XRGB8888)
            .unwrap();
        client.remove_object(10).unwrap();
        client.remove_object(21).unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage {
                pools: 1,
                bytes: 32,
            },
            "a pre-resize buffer partially refunded a live pool resource"
        );
        client.remove_object(20).unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage::default()
        );

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn aggregate_shm_ceiling_rejects_resize_before_updating_shared_charge() {
        let stem = format!(
            "td-wayland-pool-resize-bound-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        let pool_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&pool_path)
            .unwrap();
        pool_file
            .set_len(u64::try_from(MAX_POOL_BYTES).unwrap())
            .unwrap();
        drop(pool_file);
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        let mib = 1024 * 1024;
        for (id, size) in [
            (10, 64 * mib),
            (11, 64 * mib),
            (12, 64 * mib),
            (13, 61 * mib),
            (14, mib),
        ] {
            client
                .insert(
                    id,
                    Object::Pool(Pool {
                        file: Arc::new(File::open(&pool_path).unwrap()),
                        charge: Arc::new(AtomicUsize::new(size)),
                        size,
                    }),
                )
                .unwrap();
        }
        assert_eq!(
            client
                .retained_shm_usage_replacing(None, None)
                .unwrap()
                .bytes,
            254 * mib
        );

        let mut resize = wire::Builder::new();
        resize.i32(i32::try_from(4 * mib).unwrap());
        let error = client
            .dispatch(request(14, 2, resize).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("declared wl_shm bytes"), "{error}");
        let Some(Object::Pool(pool)) = client.objects.get(&14) else {
            panic!("pool object disappeared after a refused resize");
        };
        assert_eq!(pool.size, mib);
        assert_eq!(pool.charge.load(Ordering::Relaxed), mib);

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn shm_charge_survives_pending_and_cached_attaches_after_objects_die() {
        let stem = format!(
            "td-wayland-pool-cached-accounting-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [0u8; 4]).unwrap();
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 32).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        client.insert(20, Object::Subcompositor).unwrap();
        for surface in [5, 6] {
            client
                .insert(surface, Object::Surface(SurfaceState::default()))
                .unwrap();
        }
        get_subsurface(&mut client, 30, 6, 5).unwrap();
        let pool = Pool {
            file: Arc::new(File::open(&pool_path).unwrap()),
            charge: Arc::new(AtomicUsize::new(4)),
            size: 4,
        };
        client.insert(10, Object::Pool(pool.clone())).unwrap();
        client
            .create_buffer(pool, 7, 0, 1, 1, 4, SHM_XRGB8888)
            .unwrap();
        attach_surface(&mut client, 6, 7).unwrap();
        client.remove_object(10).unwrap();
        client.remove_object(7).unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage { pools: 1, bytes: 4 },
            "the pending attach lost its pool charge with the protocol objects"
        );

        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage { pools: 1, bytes: 4 },
            "moving the attach into a synchronized cache lost its charge"
        );
        client
            .dispatch(
                request(30, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            client.retained_shm_usage_replacing(None, None).unwrap(),
            ShmUsage::default()
        );

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn noncursor_commits_are_bounded_by_twice_the_scale_one_output_before_copy() {
        let stem = format!(
            "td-wayland-output-bound-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [0u8; 4]).unwrap();
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 80, 60, 320).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let buffer = Buffer {
            serial: 1,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(161usize.saturating_mul(4))),
            offset: 0,
            width: 161,
            height: 1,
            stride: 161usize.saturating_mul(4),
            format: SHM_XRGB8888,
        };
        let state = SurfaceState {
            pending_buffer: Some(PendingBuffer::Buffer {
                object: 7,
                buffer: buffer.clone(),
                offset: (0, 0),
            }),
            role: Some(SurfaceRole::Subsurface(30)),
            ..SurfaceState::default()
        };
        let shared = Arc::clone(&runtime);
        let mut runtime = shared.lock().unwrap();
        let error = client
            .commit_surface_with_runtime(5, state, &mut runtime)
            .unwrap_err();
        assert!(error.contains("161x1"), "{error}");
        assert!(error.contains("bound 160x120"), "{error}");
        drop(runtime);
        client
            .insert(
                30,
                Object::Subsurface {
                    surface: Some(5),
                    parent: Some(4),
                    position: (0, 0),
                    pending_position: None,
                    synchronized: true,
                    cached: CachedSurfaceCommit::default(),
                },
            )
            .unwrap();
        let cached = SurfaceState {
            pending_buffer: Some(PendingBuffer::Buffer {
                object: 7,
                buffer,
                offset: (0, 0),
            }),
            role: Some(SurfaceRole::Subsurface(30)),
            ..SurfaceState::default()
        };
        let error = client.cache_subsurface_commit(5, cached).unwrap_err();
        assert!(error.contains("scale-1 output bound 160x120"), "{error}");
        assert!(matches!(
            client.objects.get(&30),
            Some(Object::Subsurface {
                cached: CachedSurfaceCommit {
                    committed: false,
                    ..
                },
                ..
            })
        ));

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn callback_and_compound_event_queues_stop_at_their_exact_bounds() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-event-bounds-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, runtime, test_keymap()).unwrap();
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        for callback in 1000..1000 + u32::try_from(MAX_PENDING_FRAME_CALLBACKS).unwrap() {
            let mut frame = wire::Builder::new();
            frame.u32(callback);
            client
                .dispatch(request(5, 3, frame).unwrap(), &mut VecDeque::new())
                .unwrap();
        }
        let mut excess = wire::Builder::new();
        excess.u32(2000);
        let error = client
            .dispatch(request(5, 3, excess).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("pending frame-callback limit"), "{error}");
        assert!(!client.objects.contains_key(&2000));

        client
            .insert(
                7,
                Object::Buffer(Buffer {
                    serial: 1,
                    file: Arc::new(File::open(&framebuffer_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        client.begin_deferred_outbound().unwrap();
        for _ in 0..MAX_DEFERRED_BUFFER_RELEASES {
            client
                .send(7, WL_BUFFER_RELEASE, wire::Builder::new())
                .unwrap();
        }
        let error = client
            .send(7, WL_BUFFER_RELEASE, wire::Builder::new())
            .unwrap_err();
        assert!(error.contains("releases=513"), "{error}");
        client.discard_deferred_outbound();

        client.begin_deferred_outbound().unwrap();
        for _ in 0..MAX_DEFERRED_EVENTS {
            client.send(1, 0, wire::Builder::new()).unwrap();
        }
        let error = client.send(1, 0, wire::Builder::new()).unwrap_err();
        assert!(error.contains("events=2049"), "{error}");
        client.discard_deferred_outbound();

        let large = "x".repeat(65_519);
        client.begin_deferred_outbound().unwrap();
        for _ in 0..4 {
            let mut event = wire::Builder::new();
            event.string(&large).unwrap();
            client.send(1, 0, event).unwrap();
        }
        client.send(1, 0, wire::Builder::new()).unwrap();
        client.send(1, 0, wire::Builder::new()).unwrap();
        assert_eq!(
            client.deferred_outbound.as_ref().unwrap().bytes,
            MAX_DEFERRED_EVENT_BYTES
        );
        let error = client.send(1, 0, wire::Builder::new()).unwrap_err();
        assert!(error.contains("bytes=262152"), "{error}");
        client.discard_deferred_outbound();

        let resources = client.resources.snapshot();
        assert_eq!(resources.frame_callbacks, MAX_PENDING_FRAME_CALLBACKS);
        assert_eq!(resources.deferred_events, MAX_DEFERRED_EVENTS);
        assert_eq!(resources.deferred_bytes, MAX_DEFERRED_EVENT_BYTES);

        fs::remove_file(framebuffer_path).unwrap();
    }

    /// Under a backend that queues, a commit's frame callback is answered
    /// by the configure worker once the paint showing the commit lands. Until
    /// then it counts against the client's bound and its id stays reserved.
    #[test]
    fn frame_callbacks_are_answered_when_their_paint_lands() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let runtime = Arc::new(Mutex::new(Runtime::new(chain)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let (receiver, stop) = runtime.lock().unwrap().subscribe(1).unwrap().split();
        let worker_stop = stop.clone();
        let worker_runtime = Arc::clone(&runtime);
        let configurations = Arc::clone(&client.configurations);
        let outbound = Arc::clone(&client.outbound);
        let deletes = Arc::clone(&client.pending_deletes);
        let worker = thread::spawn(move || {
            configure_worker(
                receiver,
                worker_stop,
                worker_runtime,
                configurations,
                outbound,
                1,
                deletes,
                Arc::new(Mutex::new(BTreeMap::new())),
            )
        });
        {
            let mut runtime = runtime.lock().unwrap();
            runtime
                .pointer_frame(1, 10, 10, &[], crate::pointer::PointerScroll::default())
                .unwrap();
            runtime.flush_paint().unwrap();
        }
        let shown = runtime.lock().unwrap().frame_in_flight().unwrap();

        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut frame = wire::Builder::new();
        frame.u32(50);
        client
            .dispatch(request(5, 3, frame).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            drain_messages(&mut peer).is_empty(),
            "answered before its paint landed"
        );
        assert_eq!(client.pending_frame_callbacks().unwrap(), 1);
        let reused = client.insert(50, Object::Callback).unwrap_err();
        assert!(reused.contains("reused before delete_id"), "{reused}");

        let first_start = Instant::now();
        runtime
            .lock()
            .unwrap()
            .output_event(crate::output::OutputEvent::Presented(shown))
            .unwrap();
        peer.set_read_timeout(None).unwrap();
        let events = receive_messages(&mut peer, 2);
        assert_eq!((events[0].object, events[0].opcode), (50, WL_CALLBACK_DONE));
        assert_eq!((events[1].object, events[1].opcode), (1, 1));
        let first_end = Instant::now();
        let first_ms = wire::Cursor::new(&events[0].payload).u32().unwrap();
        // The worker reports them sent after writing, so a moment later.
        let deadline = Instant::now() + Duration::from_secs(2);
        while client.pending_frame_callbacks().unwrap() != 0 {
            assert!(
                Instant::now() < deadline,
                "the worker never reported them sent"
            );
            thread::sleep(Duration::from_millis(5));
        }
        client.insert(50, Object::Callback).unwrap();

        // The client can keep asking on this same image. With no output
        // event to wake the worker, its deadline must deliver the callbacks.
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        // Give the wire clock a measurable interval on a quiet test host.
        thread::sleep(Duration::from_millis(30));
        for callback in [51, 52, 53] {
            let start = Instant::now();
            let mut frame = wire::Builder::new();
            frame.u32(callback);
            client
                .dispatch(request(5, 3, frame).unwrap(), &mut VecDeque::new())
                .unwrap();
            client
                .dispatch(
                    request(5, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            let events = receive_messages(&mut peer, 2);
            assert_eq!(
                (events[0].object, events[0].opcode),
                (callback, WL_CALLBACK_DONE)
            );
            assert_eq!((events[1].object, events[1].opcode), (1, 1));
            let ms = wire::Cursor::new(&events[0].payload).u32().unwrap();
            let elapsed = u128::from(ms.wrapping_sub(first_ms));
            let lower = start.duration_since(first_end).as_millis();
            let upper = first_start.elapsed().as_millis() + 1;
            assert!(
                (lower..=upper).contains(&elapsed),
                "frame timestamp advanced {elapsed} ms, expected {lower}..={upper}"
            );
        }
        assert!(runtime.lock().unwrap().frame_in_flight().is_none());

        stop.stop();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn surface_destroy_retires_callbacks_and_flushes_after_runtime_unlock() {
        let framebuffer_path = std::env::temp_dir().join(format!(
            "td-wayland-destroy-callbacks-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 4, 4, 16).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let key = SurfaceKey {
            client: 1,
            object: 5,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                key,
                Surface::from_shm_pixels(1, 1, vec![0, 0, 0, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(1, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let callbacks: Vec<u32> =
            (1000..1000 + u32::try_from(MAX_PENDING_FRAME_CALLBACKS).unwrap()).collect();
        client
            .insert(
                5,
                Object::Surface(SurfaceState {
                    frame_callbacks: callbacks.clone(),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        for callback in &callbacks {
            client.insert(*callback, Object::Callback).unwrap();
        }

        // Holding the outbound gate makes the production transaction stop at
        // its flush. The scene removal proves it got past the runtime work;
        // taking Runtime then proves that gate is reached only after unlock.
        let outbound = Arc::clone(&client.outbound);
        let held = outbound.lock().unwrap();
        let (started, running) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            started.send(()).unwrap();
            let destroyed = client.dispatch(
                request(5, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            );
            finished.send((client, destroyed)).unwrap();
        });
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut removed_while_flush_blocked = false;
        for _ in 0..200 {
            if let Ok(runtime) = runtime.try_lock() {
                if !runtime.is_mapped(key) {
                    removed_while_flush_blocked = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(removed_while_flush_blocked);
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(held);
        let (mut client, destroyed) = result.recv_timeout(Duration::from_secs(2)).unwrap();
        destroyed.unwrap();
        assert!(callbacks
            .iter()
            .all(|callback| !client.objects.contains_key(callback)));
        assert_eq!(client.pending_frame_callbacks().unwrap(), 0);
        client
            .insert(7, Object::Surface(SurfaceState::default()))
            .unwrap();
        for callback in 2000..2000 + u32::try_from(MAX_PENDING_FRAME_CALLBACKS).unwrap() {
            let mut frame = wire::Builder::new();
            frame.u32(callback);
            client
                .dispatch(request(7, 3, frame).unwrap(), &mut VecDeque::new())
                .unwrap();
        }
        assert_eq!(
            client.pending_frame_callbacks().unwrap(),
            MAX_PENDING_FRAME_CALLBACKS
        );
        worker.join().unwrap();

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn attached_buffer_survives_client_side_object_destruction() {
        let stem = format!(
            "td-wayland-buffer-life-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        let pixels = [0x21u8, 0x43, 0x65, 0];
        fs::write(&pool_path, pixels).unwrap();
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            8,
            crate::scene::least_output_height(2),
            32,
        )
        .unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(2, server, runtime, test_keymap()).unwrap();
        let mut configure = ConfigureTracker::new();
        configure.initial(44).unwrap();
        configure.acknowledge(44).unwrap();
        client
            .insert(
                5,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Xdg(9)),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        client
            .insert(
                9,
                Object::XdgSurface {
                    surface: 5,
                    wm_base: 50,
                    role_object: Some(RoleObject::Toplevel(10)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::new(Mutex::new(configure)),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                10,
                Object::XdgToplevel {
                    xdg_surface: 9,
                    decoration: None,
                },
            )
            .unwrap();
        client
            .insert(
                7,
                Object::Buffer(Buffer {
                    serial: 99,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();

        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(5, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(7, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        let frame = fs::read(&framebuffer_path).unwrap();
        assert!(frame.as_chunks::<4>().0.contains(&pixels));

        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let frame = fs::read(&framebuffer_path).unwrap();
        assert!(!frame.as_chunks::<4>().0.contains(&pixels));
        let reset = match client.objects.get(&9) {
            Some(Object::XdgSurface {
                role_object: None,
                configure,
                ..
            }) => Some(Arc::clone(configure)),
            _ => None,
        }
        .unwrap();
        assert!(!reset.lock().unwrap().initial_sent());
        assert!(!reset.lock().unwrap().can_attach());

        let mut new_toplevel = wire::Builder::new();
        new_toplevel.u32(11);
        client
            .dispatch(request(9, 1, new_toplevel).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut geometry = wire::Builder::new();
        for value in [0, 0, 1, 1] {
            geometry.i32(value);
        }
        client
            .dispatch(request(9, 3, geometry).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let configured = match client.objects.get(&9) {
            Some(Object::XdgSurface {
                role_object: Some(RoleObject::Toplevel(11)),
                configure,
                ..
            }) => Some(Arc::clone(configure)),
            _ => None,
        }
        .unwrap();
        assert!(configured.lock().unwrap().initial_sent());
        assert!(!configured.lock().unwrap().can_attach());
        fs::remove_file(framebuffer_path).unwrap();
        fs::remove_file(pool_path).unwrap();
    }

    #[test]
    fn input_region_state_is_copied_on_set_and_applied_on_commit() {
        let stem = format!(
            "td-wayland-input-region-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(2, server, Arc::clone(&runtime), test_keymap()).unwrap();
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        client
            .insert(6, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        // A displayed surface needs a role; unroled input state stays inert.
        client.insert(7, Object::XdgWmBase).unwrap();
        let mut xdg = wire::Builder::new();
        xdg.u32(8);
        xdg.u32(5);
        client
            .dispatch(request(7, 2, xdg).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut toplevel = wire::Builder::new();
        toplevel.u32(9);
        client
            .dispatch(request(8, 1, toplevel).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        let mut add = wire::Builder::new();
        for value in [1, 2, 3, 4] {
            add.i32(value);
        }
        client
            .dispatch(request(6, 1, add).unwrap(), &mut VecDeque::new())
            .unwrap();
        let expected = match client.objects.get(&6) {
            Some(Object::Region(region)) => region.clone(),
            _ => Arc::new(InputRegion::new()),
        };
        let key = SurfaceKey {
            client: 2,
            object: 5,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                key,
                Surface::from_shm_pixels(32, 32, vec![1; 32 * 32 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let rect = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&key)
            .unwrap()
            .rect;
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                1,
                i32::try_from(rect.x).unwrap(),
                i32::try_from(rect.y).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .pointer_snapshot()
                .focus
                .map(|target| target.surface),
            Some(key)
        );
        let mut set = wire::Builder::new();
        set.u32(6);
        client
            .dispatch(request(5, 5, set).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut later_add = wire::Builder::new();
        for value in [0, 0, 1, 1] {
            later_add.i32(value);
        }
        client
            .dispatch(request(6, 1, later_add).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState {
                pending_input_region: Some(Some(region)),
                ..
            })) if region == &expected
        ));

        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(runtime.lock().unwrap().pointer_snapshot().focus, None);
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState {
                pending_input_region: None,
                input_region: Some(region),
                ..
            })) if region == &expected
        ));

        let mut reset = wire::Builder::new();
        reset.u32(0);
        client
            .dispatch(request(5, 5, reset).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState {
                pending_input_region: None,
                input_region: None,
                ..
            }))
        ));
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn input_region_limits_are_bounded_noops_without_disconnect() {
        let stem = format!(
            "td-wayland-input-region-limit-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(3, server, runtime, test_keymap()).unwrap();

        for object in 10..26 {
            client
                .insert(object, Object::Region(Arc::new(InputRegion::new())))
                .unwrap();
            for _ in 0..MAX_INPUT_REGION_OPERATIONS {
                let mut add = wire::Builder::new();
                for value in [0, 0, 1, 1] {
                    add.i32(value);
                }
                client
                    .dispatch(request(object, 1, add).unwrap(), &mut VecDeque::new())
                    .unwrap();
            }
        }
        assert_eq!(
            client.retained_input_region_operations(),
            MAX_CLIENT_INPUT_REGION_OPERATIONS
        );

        client
            .insert(26, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        for values in [[0, 0, 0, 1], [0, 0, 1, 1]] {
            let mut add = wire::Builder::new();
            for value in values {
                add.i32(value);
            }
            client
                .dispatch(request(26, 1, add).unwrap(), &mut VecDeque::new())
                .unwrap();
        }
        assert!(matches!(
            client.objects.get(&26),
            Some(Object::Region(region)) if region.len() == 0
        ));

        let mut excess = wire::Builder::new();
        for value in [0, 0, 1, 1] {
            excess.i32(value);
        }
        client
            .dispatch(request(10, 1, excess).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            client.objects.get(&10),
            Some(Object::Region(region)) if region.len() == MAX_INPUT_REGION_OPERATIONS
        ));
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn input_region_quota_counts_synchronized_subsurface_caches() {
        let stem = format!(
            "td-wayland-cached-input-region-limit-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 8 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(3, server, runtime, test_keymap()).unwrap();

        for object in 10..26 {
            let mut region = InputRegion::new();
            for _ in 0..MAX_INPUT_REGION_OPERATIONS {
                assert!(region.add(0, 0, 1, 1));
            }
            client
                .insert(
                    object,
                    Object::Subsurface {
                        surface: None,
                        parent: None,
                        position: (0, 0),
                        pending_position: None,
                        synchronized: true,
                        cached: CachedSurfaceCommit {
                            committed: true,
                            pending_input_region: Some(Some(Arc::new(region))),
                            ..CachedSurfaceCommit::default()
                        },
                    },
                )
                .unwrap();
        }
        assert_eq!(
            client.retained_input_region_operations(),
            MAX_CLIENT_INPUT_REGION_OPERATIONS
        );

        client
            .insert(26, Object::Region(Arc::new(InputRegion::new())))
            .unwrap();
        let mut add = wire::Builder::new();
        for value in [0, 0, 1, 1] {
            add.i32(value);
        }
        client
            .dispatch(request(26, 1, add).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            client.objects.get(&26),
            Some(Object::Region(region)) if region.len() == 0
        ));

        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn cursor_role_accepts_commits_without_mapping_a_toplevel() {
        let stem = format!(
            "td-wayland-cursor-role-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [1, 2, 3, 0]).unwrap();
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            MAX_CURSOR_DIMENSION + 1,
            crate::scene::least_output_height(8),
            (MAX_CURSOR_DIMENSION + 1) * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let focused = SurfaceKey {
            client: 2,
            object: 9,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                focused,
                Surface::from_shm_pixels(32, 32, vec![1; 32 * 32 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let rect = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&focused)
            .unwrap()
            .rect;
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(2, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let subscription = runtime
            .lock()
            .unwrap()
            .subscribe_input_with_activity(
                2,
                Arc::clone(&client.keyboard_active),
                Arc::clone(&client.pointer_active),
            )
            .unwrap();
        let (_receiver, stop) = subscription.split();
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        client.insert(6, Object::Pointer { version: 7 }).unwrap();

        let mut set_cursor = wire::Builder::new();
        set_cursor.u32(44);
        set_cursor.u32(5);
        set_cursor.i32(1);
        set_cursor.i32(2);
        client
            .dispatch(request(6, 0, set_cursor).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState { role: None, .. }))
        ));
        client.objects.remove(&6);
        client.create_pointer(6, 7).unwrap();
        let first_enter = receive_messages(&mut peer, 2);
        let mut first = wire::Cursor::new(&first_enter.first().unwrap().payload);
        let serial = first.u32().unwrap();
        assert_eq!(first.u32().unwrap(), focused.object);
        client.create_pointer(10, 7).unwrap();
        let second_enter = receive_messages(&mut peer, 2);
        let mut second = wire::Cursor::new(&second_enter.first().unwrap().payload);
        assert_eq!(second.u32().unwrap(), serial);
        assert_eq!(second.u32().unwrap(), focused.object);
        assert_eq!(
            *client.pointer_authority.lock().unwrap(),
            Some(PointerEnterAuthority {
                serial,
                surface: focused.object,
                after_revision: 1,
            })
        );

        runtime
            .lock()
            .unwrap()
            .pointer_frame(2, 1_000, 1_000, &[], PointerScroll::default())
            .unwrap();
        let mut after_leave = wire::Builder::new();
        after_leave.u32(serial);
        after_leave.u32(5);
        after_leave.i32(1);
        after_leave.i32(2);
        client
            .dispatch(request(6, 0, after_leave).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState { role: None, .. }))
        ));
        let first_buffer = Buffer {
            serial: 2,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(4)),
            offset: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: SHM_XRGB8888,
        };
        client.insert(14, Object::Buffer(first_buffer)).unwrap();
        attach_surface(&mut client, 5, 14).unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let release = receive_messages(&mut peer, 1);
        assert_eq!((release[0].object, release[0].opcode), (14, 0));
        assert!(
            matches!(client.objects.get(&5), Some(Object::Surface(state))
            if state.role.is_none() && state.inactive_contents.is_some())
        );
        assert_eq!(client.mapped_total.host_bytes(), 4);
        assert_eq!(
            runtime.lock().unwrap().surface_size(SurfaceKey {
                client: 2,
                object: 5,
            }),
            None
        );
        assert_eq!(runtime.lock().unwrap().cursor_image(), None);
        runtime
            .lock()
            .unwrap()
            .pointer_frame(3, -1_000, -1_000, &[], PointerScroll::default())
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                4,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let mut set_cursor = wire::Builder::new();
        set_cursor.u32(serial);
        set_cursor.u32(5);
        set_cursor.i32(1);
        set_cursor.i32(2);
        client
            .dispatch(request(6, 0, set_cursor).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            client.objects.get(&5),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Cursor),
                ..
            }))
        ));
        assert_eq!(client.mapped_total.host_bytes(), 0);
        assert_eq!(
            runtime.lock().unwrap().cursor_image(),
            Some((1, 2, 1, 1)),
            "valid set_cursor adopts the pre-role pixels without another commit"
        );
        client
            .insert(
                12,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Xdg(9)),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        let mut stale = wire::Builder::new();
        stale.u32(serial.wrapping_sub(1));
        stale.u32(12);
        stale.i32(0);
        stale.i32(0);
        client
            .dispatch(request(6, 0, stale).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut conflict = wire::Builder::new();
        conflict.u32(serial);
        conflict.u32(12);
        conflict.i32(0);
        conflict.i32(0);
        assert!(client
            .dispatch(request(6, 0, conflict).unwrap(), &mut VecDeque::new())
            .is_err());
        assert_eq!(client.protocol_error_code, WL_POINTER_ERROR_ROLE);
        // A surface whose xdg_surface has been destroyed is refused too: what
        // a wl_surface takes once is the ROLE, and the object that carried it
        // going away does not hand the surface back.
        client
            .insert(
                13,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::XdgRetired),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        let mut retired = wire::Builder::new();
        retired.u32(serial);
        retired.u32(13);
        retired.i32(0);
        retired.i32(0);
        // Cleared first: the refusal above left the same code behind, and an
        // `Err` does not reset it, so the assertion would hold for any failure.
        client.protocol_error_code = 0;
        let error = client
            .dispatch(request(6, 0, retired).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(
            error.contains("already has an incompatible role"),
            "{error}"
        );
        assert_eq!(client.protocol_error_code, WL_POINTER_ERROR_ROLE);

        let buffer = Buffer {
            serial: 1,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(4)),
            offset: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: SHM_XRGB8888,
        };
        client.insert(7, Object::Buffer(buffer.clone())).unwrap();
        let state = SurfaceState {
            pending_buffer: Some(PendingBuffer::Buffer {
                object: 7,
                buffer,
                offset: (0, 0),
            }),
            role: Some(SurfaceRole::Cursor),
            ..SurfaceState::default()
        };
        client.objects.insert(5, Object::Surface(state.clone()));
        client.commit_surface(5, state).unwrap();
        let release = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                release.first().unwrap().object,
                release.first().unwrap().opcode
            ),
            (7, 0)
        );
        assert_eq!(
            runtime.lock().unwrap().surface_size(SurfaceKey {
                client: 2,
                object: 5,
            }),
            None
        );
        assert_eq!(client.mapped_total.host_bytes(), 0);
        // The hotspot reached the scene rather than being parsed and dropped,
        // and the pixels came with it. Both halves matter and arrive by
        // different routes — the hotspot with the request, the image with the
        // commit — so this is what says the two met.
        assert_eq!(
            runtime.lock().unwrap().cursor_image(),
            Some((1, 2, 1, 1)),
            "the set_cursor hotspot and the committed image reach the scene"
        );

        // This is valid ordinary content but exceeds the cursor dimension cap.
        let wide = MAX_CURSOR_DIMENSION + 1;
        let wide_path = pool_path.with_extension("wide");
        fs::write(&wide_path, vec![1; wide * 4]).unwrap();
        client
            .insert(16, Object::Surface(SurfaceState::default()))
            .unwrap();
        client
            .insert(
                17,
                Object::Buffer(Buffer {
                    serial: 3,
                    file: Arc::new(File::open(&wide_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(wide * 4)),
                    offset: 0,
                    width: wide,
                    height: 1,
                    stride: wide * 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        attach_surface(&mut client, 16, 17).unwrap();
        client
            .dispatch(
                request(16, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let release = receive_messages(&mut peer, 1);
        assert_eq!(
            (release[0].object, release[0].opcode),
            (17, WL_BUFFER_RELEASE)
        );
        assert_eq!(client.mapped_total.host_bytes(), wide * 4);
        let mut oversized = wire::Builder::new();
        oversized.u32(serial);
        oversized.u32(16);
        oversized.i32(0);
        oversized.i32(0);
        client
            .dispatch(request(6, 0, oversized).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(client.mapped_total.host_bytes(), 0);
        assert!(!client.mapped_charges.contains_key(&16));
        let oversized_key = SurfaceKey {
            client: 2,
            object: 16,
        };
        assert_eq!(runtime.lock().unwrap().surface_size(oversized_key), None);
        assert_eq!(runtime.lock().unwrap().cursor_image(), None);
        let error = runtime
            .lock()
            .unwrap()
            .restore_inactive_subsurface(
                oversized_key,
                Surface::from_shm_pixels(1, 1, vec![1; 4], SHM_XRGB8888).unwrap(),
                None,
            )
            .unwrap_err();
        assert!(error.contains("no inactive charge reservation"), "{error}");
        let mut restore = wire::Builder::new();
        restore.u32(serial);
        restore.u32(5);
        restore.i32(1);
        restore.i32(2);
        client
            .dispatch(request(6, 0, restore).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(runtime.lock().unwrap().cursor_image(), Some((1, 2, 1, 1)));
        fs::remove_file(wide_path).unwrap();

        // A null surface asks for NO cursor, and it drops the image the
        // client had already committed rather than leaving it standing.
        let mut hide = wire::Builder::new();
        hide.u32(serial);
        hide.u32(0);
        hide.i32(0);
        hide.i32(0);
        client
            .dispatch(request(6, 0, hide).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(runtime.lock().unwrap().cursor_image(), None);
        assert!(runtime.lock().unwrap().cursor_is_hidden());

        client.insert(8, Object::XdgWmBase).unwrap();
        let mut xdg = wire::Builder::new();
        xdg.u32(9);
        xdg.u32(5);
        assert!(client
            .dispatch(request(8, 2, xdg).unwrap(), &mut VecDeque::new())
            .unwrap_err()
            .contains("already has a role"));
        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(2);
        fs::remove_file(framebuffer_path).unwrap();
        fs::remove_file(pool_path).unwrap();
    }

    /// A cursor td refuses to hold pixels for must still have its buffer
    /// released. The client is entitled to reuse it, and one left waiting
    /// stops drawing altogether — a worse failure than the cursor it asked
    /// for not appearing. Its OFFSET is not refused with it: the pixels are
    /// td's to decline, where the offset is the client's account of where its
    /// contents now are, and a hotspot left behind would put the next frame
    /// — one td does accept — beside where the client asked for it.
    #[test]
    fn an_oversized_cursor_is_refused_with_its_buffer_still_released() {
        let stem = format!(
            "td-wayland-cursor-bound-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        let over = crate::scene::MAX_CURSOR_DIMENSION.saturating_add(1);
        // FOUR BYTES behind a buffer that declares 257 pixels. The bound is
        // applied before `copy_buffer`, so nothing reads this file; a bound
        // applied afterwards — which bounds what is RETAINED and not what is
        // SPENT — would try to read 1028 bytes from it and fail the commit.
        // That failure is what pins the check to the right side of the copy.
        fs::write(&pool_path, [1, 2, 3, 0]).unwrap();
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let focused = SurfaceKey {
            client: 2,
            object: 9,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                focused,
                Surface::from_shm_pixels(32, 32, vec![1; 32 * 32 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let rect = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&focused)
            .unwrap()
            .rect;
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(2, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let subscription = runtime
            .lock()
            .unwrap()
            .subscribe_input_with_activity(
                2,
                Arc::clone(&client.keyboard_active),
                Arc::clone(&client.pointer_active),
            )
            .unwrap();
        let (_receiver, stop) = subscription.split();
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        client.create_pointer(6, 7).unwrap();
        let enter = receive_messages(&mut peer, 2);
        let mut first = wire::Cursor::new(&enter.first().unwrap().payload);
        let serial = first.u32().unwrap();

        let mut set_cursor = wire::Builder::new();
        set_cursor.u32(serial);
        set_cursor.u32(5);
        set_cursor.i32(5);
        set_cursor.i32(9);
        client
            .dispatch(request(6, 0, set_cursor).unwrap(), &mut VecDeque::new())
            .unwrap();

        let buffer = Buffer {
            serial: 1,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(over.saturating_mul(4))),
            offset: 0,
            width: over,
            height: 1,
            stride: over.saturating_mul(4),
            format: SHM_XRGB8888,
        };
        client.insert(7, Object::Buffer(buffer.clone())).unwrap();
        let state = SurfaceState {
            pending_buffer: Some(PendingBuffer::Buffer {
                object: 7,
                buffer,
                offset: (3, 4),
            }),
            role: Some(SurfaceRole::Cursor),
            ..SurfaceState::default()
        };
        client.objects.insert(5, Object::Surface(state.clone()));
        // Not an error: the protocol permits the size, so refusing to DRAW it
        // is td's bound rather than the client's mistake.
        client.commit_surface(5, state).unwrap();
        let release = receive_messages(&mut peer, 1);
        assert_eq!(
            (
                release.first().unwrap().object,
                release.first().unwrap().opcode
            ),
            (7, 0)
        );
        assert_eq!(runtime.lock().unwrap().cursor_image(), None);
        assert!(!runtime.lock().unwrap().cursor_is_hidden());

        // The refused commit's offset took, which only a frame td ACCEPTS can
        // show: this one carries none of its own, so the hotspot it lands at
        // is the refused attach's and nothing else.
        let small = Buffer {
            serial: 2,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(4)),
            offset: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: SHM_XRGB8888,
        };
        client.insert(8, Object::Buffer(small.clone())).unwrap();
        let accepted = SurfaceState {
            pending_buffer: Some(PendingBuffer::Buffer {
                object: 8,
                buffer: small,
                offset: (0, 0),
            }),
            role: Some(SurfaceRole::Cursor),
            ..SurfaceState::default()
        };
        client.objects.insert(5, Object::Surface(accepted.clone()));
        client.commit_surface(5, accepted).unwrap();
        assert_eq!(
            runtime.lock().unwrap().cursor_image(),
            Some((2, 5, 1, 1)),
            "a refused cursor frame dropped the offset it arrived with"
        );

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(2);
        fs::remove_file(framebuffer_path).unwrap();
        fs::remove_file(pool_path).unwrap();
    }

    /// The serial guard, which eight release sites used to carry a copy of
    /// each and which `give_back_buffer` now holds once.
    ///
    /// Deleting it would make every one of those sites address whatever the
    /// id names NOW. A client may destroy a `wl_buffer` while td still holds
    /// the copy it took, and the id it frees is immediately reusable, so the
    /// wrong `wl_buffer` would be told its pixels are free while its real
    /// owner is never told.
    #[test]
    fn a_buffer_is_given_back_only_while_that_id_still_names_it() {
        let stem = format!(
            "td-wayland-give-back-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [1, 2, 3, 0]).unwrap();
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 80, 80, 80 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(11, server, runtime, test_keymap()).unwrap();

        let taken = Buffer {
            serial: 1,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(4)),
            offset: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: SHM_XRGB8888,
        };
        client.insert(7, Object::Buffer(taken.clone())).unwrap();

        // Still the buffer td took: told.
        client.give_back_buffer(7, taken.serial).unwrap();
        let sent = drain_messages(&mut peer);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (sent.first().unwrap().object, sent.first().unwrap().opcode),
            (7, WL_BUFFER_RELEASE)
        );

        // The id now names a DIFFERENT buffer, which is what a destroy plus a
        // reuse looks like from here. Telling it would address a stranger.
        let reused = Buffer {
            serial: 2,
            ..taken.clone()
        };
        client.objects.insert(7, Object::Buffer(reused));
        client.give_back_buffer(7, taken.serial).unwrap();
        assert!(drain_messages(&mut peer).is_empty());

        // The id names nothing at all.
        client.objects.remove(&7);
        client.give_back_buffer(7, taken.serial).unwrap();
        assert!(drain_messages(&mut peer).is_empty());

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The `committed` guard on the take in
    /// `build_cached_subsurface`. An uncommitted cache is left
    /// in its subsurface instead of taken and dropped, so a buffer inside
    /// one waits for whatever ends the hold, listed once in `DESIGN.md`'s
    /// subsurface section, rather than vanishing.
    ///
    /// This state cannot be reached over the wire — the one writer sets
    /// `committed` in the same block that installs the buffer, which is
    /// exactly the invariant at issue — so it is built directly.
    ///
    /// Restoring the shape this replaced, an unconditional take followed by
    /// `if !cached.committed { return }`, reds "the uncommitted cache lost
    /// the buffer it was holding". Dropping the condition instead of moving
    /// it reds `!applied`, because the cache is then applied rather than
    /// left. The message assertion catches neither in the order they fire:
    /// the take dropped the buffer in silence, and that silence was the
    /// defect. It is here to pin that this path owes no release either.
    #[test]
    fn an_uncommitted_cache_keeps_its_buffer_instead_of_being_taken_and_dropped() {
        let stem = format!(
            "td-wayland-uncommitted-cache-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [1, 2, 3, 0]).unwrap();
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 80, 80, 80 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(12, server, Arc::clone(&runtime), test_keymap()).unwrap();

        let buffer = Buffer {
            serial: 1,
            file: Arc::new(File::open(&pool_path).unwrap()),
            pool_charge: Arc::new(AtomicUsize::new(4)),
            offset: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: SHM_XRGB8888,
        };
        client.insert(7, Object::Buffer(buffer.clone())).unwrap();
        client
            .insert(
                5,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Subsurface(30)),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        client
            .insert(
                30,
                Object::Subsurface {
                    surface: Some(5),
                    parent: Some(4),
                    position: (0, 0),
                    pending_position: None,
                    synchronized: true,
                    cached: CachedSurfaceCommit {
                        committed: false,
                        pending_buffer: Some(PendingBuffer::Buffer {
                            object: 7,
                            buffer: buffer.clone(),
                            offset: (0, 0),
                        }),
                        ..CachedSurfaceCommit::default()
                    },
                },
            )
            .unwrap();

        let shared = Arc::clone(&runtime);
        let mut locked = shared.lock().unwrap();
        let applied = client
            .apply_cached_subsurface_with_runtime(5, &mut locked)
            .unwrap();
        drop(locked);
        assert!(!applied);

        assert!(
            matches!(
                client.objects.get(&30),
                Some(Object::Subsurface { cached, .. })
                    if matches!(
                        &cached.pending_buffer,
                        Some(PendingBuffer::Buffer { object: 7, buffer, .. })
                            if buffer.serial == 1
                    )
            ),
            "the uncommitted cache lost the buffer it was holding"
        );
        assert!(drain_messages(&mut peer).is_empty());

        fs::remove_file(pool_path).unwrap();
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// The two `i32`s an attach carries are the surface offset at the version
    /// td advertises — `wl_surface.offset` replaces them only from version 5 —
    /// and `wl_pointer.set_cursor` decrements the hotspot by them. Driven over
    /// the WIRE because the reading is the half that can go wrong: the
    /// arguments used to be parsed and dropped, and a pair read in the other
    /// order is a cursor offset diagonally from where the client put it.
    #[test]
    fn an_attach_offset_reaches_the_cursor_it_was_sent_for() {
        let stem = format!(
            "td-wayland-cursor-offset-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        fs::write(&pool_path, [7u8; 2 * 2 * 4]).unwrap();
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            80,
            crate::scene::least_output_height(8),
            80 * 4,
        )
        .unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let focused = SurfaceKey {
            client: 2,
            object: 9,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                focused,
                Surface::from_shm_pixels(32, 32, vec![1; 32 * 32 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let rect = runtime
            .lock()
            .unwrap()
            .layout_snapshot()
            .get(&focused)
            .unwrap()
            .rect;
        runtime
            .lock()
            .unwrap()
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = Client::new(2, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let subscription = runtime
            .lock()
            .unwrap()
            .subscribe_input_with_activity(
                2,
                Arc::clone(&client.keyboard_active),
                Arc::clone(&client.pointer_active),
            )
            .unwrap();
        let (_receiver, stop) = subscription.split();
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        client.create_pointer(6, 7).unwrap();
        let enter = receive_messages(&mut peer, 2);
        let serial = wire::Cursor::new(&enter.first().unwrap().payload)
            .u32()
            .unwrap();

        // Deliberately unequal, and unequal to each other's offsets: 5 - 2 and
        // 9 - 3 differ, so a pair read the other way round would be caught.
        let mut set_cursor = wire::Builder::new();
        set_cursor.u32(serial);
        set_cursor.u32(5);
        set_cursor.i32(5);
        set_cursor.i32(9);
        client
            .dispatch(request(6, 0, set_cursor).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .insert(
                7,
                Object::Buffer(Buffer {
                    serial: 1,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(16)),
                    offset: 0,
                    width: 2,
                    height: 2,
                    stride: 8,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();

        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(2);
        attach.i32(3);
        client
            .dispatch(request(5, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        // Double-buffered like the contents it rides with: the attach alone
        // moves nothing.
        assert_eq!(runtime.lock().unwrap().cursor_image(), None);

        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().cursor_image(),
            Some((3, 6, 2, 2)),
            "the attach offset did not reach the hotspot"
        );

        // A NULL attach carries an offset like any other, and it is the one
        // that reaches nothing on screen when it is applied: the surface has
        // no pixels until the next frame arrives, and the move is there when
        // it does.
        let mut unmap = wire::Builder::new();
        unmap.u32(0);
        unmap.i32(1);
        unmap.i32(2);
        client
            .dispatch(request(5, 1, unmap).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(runtime.lock().unwrap().cursor_image(), None);

        let mut again = wire::Builder::new();
        again.u32(7);
        again.i32(0);
        again.i32(0);
        client
            .dispatch(request(5, 1, again).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(5, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().cursor_image(),
            Some((2, 4, 2, 2)),
            "a null attach's offset was dropped"
        );

        stop.stop();
        runtime.lock().unwrap().unsubscribe_keyboard(2);
        fs::remove_file(framebuffer_path).unwrap();
        fs::remove_file(pool_path).unwrap();
    }

    /// A TILE ignores the offset, which is the answer rather than an omission:
    /// td places the window and the geometry names which part of the buffer
    /// fills that place, so shifting the contents on top would move a window
    /// inside its own tile and leave a gap at the edge it moved from.
    #[test]
    fn a_tiles_attach_offset_moves_neither_its_pixels_nor_its_crop() {
        let stem = format!(
            "td-wayland-tile-offset-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let pool_path = std::env::temp_dir().join(format!("{stem}.pool"));
        let pixels = [0x21u8, 0x43, 0x65, 0];
        fs::write(&pool_path, pixels).unwrap();
        let framebuffer = Framebuffer::test_file(
            &framebuffer_path,
            8,
            crate::scene::least_output_height(2),
            32,
        )
        .unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut client = Client::new(2, server, Arc::clone(&runtime), test_keymap()).unwrap();
        let mut configure = ConfigureTracker::new();
        configure.initial(44).unwrap();
        configure.acknowledge(44).unwrap();
        client
            .insert(
                5,
                Object::Surface(SurfaceState {
                    role: Some(SurfaceRole::Xdg(9)),
                    ..SurfaceState::default()
                }),
            )
            .unwrap();
        client
            .insert(
                9,
                Object::XdgSurface {
                    surface: 5,
                    wm_base: 50,
                    role_object: Some(RoleObject::Toplevel(10)),
                    assigned: Some(RoleKind::Toplevel),
                    configure: Arc::new(Mutex::new(configure)),
                    pending_geometry: None,
                },
            )
            .unwrap();
        client
            .insert(
                10,
                Object::XdgToplevel {
                    xdg_surface: 9,
                    decoration: None,
                },
            )
            .unwrap();
        client
            .insert(
                7,
                Object::Buffer(Buffer {
                    serial: 99,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();

        let mut commit = |x: i32, y: i32| {
            let mut attach = wire::Builder::new();
            attach.u32(7);
            attach.i32(x);
            attach.i32(y);
            client
                .dispatch(request(5, 1, attach).unwrap(), &mut VecDeque::new())
                .unwrap();
            client
                .dispatch(
                    request(5, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            fs::read(&framebuffer_path).unwrap()
        };
        let square = commit(0, 0);
        assert!(square.as_chunks::<4>().0.contains(&pixels));
        // The same pixels attached at an offset paint the same screen. Read off
        // the framebuffer rather than off the layout, because a tile's rect is
        // the layout's to choose either way — what an offset could have moved
        // is the ink inside it.
        assert_eq!(commit(7, 9), square);
        // Nor is it a crop: the surface still has no geometry of its own, which
        // is the other rectangle an offset could have been mistaken for.
        assert_eq!(
            runtime.lock().unwrap().window_geometry(SurfaceKey {
                client: 2,
                object: 5,
            }),
            None
        );

        fs::remove_file(framebuffer_path).unwrap();
        fs::remove_file(pool_path).unwrap();
    }

    /// `xdg_wm_base` at 12, a positioner at 30, and a second wl_surface (6)
    /// with its own xdg_surface (13) for the popup to be. The fixture's own
    /// xdg_surface 9 is the parent, and it already has a toplevel.
    fn popup_fixture(stem: &str) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf) {
        let (mut client, peer, runtime, framebuffer_path) = toplevel_fixture(stem);
        client.insert(12, Object::XdgWmBase).unwrap();
        client
            .insert(6, Object::Surface(SurfaceState::default()))
            .unwrap();
        // Through the WIRE rather than inserted, so the wl_surface's own role
        // is set the way a client sets it — a surface with no role skips the
        // whole XDG path at commit, and the popup would never be configured.
        let mut xdg_surface = wire::Builder::new();
        xdg_surface.u32(13);
        xdg_surface.u32(6);
        client
            .dispatch(request(12, 2, xdg_surface).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut create = wire::Builder::new();
        create.u32(30);
        client
            .dispatch(request(12, 1, create).unwrap(), &mut VecDeque::new())
            .unwrap();
        (client, peer, runtime, framebuffer_path)
    }

    /// The two rules a positioner is INCOMPLETE without, plus an anchor and a
    /// gravity: a menu anchored to the bottom-left of a 4x6 item and dropping
    /// down-right from it.
    fn menu_rules(client: &mut Client) {
        let mut size = wire::Builder::new();
        size.i32(40);
        size.i32(20);
        client
            .dispatch(request(30, 1, size).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut anchor_rect = wire::Builder::new();
        for value in [10, 20, 4, 6] {
            anchor_rect.i32(value);
        }
        client
            .dispatch(request(30, 2, anchor_rect).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut anchor = wire::Builder::new();
        anchor.u32(6);
        client
            .dispatch(request(30, 3, anchor).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut gravity = wire::Builder::new();
        gravity.u32(8);
        client
            .dispatch(request(30, 4, gravity).unwrap(), &mut VecDeque::new())
            .unwrap();
    }

    /// `get_popup(id, parent, positioner)` on the xdg_surface at 13.
    fn get_popup(client: &mut Client, id: u32, parent: u32, positioner: u32) -> Result<(), String> {
        let mut request_body = wire::Builder::new();
        request_body.u32(id);
        request_body.u32(parent);
        request_body.u32(positioner);
        client.dispatch(request(13, 2, request_body).unwrap(), &mut VecDeque::new())
    }

    /// A client opening a menu is no longer disconnected: the positioner's
    /// rules place it, and the placement is what the client is told in
    /// `xdg_popup.configure` before the `xdg_surface.configure` that makes the
    /// pair one configuration.
    #[test]
    fn a_popup_is_placed_by_its_positioner_and_told_where() {
        let (mut client, mut peer, _runtime, framebuffer_path) = popup_fixture("popup-place");
        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();

        // Double-buffered like every other xdg role: the request creates the
        // object and the wl_surface's own commit is what configures it.
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let messages = receive_messages(&mut peer, 2);
        let placed = messages.first().unwrap();
        assert_eq!((placed.object, placed.opcode), (14, XDG_POPUP_CONFIGURE));
        let mut payload = wire::Cursor::new(&placed.payload);
        // Anchored bottom-left of (10, 20, 4x6) is (10, 26); a bottom-right
        // gravity hangs the surface off that point by nothing.
        assert_eq!(payload.i32().unwrap(), 10);
        assert_eq!(payload.i32().unwrap(), 26);
        assert_eq!(payload.i32().unwrap(), 40);
        assert_eq!(payload.i32().unwrap(), 20);
        payload.finish().unwrap();
        // The xdg_surface serial comes SECOND: it is what makes the placement
        // above one atomic configuration rather than a size on its own.
        let serial = messages.get(1).unwrap();
        assert_eq!((serial.object, serial.opcode), (13, 0));

        // The positioner may be destroyed straight after, because the rules
        // were COPIED: the popup keeps where it was put.
        client
            .dispatch(
                request(30, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&14),
            Some(Object::XdgPopup {
                rect,
                parent: Some(5),
                ..
            })
                if *rect == Some(PositionerRect { x: 10, y: 26, width: 40, height: 20 })
        ));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The numeric xdg-shell adjustment bits reach the initial popup
    /// configure, including the SIZE produced by resize. This crosses the
    /// object copy, parent-key lookup, scene constraint and wire encoder that
    /// unit placement tests cannot cover.
    #[test]
    fn popup_wire_adjustments_use_the_mapped_parents_current_output() {
        let (mut client, mut peer, runtime, framebuffer_path) =
            popup_fixture("popup-constraint-wire");
        runtime
            .lock()
            .unwrap()
            .commit(
                POPUP_PARENT_KEY,
                Surface::from_shm_pixels(10, 10, vec![0; 400], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let initial_constraint = runtime
            .lock()
            .unwrap()
            .popup_constraint(POPUP_PARENT_KEY)
            .unwrap();

        let mut size = wire::Builder::new();
        size.i32(initial_constraint.width.saturating_add(20));
        size.i32(initial_constraint.height.saturating_add(20));
        client
            .dispatch(request(30, 1, size).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut anchor_rect = wire::Builder::new();
        anchor_rect.i32(
            initial_constraint
                .x
                .saturating_add(initial_constraint.width),
        );
        anchor_rect.i32(
            initial_constraint
                .y
                .saturating_add(initial_constraint.height),
        );
        anchor_rect.i32(0);
        anchor_rect.i32(0);
        client
            .dispatch(request(30, 2, anchor_rect).unwrap(), &mut VecDeque::new())
            .unwrap();
        for (opcode, value) in [(3, 8), (4, 8), (5, 1 | 2 | 16 | 32)] {
            let mut body = wire::Builder::new();
            body.u32(value);
            client
                .dispatch(request(30, opcode, body).unwrap(), &mut VecDeque::new())
                .unwrap();
        }
        get_popup(&mut client, 14, 9, 30).unwrap();

        // Reflow the parent AFTER the rules have been copied. The second
        // window opens on the right, then moves left, putting this popup's
        // parent on the right. A get_popup-time solution would retain the old
        // origin and fail the configure checks below.
        let second = SurfaceKey {
            client: 88,
            object: 77,
        };
        runtime
            .lock()
            .unwrap()
            .commit(
                second,
                Surface::from_shm_pixels(10, 10, vec![0; 400], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .command(crate::layout::Command::Move(crate::layout::Direction::Left))
            .unwrap();
        let constraint = runtime
            .lock()
            .unwrap()
            .popup_constraint(POPUP_PARENT_KEY)
            .unwrap();
        assert_ne!(constraint.x, initial_constraint.x);
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        let messages = receive_messages(&mut peer, 2);
        let mut payload = wire::Cursor::new(&messages.first().unwrap().payload);
        assert_eq!(payload.i32().unwrap(), constraint.x);
        assert_eq!(payload.i32().unwrap(), constraint.y);
        assert_eq!(payload.i32().unwrap(), constraint.width);
        assert_eq!(payload.i32().unwrap(), constraint.height);
        payload.finish().unwrap();
        assert_eq!(
            (
                messages.get(1).unwrap().object,
                messages.get(1).unwrap().opcode
            ),
            (13, 0)
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// One popup, MAPPED: a real parent window, a menu placed by `menu_rules`,
    /// its configure acknowledged, and a one-pixel buffer committed. Both
    /// paths are the caller's to remove.
    fn mapped_popup(stem: &str) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf, PathBuf) {
        let pool_name = format!(
            "td-wayland-{stem}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let pool_path = std::env::temp_dir().join(format!("{pool_name}.pool"));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();
        let (mut client, mut peer, runtime, framebuffer_path) = popup_fixture(stem);
        // The parent has to be a real window for the layout to hold anything.
        adopt_role(&mut client);
        commit(&mut client).unwrap();

        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        // Four: the PARENT's own initial configure pair from its commit above,
        // then the popup's. The popup's xdg_surface serial is the last of them.
        let configured = receive_messages(&mut peer, 4);
        let serial = wire::Cursor::new(&configured.get(3).unwrap().payload)
            .u32()
            .unwrap();
        let mut ack = wire::Builder::new();
        ack.u32(serial);
        client
            .dispatch(request(13, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();

        client
            .insert(
                7,
                Object::Buffer(Buffer {
                    serial: 1,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        (client, peer, runtime, framebuffer_path, pool_path)
    }

    /// The parent window's surface, and the popup's.
    const POPUP_PARENT_KEY: SurfaceKey = SurfaceKey {
        client: 88,
        object: 5,
    };
    const POPUP_KEY: SurfaceKey = SurfaceKey {
        client: 88,
        object: 6,
    };

    /// The xdg roads: a destroyed xdg_popup retires its surface, and a
    /// destroyed toplevel retires its own and, through the take-down's
    /// cascade, its menu's.
    #[test]
    fn xdg_role_destruction_and_cascades_retire_surface_generations() {
        let generation =
            |runtime: &Arc<Mutex<Runtime>>, key| runtime.lock().unwrap().surface_generation(key);
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("retire-popup");
        let menu = generation(&runtime, POPUP_KEY);
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_ne!(generation(&runtime, POPUP_KEY), menu);
        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);

        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("retire-toplevel");
        let (window, menu) = (
            generation(&runtime, POPUP_PARENT_KEY),
            generation(&runtime, POPUP_KEY),
        );
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_ne!(generation(&runtime, POPUP_PARENT_KEY), window);
        assert_ne!(generation(&runtime, POPUP_KEY), menu, "the cascade");
        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A popup's buffer floats over its parent rather than joining the
    /// arrangement. A menu that entered the layout would take half the screen
    /// off the window it belongs to.
    #[test]
    fn a_popups_buffer_floats_over_its_parent_rather_than_tiling() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) = mapped_popup("popup-float");
        let parent_key = POPUP_PARENT_KEY;
        let popup_key = POPUP_KEY;
        let snapshot = runtime.lock().unwrap().layout_snapshot();
        assert!(
            !snapshot.contains_key(&popup_key),
            "a popup joined the layout"
        );
        assert_eq!(
            runtime.lock().unwrap().popup_placement(popup_key),
            Some(PopupPlacement {
                parent: parent_key,
                x: 10,
                y: 26,
                width: 40,
                height: 20,
            })
        );

        // Destroying the popup takes it off the screen and hands the
        // xdg_surface back, which may be given another role.
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(runtime.lock().unwrap().popup_placement(popup_key), None);
        assert!(matches!(
            client.objects.get(&13),
            Some(Object::XdgSurface {
                role_object: None,
                ..
            })
        ));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// Destroying a popup gives back its BYTES and its CONFIGURE. Neither is
    /// visible on screen, and both are the kind of thing a menu-heavy
    /// application hits within a minute: the bytes because a client that opens
    /// and dismisses menus is disconnected for buffers td is not holding, and
    /// the tracker because one left initialised says the first configure has
    /// already been sent — so the next role on that xdg_surface never gets
    /// one, and a client waiting on it hangs with no window.
    #[test]
    fn a_destroyed_popup_gives_back_its_charge_and_its_configure() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-bytes");
        assert_eq!(
            client
                .mapped_charges
                .get(&6)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(4)
        );
        let held = client.mapped_total;
        assert_eq!(held.held(), 1);
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(client.mapped_charges.get(&6), None);
        assert_eq!(
            client.mapped_total,
            held.saturating_sub(BufferCharge::shm(4))
        );
        assert_eq!(client.mapped_total.held(), 0);
        let Some(Object::XdgSurface { configure, .. }) = client.objects.get(&13) else {
            panic!("the xdg_surface went with its role object");
        };
        let tracker = configure.lock().unwrap();
        assert!(!tracker.initial_sent());
        assert!(!tracker.can_attach());

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A NULL attach takes a popup down the other way — the client keeping the
    /// role object and dropping the pixels — and owes the same two things back
    /// as the destroy above, plus the placement.
    #[test]
    fn a_null_attach_takes_a_popup_down_and_unconfigures_it() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-detach");
        let held = client.mapped_total;
        assert_eq!(held.held(), 1);
        let mut attach = wire::Builder::new();
        attach.u32(0);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(runtime.lock().unwrap().popup_placement(POPUP_KEY), None);
        assert_eq!(client.mapped_charges.get(&6), None);
        assert_eq!(
            client.mapped_total,
            held.saturating_sub(BufferCharge::shm(4))
        );
        assert_eq!(client.mapped_total.held(), 0);
        let Some(Object::XdgSurface { configure, .. }) = client.objects.get(&13) else {
            panic!("the xdg_surface went with its buffer");
        };
        assert!(!configure.lock().unwrap().can_attach());

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A popup's window geometry reaches the scene. A menu's is what a toolkit
    /// draws its shadow OUTSIDE, so one dropped on the way would anchor the
    /// shadow's corner where the client asked the menu to be and clip the menu
    /// away at the far edge.
    #[test]
    fn a_popups_window_geometry_reaches_the_scene() {
        let (mut client, _peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-geometry");
        // No buffer behind this one: the commit arm that carries a popup's
        // state when nothing was attached.
        let mut geometry = wire::Builder::new();
        for value in [4, 4, 10, 10] {
            geometry.i32(value);
        }
        client
            .dispatch(request(13, 3, geometry).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().window_geometry(POPUP_KEY),
            Some(WindowGeometry {
                x: 4,
                y: 4,
                width: 10,
                height: 10,
            })
        );

        // And again on a commit that DOES attach, which is the ordinary shape:
        // a toolkit sends the geometry with the frame it belongs to.
        let mut geometry = wire::Builder::new();
        for value in [6, 6, 8, 8] {
            geometry.i32(value);
        }
        client
            .dispatch(request(13, 3, geometry).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().window_geometry(POPUP_KEY),
            Some(WindowGeometry {
                x: 6,
                y: 6,
                width: 8,
                height: 8,
            })
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// An incomplete positioner is `invalid_positioner` rather than a guess: a
    /// popup placed by rules the client never finished would appear somewhere
    /// it never asked for.
    #[test]
    fn an_incomplete_positioner_is_refused_at_get_popup() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-incomplete");
        let mut size = wire::Builder::new();
        size.i32(40);
        size.i32(20);
        client
            .dispatch(request(30, 1, size).unwrap(), &mut VecDeque::new())
            .unwrap();

        let error = get_popup(&mut client, 14, 9, 30).unwrap_err();
        assert!(error.contains("incomplete"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_WM_BASE_ERROR_INVALID_POSITIONER
        );
        // Raised on the `xdg_wm_base`, which is whose error code this is. On
        // the xdg_surface the request arrived at, 5 is `invalid_size`.
        assert_eq!(client.protocol_error_object, Some(12));
        // Nothing was created for a popup that was refused.
        assert!(!client.objects.contains_key(&14));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The parent must be an xdg_surface of this client that has a role object.
    /// A null parent is legal only so another protocol can supply one, and td
    /// implements no such protocol — so a popup that arrived that way could
    /// never be placed at all.
    #[test]
    fn a_popup_parent_that_could_never_be_mapped_is_refused() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-parent");
        menu_rules(&mut client);

        let error = get_popup(&mut client, 14, 0, 30).unwrap_err();
        assert!(error.contains("no xdg_surface"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT
        );
        // The shell object's code, so the shell object's error: 3 on the
        // xdg_surface would decode as `unconfigured_buffer`.
        assert_eq!(client.protocol_error_object, Some(12));

        // An xdg_surface with no role object of its own cannot have been
        // mapped, so it cannot be a parent either. Object 13 is the popup's own
        // xdg_surface, which has none.
        let error = get_popup(&mut client, 15, 13, 30).unwrap_err();
        assert!(error.contains("unconstructed"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT
        );
        assert_eq!(client.protocol_error_object, Some(12));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A ROLE is permanent where a role OBJECT is not. A client may destroy an
    /// xdg_toplevel and build another — reusing the window it already measured
    /// — but the surface that carried a menu may not come back as a window and
    /// be tiled, nor a window's as a menu.
    #[test]
    fn a_surfaces_role_outlives_the_role_object_that_carried_it() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-role");
        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        // The xdg_surface is roleless again — and still a popup's.
        let mut toplevel = wire::Builder::new();
        toplevel.u32(15);
        let error = client
            .dispatch(request(13, 1, toplevel).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("xdg_popup"), "{error}");
        assert_eq!(client.protocol_error_code, XDG_WM_BASE_ERROR_ROLE);
        assert_eq!(client.protocol_error_object, Some(12));
        assert!(!client.objects.contains_key(&15));

        // A second popup on it IS allowed: the role is the same one.
        get_popup(&mut client, 16, 9, 30).unwrap();

        // Again from a surface made by a DIFFERENT shell object, because the
        // refusal has to name the one this surface came from rather than
        // whichever id the fixture happens to use everywhere.
        client.insert(51, Object::XdgWmBase).unwrap();
        client
            .insert(24, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut second = wire::Builder::new();
        second.u32(25);
        second.u32(24);
        client
            .dispatch(request(51, 2, second).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut popup = wire::Builder::new();
        popup.u32(26);
        popup.u32(9);
        popup.u32(30);
        client
            .dispatch(request(25, 2, popup).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(26, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let mut toplevel = wire::Builder::new();
        toplevel.u32(27);
        let error = client
            .dispatch(request(25, 1, toplevel).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("xdg_popup"), "{error}");
        assert_eq!(client.protocol_error_code, XDG_WM_BASE_ERROR_ROLE);
        assert_eq!(client.protocol_error_object, Some(51));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// And the same rule the other way round, which is the direction that
    /// would put a former menu into the layout.
    #[test]
    fn a_windows_surface_may_not_come_back_as_a_menu() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-role-back");
        // Object 10 is the toplevel on xdg_surface 9; destroying it leaves the
        // xdg_surface roleless, as a client reusing a window does.
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        menu_rules(&mut client);
        let mut popup = wire::Builder::new();
        popup.u32(14);
        popup.u32(13);
        popup.u32(30);
        let error = client
            .dispatch(request(9, 2, popup).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("xdg_toplevel"), "{error}");
        assert_eq!(client.protocol_error_code, XDG_WM_BASE_ERROR_ROLE);
        // xdg_surface 9's own shell object, which is NOT the one the popup
        // surfaces were made by: the id is the surface's rather than a
        // constant every error happens to agree with.
        assert_eq!(client.protocol_error_object, Some(50));
        assert!(!client.objects.contains_key(&14));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The toplevel half of role permanence, driven through `get_toplevel`
    /// over the wire rather than from a fixture that hand-writes the record.
    /// Every other test starts from an xdg_surface whose `assigned` was
    /// inserted by the fixture, so the write in `get_toplevel` itself was
    /// pinned by nothing and a mutation of it survived the suite.
    #[test]
    fn a_toplevel_records_the_role_its_surface_may_come_back_as() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-role-wire");
        client
            .insert(20, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut xdg_surface = wire::Builder::new();
        xdg_surface.u32(21);
        xdg_surface.u32(20);
        client
            .dispatch(request(12, 2, xdg_surface).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut toplevel = wire::Builder::new();
        toplevel.u32(22);
        client
            .dispatch(request(21, 1, toplevel).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(22, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // Roleless again, and still a window's.
        menu_rules(&mut client);
        let mut popup = wire::Builder::new();
        popup.u32(23);
        popup.u32(13);
        popup.u32(30);
        let error = client
            .dispatch(request(21, 2, popup).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("xdg_toplevel"), "{error}");
        assert_eq!(client.protocol_error_code, XDG_WM_BASE_ERROR_ROLE);
        assert_eq!(client.protocol_error_object, Some(12));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A role request on an xdg_surface that still HOLDS one is
    /// `already_constructed`, the xdg_surface's own error — this being the
    /// case a buggy toolkit actually reaches, where the permanent-role rule
    /// above is about a surface whose role object has gone.
    #[test]
    fn a_second_role_object_on_one_xdg_surface_is_already_constructed() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-second-role");
        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();

        let mut toplevel = wire::Builder::new();
        toplevel.u32(15);
        let error = client
            .dispatch(request(13, 1, toplevel).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("already has an xdg_popup"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_SURFACE_ERROR_ALREADY_CONSTRUCTED
        );
        // The xdg_surface's OWN error, so raised on the xdg_surface: no object
        // override, which is what `None` here means.
        assert_eq!(client.protocol_error_object, None);
        assert!(!client.objects.contains_key(&15));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// Destroy the window a menu hangs off, in the order the protocol asks
    /// for: the role object, then the xdg_surface, then the wl_surface.
    fn destroy_the_parent_window(client: &mut Client) {
        for object in [10u32, 9, 5] {
            client
                .dispatch(
                    request(object, 0, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        }
    }

    /// A menu whose window is destroyed does not follow the id that window's
    /// surface leaves behind. An id is not an identity: Wayland recycles them
    /// and td retires them with `wl_display.delete_id` precisely so a client
    /// may, so an edge left holding the NUMBER comes to name whatever takes it
    /// next — a menu drawn on, and taking the clicks of, a window that never
    /// opened it.
    #[test]
    fn a_menu_whose_window_is_destroyed_does_not_follow_a_reissued_id() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-reissued");
        assert!(runtime.lock().unwrap().popup_placement(POPUP_KEY).is_some());

        // A SECOND window with a menu of its own, which the destroy below must
        // leave alone: the sweep is about one surface, and one that cleared
        // every edge would shut every menu in the client when any window
        // closed.
        client
            .insert(70, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut other = wire::Builder::new();
        other.u32(71);
        other.u32(70);
        client
            .dispatch(request(12, 2, other).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut other_toplevel = wire::Builder::new();
        other_toplevel.u32(72);
        client
            .dispatch(
                request(71, 1, other_toplevel).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .insert(73, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut other_xdg = wire::Builder::new();
        other_xdg.u32(74);
        other_xdg.u32(73);
        client
            .dispatch(request(12, 2, other_xdg).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut other_popup = wire::Builder::new();
        other_popup.u32(75);
        other_popup.u32(71);
        other_popup.u32(30);
        client
            .dispatch(request(74, 2, other_popup).unwrap(), &mut VecDeque::new())
            .unwrap();

        destroy_the_parent_window(&mut client);
        assert!(matches!(
            client.objects.get(&14),
            Some(Object::XdgPopup { parent: None, .. })
        ));
        assert!(matches!(
            client.objects.get(&75),
            Some(Object::XdgPopup {
                parent: Some(70),
                ..
            })
        ));
        // The scene dropped it when its parent surface went.
        assert_eq!(runtime.lock().unwrap().popup_placement(POPUP_KEY), None);

        // The id is back in the client's pool, and something else takes it.
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut reissued = wire::Builder::new();
        reissued.u32(60);
        reissued.u32(5);
        client
            .dispatch(request(12, 2, reissued).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut toplevel = wire::Builder::new();
        toplevel.u32(61);
        client
            .dispatch(request(60, 1, toplevel).unwrap(), &mut VecDeque::new())
            .unwrap();

        // The menu tries to come back, which is what a repaint is. It lands
        // NOWHERE rather than on the window that now holds id 5 — and it no
        // longer even gets as far as a buffer: its parent edge is broken, so
        // the initial commit is answered with a dismissal.
        drain_messages(&mut peer);
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let seen: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|message| (message.object, message.opcode))
            .collect();
        assert!(
            seen.contains(&(14, XDG_POPUP_POPUP_DONE)),
            "the reissue left the menu waiting rather than dismissed: {seen:?}"
        );
        assert!(
            !seen.contains(&(13, XDG_SURFACE_CONFIGURE)),
            "a menu with no parent was invited to attach: {seen:?}"
        );
        assert_eq!(runtime.lock().unwrap().popup_placement(POPUP_KEY), None);
        // NOWHERE means the layout too, and this is the half that assertion
        // cannot see: a surface that joined the arrangement is absent from the
        // popup map exactly as an unplaced one is, so a menu tiled as a window
        // would pass the line above.
        let snapshot = runtime.lock().unwrap().layout_snapshot();
        assert!(
            !snapshot.contains_key(&POPUP_KEY),
            "an orphaned menu joined the layout"
        );
        assert_eq!(client.mapped_charges.get(&6), None);

        // Again, because once is not the interesting case: a client that has
        // not noticed its window is gone repaints on a timer, and a menu that
        // could only be turned away once would come back on the second.
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            drain_messages(&mut peer)
                .iter()
                .any(|message| (message.object, message.opcode) == (14, XDG_POPUP_POPUP_DONE)),
            "the second attempt was not turned away"
        );
        assert_eq!(runtime.lock().unwrap().popup_placement(POPUP_KEY), None);

        // A geometry set while orphaned is not SPENT by these commits. They
        // happen and apply nothing, and `get_popup` carries a pending geometry
        // across a rebuilt role object — so spending it would leave a menu
        // rebuilt on this xdg_surface without the size its client last set,
        // with nothing having reported the loss.
        let mut measured = wire::Builder::new();
        for value in [1, 1, 4, 4] {
            measured.i32(value);
        }
        client
            .dispatch(request(13, 3, measured).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            matches!(
                client.objects.get(&13),
                Some(Object::XdgSurface {
                    pending_geometry: Some(_),
                    ..
                })
            ),
            "an orphan's commit spent a geometry it could not apply"
        );
        // A bufferless commit does not reach the tile path either: an orphan
        // is a POPUP with nowhere to go, not a surface that has stopped being
        // one, so its geometry is not stored as a window's would be.
        assert_eq!(runtime.lock().unwrap().window_geometry(POPUP_KEY), None);

        // And the menu cannot force its way back by attaching anyway: the
        // CASCADE's dismissal reset a tracker that had a configure in it, so
        // the buffer meets `unconfigured_buffer` instead of being placed on
        // the window that inherited id 5. Last, because it is the assertion
        // that would end the connection for real.
        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_err(),
            "xdg_surface 13 attached a buffer before its initial configure"
        );
        assert_eq!(runtime.lock().unwrap().popup_placement(POPUP_KEY), None);

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The edge breaks with the SURFACE, not with the role objects above it.
    /// While the wl_surface lives its id still means what it meant, and a
    /// client may destroy an xdg_toplevel and build another on the same
    /// xdg_surface — so breaking the edge any earlier would orphan a menu
    /// whose window is about to come back.
    ///
    /// It also breaks EVERY edge naming that surface: two popups on one parent
    /// is ordinary — a menu and a tooltip — and one that stopped at the first
    /// would leave the other holding a number the client is free to reuse.
    #[test]
    fn a_menus_edge_breaks_with_its_parents_surface_and_no_sooner() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-edge-timing");

        // A second popup on the SAME parent surface.
        client
            .insert(80, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut second = wire::Builder::new();
        second.u32(81);
        second.u32(80);
        client
            .dispatch(request(12, 2, second).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut tooltip = wire::Builder::new();
        tooltip.u32(82);
        tooltip.u32(9);
        tooltip.u32(30);
        client
            .dispatch(request(81, 2, tooltip).unwrap(), &mut VecDeque::new())
            .unwrap();

        for above in [10u32, 9] {
            client
                .dispatch(
                    request(above, 0, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            assert!(
                matches!(
                    client.objects.get(&14),
                    Some(Object::XdgPopup {
                        parent: Some(5),
                        ..
                    })
                ),
                "the edge broke at object {above} rather than at the surface"
            );
        }

        client
            .dispatch(
                request(5, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        for popup in [14u32, 82] {
            assert!(
                matches!(
                    client.objects.get(&popup),
                    Some(Object::XdgPopup { parent: None, .. })
                ),
                "xdg_popup {popup} kept an edge to a destroyed surface"
            );
        }

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A cycle cannot be BUILT through the protocol, which is the claim
    /// DESIGN.md §3 argues and nothing at this level had checked — the scene's
    /// own cycle test hands the renderer one directly, which says the bound
    /// holds rather than that the server refuses to produce one.
    ///
    /// This is the shape that gets closest, and it turns on the sixth leg: a
    /// surface's placement leaves the scene when its popup role object is
    /// destroyed. Placements are keyed per surface and written only by that
    /// surface's own commit, so a placement that outlived its popup would sit
    /// there while a NEW popup on the other surface pointed back — two live
    /// edges, each made under all five object rules, closing a loop.
    #[test]
    fn a_recreated_popup_role_object_cannot_close_a_cycle() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-cycle");
        let submenu_key = SurfaceKey {
            client: 88,
            object: 20,
        };

        // A submenu hanging off the menu: surface 20, its xdg_surface, and a
        // popup parented on the menu's xdg_surface. Mapped, so the scene holds
        // an edge 20 -> 6.
        client
            .insert(20, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(21);
        shell.u32(20);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(22);
        hanging.u32(13);
        hanging.u32(30);
        client
            .dispatch(request(21, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();
        map_popup_surface(&mut client, &mut peer, 20, 21, 27, &pool_path);
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .popup_placement(submenu_key)
                .map(|placement| placement.parent),
            Some(POPUP_KEY),
            "the submenu is not hanging off the menu"
        );

        // The submenu's popup object goes. Its PLACEMENT must go with it —
        // this is the leg.
        client
            .dispatch(
                request(22, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            runtime.lock().unwrap().popup_placement(submenu_key),
            None,
            "a destroyed popup left its placement in the scene"
        );

        // Surface 20 takes a popup role object again, parented on the WINDOW
        // this time, and is left uncommitted: what it is for is to be a legal
        // parent below, since a parent with no role object is refused.
        let mut rebuilt = wire::Builder::new();
        rebuilt.u32(23);
        rebuilt.u32(9);
        rebuilt.u32(30);
        client
            .dispatch(request(21, 2, rebuilt).unwrap(), &mut VecDeque::new())
            .unwrap();

        // Now the menu's own popup goes — allowed, since the only popup that
        // named its surface was the one destroyed above — and the menu takes a
        // new one pointing the other way, at the submenu's surface.
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let mut reversed = wire::Builder::new();
        reversed.u32(24);
        reversed.u32(21);
        reversed.u32(30);
        client
            .dispatch(request(13, 2, reversed).unwrap(), &mut VecDeque::new())
            .unwrap();
        map_popup_surface(&mut client, &mut peer, 6, 13, 28, &pool_path);

        // The edge really did reverse — so the refusal is not what stopped
        // this — and the other one is gone, so there is no loop.
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .popup_placement(POPUP_KEY)
                .map(|placement| placement.parent),
            Some(submenu_key),
            "the menu did not re-point at the submenu's surface"
        );
        assert_eq!(
            runtime.lock().unwrap().popup_placement(submenu_key),
            None,
            "both edges are live at once, which is a cycle"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The fixture's menu given a submenu and a sub-submenu, each mapped with
    /// a buffer of its own. THREE levels below the window, because a cascade
    /// that walked only one would still take a two-level tree down whole and
    /// so could not be told from one that walks them all.
    fn menu_tree(client: &mut Client, peer: &mut UnixStream, pool_path: &PathBuf) {
        for (surface, xdg_surface, popup, parent, buffer) in
            [(20u32, 21u32, 22u32, 13u32, 27u32), (40, 41, 42, 21, 47)]
        {
            client
                .insert(surface, Object::Surface(SurfaceState::default()))
                .unwrap();
            let mut shell = wire::Builder::new();
            shell.u32(xdg_surface);
            shell.u32(surface);
            client
                .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
                .unwrap();
            let mut hanging = wire::Builder::new();
            hanging.u32(popup);
            hanging.u32(parent);
            hanging.u32(30);
            client
                .dispatch(
                    request(xdg_surface, 2, hanging).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
            map_popup_surface(client, peer, surface, xdg_surface, buffer, pool_path);
        }
        assert_eq!(
            client.mapped_charges.keys().copied().collect::<Vec<u32>>(),
            vec![6, 20, 40],
            "the menu tree is not charged the way this test needs it"
        );
    }

    /// A menu's pixels are charged to the client that sent them, and a window
    /// going down takes its whole menu tree with it. The scene discards those
    /// pixels; this ledger has to hear about it, or a client that opens and
    /// closes menus is charged for every one it ever opened and is eventually
    /// disconnected for buffers td threw away.
    ///
    /// The refund follows the CASCADE rather than a walk of this ledger's own.
    /// What went down is whatever the scene's walk reached, and a walk made
    /// here afterwards would read the edges that walk has already removed.
    #[test]
    fn a_window_hiding_refunds_the_menus_that_went_with_it() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-refund-hide");
        menu_tree(&mut client, &mut peer, &pool_path);

        // A bufferless surface still takes this path, and what is under test
        // is the menus the window drags down rather than its own pixels.
        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(5, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit(&mut client).unwrap();
        assert!(
            client.mapped_charges.is_empty(),
            "a menu that went down with its window is still charged: {:?}",
            client.mapped_charges
        );
        assert_eq!(client.mapped_total.host_bytes(), 0);

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The same refund down the other take-down path. A menu closing takes its
    /// own submenus rather than a window taking everything, and the two reach
    /// the scene by different calls — so a refund on one of them is not a
    /// refund on the other.
    #[test]
    fn a_menu_closing_refunds_the_submenus_that_went_with_it() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-refund-close");
        menu_tree(&mut client, &mut peer, &pool_path);

        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            client.mapped_charges.is_empty(),
            "a submenu that went down with its menu is still charged: {:?}",
            client.mapped_charges
        );
        assert_eq!(client.mapped_total.host_bytes(), 0);

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The third take-down path, which looked unreachable and is not. A menu
    /// does not have to be CREATED after its window's role object goes — it
    /// only has to be painted again. Its popup object and its xdg_surface
    /// outlive the toplevel, so the client can map it back and the placement
    /// goes into the scene naming a parent that is no longer a window. The
    /// destroy then reaches `remove_surface` with a live tree under it.
    ///
    /// Mapping it BACK, not attaching to it: the take-down dismissed the menu
    /// and a dismissal unmaps, so the repaint owes the initial commit again.
    /// That is a longer road to the same refund, and it is the whole of what
    /// changed here — the reachability this test was written for did not.
    ///
    /// `get_popup` refusing a parent with no role object is what made this
    /// look impossible, and all it rules out is a NEW menu.
    #[test]
    fn a_menu_repainted_after_its_window_went_is_refunded_by_the_destroy() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-recommit");
        assert_eq!(
            client
                .mapped_charges
                .get(&6)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(4),
            "the menu is not charged to begin with"
        );

        // The toplevel goes. This unmaps the window and cascades the menu
        // away, refunding it down the `unmap_surface` path.
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            client.mapped_charges.is_empty(),
            "the toplevel's own take-down left the menu charged: {:?}",
            client.mapped_charges
        );

        // The menu's own objects are all still alive, so the client may
        // paint it AGAIN — no new popup is created, which is the step the
        // unreachability argument assumed was needed. What it does need is
        // the initial commit again, because the take-down above unmapped the
        // surface; a bare attach here is `unconfigured_buffer` now, and
        // `a_dismissed_menu_may_not_simply_paint_again` is that half.
        reconfigure_popup(&mut client, &mut peer, 6, 13);
        client
            .insert(
                27,
                Object::Buffer(Buffer {
                    serial: 27,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        let mut attach = wire::Builder::new();
        attach.u32(27);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        // The step the whole test turns on. Without this charge the assertion
        // below would pass on a menu that was never re-entered in the scene,
        // and the test would stop covering `remove_surface` with nothing to
        // say so.
        assert_eq!(
            client
                .mapped_charges
                .get(&6)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(4),
            "the repaint did not put the menu back"
        );

        // The xdg_surface may go now: its role object was destroyed above.
        client
            .dispatch(
                request(9, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // And the wl_surface, whose role is retired rather than Xdg(_).
        client
            .dispatch(
                request(5, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            client.mapped_charges.is_empty(),
            "remove_surface reached a live popup tree and did not refund it: {:?}",
            client.mapped_charges
        );
        assert_eq!(client.mapped_total.host_bytes(), 0);

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A menu td dismissed is UNMAPPED, not merely undrawn.
    ///
    /// The protocol makes those one act — "a popup_done event will be sent
    /// out, and at the same time the surface will be unmapped" — and the
    /// unmapping is the half a client cannot ignore: a newly-unmapped surface
    /// "must perform the initial commit again before attaching a buffer".
    /// Without it the event is ADVICE. A client that misses `popup_done` and
    /// repaints on its next frame gets its menu back, so the dismissal means
    /// nothing to exactly the clients it was written for.
    #[test]
    fn a_dismissed_menu_may_not_simply_paint_again() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-dismissed-repaint");
        menu_tree(&mut client, &mut peer, &pool_path);

        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![42, 22, 14]);

        // EVERY level, not just the topmost: the reset rides the cascade, so
        // a submenu two deep is as unmapped as the menu it hangs off. A reset
        // applied to the topmost alone would leave the rest of a tree
        // repaintable and pass a one-level fixture. (Not "the surface the
        // take-down named" — that is the TOPLEVEL, which is never a dismissal
        // target at all.)
        //
        // A real client dies on the first of these, so the loop is asking one
        // question of three surfaces rather than replaying a session. What it
        // reads is per-surface state, which the failed dispatch leaves intact.
        for (surface, xdg_surface, buffer) in [(6u32, 13u32, 7u32), (20, 21, 27), (40, 41, 47)] {
            let mut attach = wire::Builder::new();
            attach.u32(buffer);
            attach.i32(0);
            attach.i32(0);
            client
                .dispatch(request(surface, 1, attach).unwrap(), &mut VecDeque::new())
                .unwrap();
            let refused = client
                .dispatch(
                    request(surface, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_err();
            assert_eq!(
                refused,
                format!("xdg_surface {xdg_surface} attached a buffer before its initial configure"),
                "a dismissed menu painted itself back"
            );
            // On the XDG_SURFACE and with the xdg_surface's own code. Wayland
            // reads an error code against the INTERFACE of the object it
            // arrives on, so 3 reported against the wl_surface whose commit
            // raised it is `wl_surface.invalid_offset` — a different fault,
            // and one about an argument the client did not pass.
            assert_eq!(
                client.protocol_error_code,
                XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER
            );
            assert_eq!(client.protocol_error_object, Some(xdg_surface));
        }

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A popup that can never be placed is DISMISSED at its initial commit,
    /// not configured.
    ///
    /// Its parent edge is broken, so nothing can resolve a position for it
    /// ever again. Configuring it would ask the client to acknowledge a
    /// serial and paint a buffer that the commit path is then obliged to
    /// refund — work solicited for an outcome td has already decided. The
    /// client is told instead, at the first moment td knows.
    ///
    /// `popup_done` and not an error, because the protocol has no code for
    /// "not placeable" and this is exactly what that event means: a popup
    /// dismissed by the compositor. A client that ignores the event and
    /// attaches anyway meets `unconfigured_buffer`, though not because this
    /// dismissal unmapped anything — reaching it took the surface being
    /// unconfigured already, which is the condition that refusal tests.
    #[test]
    fn a_menu_that_can_never_be_placed_is_dismissed_not_configured() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-unplaceable");
        // The whole parent tree, which is what breaks the popup's edge —
        // `orphan_popups_of` runs on `wl_surface.destroy`.
        destroy_the_parent_window(&mut client);
        assert_eq!(dismissals(&client, &mut peer), vec![14]);
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup { parent: None, .. })
            ),
            "the fixture did not break the parent edge"
        );

        // The initial commit of a re-map. It is answered with a dismissal.
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let answered = drain_messages(&mut peer);
        let seen: Vec<(u32, u16)> = answered
            .iter()
            .map(|message| (message.object, message.opcode))
            .collect();
        assert!(
            seen.contains(&(14, XDG_POPUP_POPUP_DONE)),
            "an unplaceable popup was not told: {seen:?}"
        );
        assert!(
            !seen.contains(&(13, XDG_SURFACE_CONFIGURE)),
            "an unplaceable popup was invited to attach: {seen:?}"
        );

        // Attaching anyway is refused rather than refunded, and refused on
        // the xdg_surface with its own code. Because the popup was never
        // CONFIGURED, note — the dismissal's own tracker reset has nothing
        // to do here, since reaching it took `initial_sent` being false
        // already. What the dismissal changes is that the client was told.
        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_err(),
            "xdg_surface 13 attached a buffer before its initial configure",
            "an unplaceable popup was left mapped"
        );
        assert_eq!(
            client.protocol_error_code,
            XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER
        );
        assert_eq!(client.protocol_error_object, Some(13));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// Dismissing an unplaceable popup still finishes its commit, so the
    /// frame callbacks that commit carries are answered.
    ///
    /// This is why the dismissal is not an early return. A client asks for a
    /// frame callback and commits in one breath, and it cannot know td is
    /// about to turn the popup away — the request is already in the same
    /// buffer. A `done` that never arrives is a client blocked in its own
    /// frame loop, which is a worse failure than the menu not opening and one
    /// with nothing on the wire to explain it.
    #[test]
    fn an_unplaceable_menus_commit_still_answers_its_frame_callback() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-unplaceable-frame");
        destroy_the_parent_window(&mut client);
        drain_messages(&mut peer);

        // `wl_surface.frame`, then the initial commit of a re-map — the order
        // a client that has not heard about the dismissal would send them in.
        let mut frame = wire::Builder::new();
        frame.u32(90);
        client
            .dispatch(request(6, 3, frame).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        let seen: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|message| (message.object, message.opcode))
            .collect();
        assert!(
            seen.contains(&(14, XDG_POPUP_POPUP_DONE)),
            "the popup was not dismissed: {seen:?}"
        );
        assert!(
            seen.contains(&(90, WL_CALLBACK_DONE)),
            "the frame callback was never answered: {seen:?}"
        );
        assert!(
            !client.objects.contains_key(&90),
            "a spent frame callback outlived its done"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// Half a re-dance is not a re-dance. A dismissed menu that asks for its
    /// configure and attaches without ACKNOWLEDGING it is refused as well,
    /// which is the protocol's "the client must acknowledge it and is then
    /// allowed to attach a buffer".
    ///
    /// The two refusals are different checks — one reads `initial_sent`, the
    /// other `can_attach` — and they carry the same code because the protocol
    /// gives them one: both are "attaching a buffer to an unconfigured
    /// surface". This is the arm a client reaches by ignoring `popup_done`
    /// and re-mapping from a half-remembered handshake, so it is the same
    /// story as the test above rather than a neighbouring one.
    #[test]
    fn a_dismissed_menu_that_skips_the_acknowledgement_is_refused_too() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-dismissed-unacked");
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![14]);

        // The bufferless commit alone: the configure comes back and is left
        // unacknowledged.
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            drain_messages(&mut peer)
                .iter()
                .any(|message| (message.object, message.opcode) == (13, XDG_SURFACE_CONFIGURE)),
            "the re-map was not answered with a configure"
        );

        let mut attach = wire::Builder::new();
        attach.u32(7);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert_eq!(
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_err(),
            "xdg_surface 13 attached a buffer before acknowledging configure"
        );
        assert_eq!(
            client.protocol_error_code,
            XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER
        );
        assert_eq!(client.protocol_error_object, Some(13));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A popup's own configure is sent ONCE per popup object, so a menu that
    /// maps again is not placed again.
    ///
    /// "For version 2 or older, the configure event for an xdg_popup is only
    /// ever sent once for the initial configuration", and td advertises
    /// `xdg_wm_base` version 1 — repeated role configures start at version 3,
    /// with `set_reactive` and `reposition`, neither of which td has. The
    /// `xdg_surface.configure` IS re-sent, because that carries the serial the
    /// client has to acknowledge before it may attach again; dropping both
    /// would leave a re-map with nothing to ack and no way back on screen.
    ///
    /// What the client loses is a fresh position, and on version 1 that is not
    /// td's to give: the placement was resolved for the initial configure and
    /// there is no event on this version that may revise it.
    ///
    /// The parent EDGE survives here — only the toplevel role object is
    /// destroyed, and `orphan_popups_of` breaks the edge on `wl_surface`
    /// destruction — so this is a placeable popup, not the unplaceable case
    /// DESIGN.md §3 leaves open.
    #[test]
    fn a_re_mapped_menu_is_not_placed_a_second_time() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-remap-once");
        // The mapping in the fixture has already spent this popup's one
        // configure, which is what makes the re-map below the second.
        drain_messages(&mut peer);

        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![14]);

        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let answered = drain_messages(&mut peer);
        assert!(
            answered
                .iter()
                .any(|message| (message.object, message.opcode) == (13, XDG_SURFACE_CONFIGURE)),
            "the re-map was given no serial to acknowledge: {:?}",
            answered
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>()
        );
        assert!(
            !answered
                .iter()
                .any(|message| (message.object, message.opcode) == (14, XDG_POPUP_CONFIGURE)),
            "the popup was placed a second time"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A NEW popup object is placed, which is the other side of "once per
    /// object" and the half that says why the flag lives where it does.
    ///
    /// `xdg_popup.destroy` then `get_popup` on the same xdg_surface is the
    /// legal way to reopen a menu, and a toolkit reaching for a different
    /// positioner is the ordinary reason. Scope the flag to the XDG_SURFACE
    /// instead — where the configure tracker already lives, so it is the
    /// tidying refactor someone will reach for — and the second popup is
    /// never told where it is: the client gets a serial and no placement,
    /// and draws its menu at the previous one's coordinates.
    ///
    /// A DIFFERENT size is asked for so the placement is distinguishable
    /// from the first popup's, and the payload is read rather than the
    /// event merely counted: an event carrying the old rect would satisfy
    /// a presence check while being exactly the bug.
    #[test]
    fn a_recreated_popup_object_is_placed_again() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-recreate");
        drain_messages(&mut peer);

        // The popup OBJECT goes; its xdg_surface stays and may take another.
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        drain_messages(&mut peer);

        let mut size = wire::Builder::new();
        size.i32(50);
        size.i32(25);
        client
            .dispatch(request(30, 1, size).unwrap(), &mut VecDeque::new())
            .unwrap();
        get_popup(&mut client, 15, 9, 30).unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        let answered = drain_messages(&mut peer);
        let placed: Vec<&Vec<u8>> = answered
            .iter()
            .filter(|message| (message.object, message.opcode) == (15, XDG_POPUP_CONFIGURE))
            .map(|message| &message.payload)
            .collect();
        assert_eq!(
            placed.len(),
            1,
            "a recreated popup was placed {} times, not once: {:?}",
            placed.len(),
            answered
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>()
        );
        let mut payload = wire::Cursor::new(placed.first().unwrap());
        let (_x, _y) = (payload.i32().unwrap(), payload.i32().unwrap());
        assert_eq!(
            (payload.i32().unwrap(), payload.i32().unwrap()),
            (50, 25),
            "the recreated popup was told the first one's size"
        );
        assert!(
            answered
                .iter()
                .any(|message| (message.object, message.opcode) == (13, XDG_SURFACE_CONFIGURE)),
            "the recreated popup was given no serial to acknowledge: {:?}",
            answered
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>()
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The same, by the route that does not involve td at all: a client
    /// unmaps its own menu with a null buffer and maps it again.
    ///
    /// This one is why the flag lives on the POPUP OBJECT rather than beside
    /// the dismissal. The client's own unmap resets the same tracker and has
    /// done since before td dismissed anything, so a fix hung off dismissal
    /// would have left the older route sending a second configure — and it is
    /// the route a toolkit reaches by ordinary means, since it needs no
    /// ignored `popup_done`. The parent is untouched here, so this popup is
    /// placeable, as the one in
    /// `a_re_mapped_menu_is_not_placed_a_second_time` is.
    #[test]
    fn a_menu_its_client_unmapped_is_not_placed_a_second_time() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-selfremap-once");
        drain_messages(&mut peer);

        // A null buffer is how a client unmaps a surface of its own accord.
        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            dismissals(&client, &mut peer).is_empty(),
            "a client's own unmap is not a dismissal and is owed no event"
        );

        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let answered = drain_messages(&mut peer);
        assert!(
            answered
                .iter()
                .any(|message| (message.object, message.opcode) == (13, XDG_SURFACE_CONFIGURE)),
            "the re-map was given no serial to acknowledge: {:?}",
            answered
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect::<Vec<_>>()
        );
        assert!(
            !answered
                .iter()
                .any(|message| (message.object, message.opcode) == (14, XDG_POPUP_CONFIGURE)),
            "the popup was placed a second time"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The dismissal of an unplaceable menu takes its SUBMENUS with it, and
    /// tells them first.
    ///
    /// A submenu can be up while the menu it hangs off is not: the scene
    /// places a popup on its parent's key whether or not that parent has been
    /// placed, and the protocol's "the parent of an xdg_popup must be mapped
    /// before the xdg_popup itself" is a rule on clients that td does not
    /// police. So a cascade takes the menu down, the client re-maps only the
    /// submenu, and the submenu is back in the scene hanging off a menu that
    /// is not.
    ///
    /// Dismissing the menu alone from there inverts the order td enforces
    /// everywhere else. The client hears about the parent first, obeys by
    /// destroying it, and is disconnected for `not_the_topmost_popup` by the
    /// compositor that told it to — so the take-down goes through
    /// `unmap_popup` and the submenu is dismissed and refunded ahead of it.
    #[test]
    fn an_unplaceable_menu_takes_its_submenu_down_with_it() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-unplaceable-cascade");

        // A submenu hanging off the menu, mapped.
        client
            .insert(20, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(21);
        shell.u32(20);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(22);
        hanging.u32(13);
        hanging.u32(30);
        client
            .dispatch(request(21, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();
        map_popup_surface(&mut client, &mut peer, 20, 21, 27, &pool_path);

        // The window goes, which cascades over both and breaks the MENU's
        // parent edge. The submenu's edge names the menu, which still exists.
        destroy_the_parent_window(&mut client);
        assert_eq!(dismissals(&client, &mut peer), vec![22, 14]);

        // The client puts the submenu back up, and only the submenu.
        map_popup_surface(&mut client, &mut peer, 20, 21, 28, &pool_path);
        assert_eq!(
            client
                .mapped_charges
                .get(&20)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(4)
        );
        drain_messages(&mut peer);

        // The menu's own initial commit. It can never be placed, so it is
        // dismissed — and the submenu standing on it cannot be left behind.
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let told: Vec<u32> = drain_messages(&mut peer)
            .iter()
            .filter(|message| message.opcode == XDG_POPUP_POPUP_DONE)
            .map(|message| message.object)
            .collect();
        assert_eq!(
            told,
            vec![22, 14],
            "the submenu was not dismissed ahead of the menu it hangs off"
        );
        assert_eq!(
            client.mapped_charges.get(&20),
            None,
            "the submenu went down still charged for its pixels"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A client that ignores `popup_done` and asks again is told again, round
    /// after round, and nothing accumulates.
    ///
    /// The protocol's own answer to `popup_done` is to DESTROY the xdg_popup.
    /// Re-doing the initial commit is a different rule — what any
    /// newly-unmapped surface owes before it may attach again — so a client
    /// that repeats the map instead of destroying is ignoring the dismissal
    /// rather than obeying it. td has to cope either way, and the question is
    /// what the repetition costs.
    ///
    /// Nothing, is the answer: the dismissal sends no configure, so there is
    /// none outstanding for `ConfigureTracker::unmap` to retire and the
    /// ceiling never comes into view. The count matches the test below for
    /// comparability rather than because 34 is a threshold here.
    #[test]
    fn an_unplaceable_menu_may_ask_forever_and_is_told_every_time() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-unplaceable-loop");
        destroy_the_parent_window(&mut client);
        assert_eq!(dismissals(&client, &mut peer), vec![14]);

        for round in 0..34 {
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_or_else(|error| panic!("round {round} refused: {error}"));
            let seen: Vec<(u32, u16)> = drain_messages(&mut peer)
                .iter()
                .map(|message| (message.object, message.opcode))
                .collect();
            assert!(
                seen.contains(&(14, XDG_POPUP_POPUP_DONE)),
                "round {round} left the client unanswered: {seen:?}"
            );
            assert!(
                !seen.contains(&(13, XDG_SURFACE_CONFIGURE)),
                "round {round} invited a buffer: {seen:?}"
            );
        }

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A client that maps and unmaps a menu forever is bounded.
    ///
    /// `ConfigureTracker::unmap` RETIRES the configures outstanding at the
    /// time rather than dropping them — it has to, since an ack for one may
    /// still be in flight — so a client driving an uncapped loop of map,
    /// unmap, map must be running a CLOSED cycle each round: `unmap` refuses
    /// once retired and outstanding together pass 32.
    ///
    /// The loop is driven by the CLIENT's own null attach rather than by a
    /// dismissal from td, and that is forced rather than chosen. A dismissal
    /// needs a take-down each round, and after one the parent is either still
    /// there — in which case the next map succeeds and is not dismissed — or
    /// gone, in which case the popup is unplaceable and dismissed at its
    /// initial commit with no configure to ack. Only the client's route both
    /// reaches this `unmap` and repeats.
    ///
    /// What this catches is residue that survives the ack, which is a
    /// CONJUNCTION rather than either half — established by mutation, because
    /// the reasoning goes wrong in both directions on its own. Retiring an
    /// extra serial per round is absorbed HERE, since acking the initial
    /// configure clears the retired list; and dropping that clear leaks
    /// nothing on its own, since a round that acked everything retires
    /// nothing — that half alone leaves the whole suite green. Only both
    /// together grow this loop's list.
    ///
    /// Thirty-four rounds is the THRESHOLD rather than margin: the ceiling
    /// refuses once retired and outstanding pass 32, so a leak of one per
    /// round first trips on round 33, the last one here. Measured — 33
    /// rounds would pass.
    ///
    /// `an_unplaceable_menu_may_ask_forever_and_is_told_every_time` is a
    /// sibling rather than a duplicate. It has no ack to absorb anything, so
    /// the extra-serial half alone is enough to red it, and it trips a round
    /// earlier. Neither test subsumes the other: this one is the only cover
    /// for residue that survives an acknowledgement.
    ///
    /// Each round asserts twice over without a message read of its own beyond
    /// the drain `reconfigure_popup` already makes, which costs a 50ms
    /// timeout — 34 of them, so this test and its sibling share the suite's
    /// wall-clock floor between them.
    /// `reconfigure_popup` unwraps on FINDING a configure, so a round whose
    /// predecessor failed to unmap dies there; and both commits must succeed,
    /// so a round that accumulated residue dies on `unmap`'s refusal. That
    /// the menu is mapped at the end is asserted once, which is the last
    /// round's.
    #[test]
    fn a_menu_mapped_and_unmapped_forever_retires_nothing() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-unmap-loop");
        drain_messages(&mut peer);

        for round in 0..34 {
            // Unmap: a null buffer, which is the client's own way to take a
            // surface down and reaches the same `ConfigureTracker::unmap`.
            let mut detach = wire::Builder::new();
            detach.u32(0);
            detach.i32(0);
            detach.i32(0);
            client
                .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
                .unwrap();
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_or_else(|error| panic!("round {round} unmap refused: {error}"));

            reconfigure_popup(&mut client, &mut peer, 6, 13);
            let mut attach = wire::Builder::new();
            attach.u32(7);
            attach.i32(0);
            attach.i32(0);
            client
                .dispatch(request(6, 1, attach).unwrap(), &mut VecDeque::new())
                .unwrap();
            client
                .dispatch(
                    request(6, 6, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap_or_else(|error| panic!("round {round} map refused: {error}"));
        }
        assert_eq!(
            client
                .mapped_charges
                .get(&6)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(4),
            "the last round did not leave the menu mapped"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// Every popup td took down of its own accord, in the order it said so.
    ///
    /// Which objects are popups is asked of the CLIENT rather than listed
    /// here: a roster written down goes stale the moment a fixture grows a
    /// menu, and it goes stale silently — the missing event simply never
    /// appears and the assertion still passes.
    fn dismissals(client: &Client, peer: &mut UnixStream) -> Vec<u32> {
        drain_messages(peer)
            .iter()
            .filter(|message| {
                message.opcode == XDG_POPUP_POPUP_DONE
                    && matches!(
                        client.objects.get(&message.object),
                        Some(Object::XdgPopup { .. })
                    )
            })
            .map(|message| message.object)
            .collect()
    }

    /// A menu td stops drawing is still open as far as its client knows, until
    /// it is told. `popup_done` is the telling, and the protocol asks for it in
    /// the same order it makes a client destroy nested popups — topmost first
    /// — so a client that obeys by destroying each one as it hears never has
    /// to destroy a menu with a submenu still hanging off it, which is the
    /// `not_the_topmost_popup` error td already raises.
    #[test]
    fn a_window_going_tells_its_menus_they_were_dismissed_topmost_first() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-dismiss-window");
        menu_tree(&mut client, &mut peer, &pool_path);
        assert!(
            dismissals(&client, &mut peer).is_empty(),
            "a menu was dismissed before anything took it down"
        );

        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(5, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit(&mut client).unwrap();

        // 42 hangs off 22 hangs off 14, so this is the chain deepest first.
        // The cascade itself is breadth-first from the window, which is the
        // opposite order — a parent always reaches the list before its
        // submenus — so getting this right is a reversal and not an accident
        // of how the popups happen to be numbered.
        assert_eq!(
            dismissals(&client, &mut peer),
            vec![42, 22, 14],
            "the menu tree was not dismissed topmost first"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A client that closes its OWN menu is not told td dismissed it: the
    /// event means the compositor took the decision, and here the client did.
    /// Its submenus are the other case — nothing asked for those to go, so
    /// they are td's dismissal and hear about it.
    ///
    /// The menu is closed by a null attach rather than by destroying its
    /// `xdg_popup`, and that is forced rather than chosen: `xdg_popup.destroy`
    /// refuses with `not_the_topmost_popup` while a submenu hangs off it, so
    /// the destroy path can never reach a take-down with a cascade under it.
    #[test]
    fn closing_a_menu_dismisses_its_submenus_but_not_the_menu_itself() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-dismiss-menu");
        menu_tree(&mut client, &mut peer, &pool_path);
        let _ = dismissals(&client, &mut peer);

        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        assert_eq!(
            dismissals(&client, &mut peer),
            vec![42, 22],
            "the client's own menu was dismissed back at it, or its submenus were not"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The one dismissal a cascade cannot reach. A popup still unmapped when
    /// its window goes is in no cascade — there is nothing of it on screen to
    /// take down — so it is never dismissed by one. Its client then commits
    /// the buffer it was preparing, and td decides against the menu right
    /// there, which is the only moment it can ever be told.
    ///
    /// Left untold, the client waits on a menu td silently discarded: it gets
    /// its buffer back and no configure, no pixels, and no reason.
    #[test]
    fn a_menu_orphaned_before_its_first_buffer_is_still_told() {
        let (mut client, mut peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-dismiss-orphan");

        // A second menu on the same window, created and never mapped.
        client
            .insert(60, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(61);
        shell.u32(60);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(62);
        hanging.u32(9);
        hanging.u32(30);
        client
            .dispatch(request(61, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();

        // As far through the map as a client gets before it has pixels: the
        // bufferless commit that asks for a configure, and the acknowledgement.
        // The BUFFER is what is withheld, and withholding it is what keeps this
        // popup out of the scene and so out of any cascade.
        client
            .dispatch(
                request(60, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let serial = drain_messages(&mut peer)
            .iter()
            .rev()
            .find_map(|message| {
                ((message.object, message.opcode) == (61, 0))
                    .then(|| wire::Cursor::new(&message.payload).u32().unwrap())
            })
            .unwrap();
        let mut ack = wire::Builder::new();
        ack.u32(serial);
        client
            .dispatch(request(61, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();

        // The window goes, all the way to its wl_surface, which is what breaks
        // the parent edges.
        for (object, opcode) in [(10u32, 0u16), (9, 0), (5, 0)] {
            client
                .dispatch(
                    request(object, opcode, wire::Builder::new()).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        }
        // The cascade dismissed the MAPPED menu and could not have reached
        // 62, which had no pixels to take down. Asserted rather than drained,
        // because it is the half this test's name turns on.
        assert_eq!(
            dismissals(&client, &mut peer),
            vec![14],
            "the cascade did not do what this test assumes it did"
        );

        // The client finishes what it started: a buffer for a menu that now
        // has nowhere to go.
        client
            .insert(
                63,
                Object::Buffer(Buffer {
                    serial: 63,
                    file: Arc::new(File::open(&pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        let mut attach = wire::Builder::new();
        attach.u32(63);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(60, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(60, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // Both halves of the arm. The RELEASE is asserted here because this
        // is now the only test that reaches it: a client whose declined
        // buffer is never given back stalls on its own next frame, which is
        // what the arm releases it to prevent.
        let answered: Vec<(u32, u16)> = drain_messages(&mut peer)
            .iter()
            .map(|message| (message.object, message.opcode))
            .collect();
        assert!(
            answered.contains(&(62, XDG_POPUP_POPUP_DONE)),
            "a menu td decided against was not told it was dismissed: {answered:?}"
        );
        assert!(
            answered.contains(&(63, WL_BUFFER_RELEASE)),
            "an orphaned menu kept the buffer it was given: {answered:?}"
        );
        // The take-down is told before the buffer is given back, as the
        // commit applied them.
        let told = answered
            .iter()
            .position(|m| *m == (62, XDG_POPUP_POPUP_DONE));
        let released = answered.iter().position(|m| *m == (63, WL_BUFFER_RELEASE));
        assert!(told < released, "{answered:?}");

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A menu on a window, not yet mapped, with a seat to grab from.
    fn grabbable_popup(stem: &str) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf) {
        let (mut client, peer, runtime, framebuffer_path) = popup_fixture(stem);
        adopt_role(&mut client);
        commit(&mut client).unwrap();
        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();
        client.insert(70, Object::Seat { version: 3 }).unwrap();
        (client, peer, runtime, framebuffer_path)
    }

    fn grab(client: &mut Client, popup: u32, seat: u32) -> Result<(), String> {
        let mut request_body = wire::Builder::new();
        request_body.u32(seat);
        request_body.u32(1);
        client.dispatch(
            request(popup, 1, request_body).unwrap(),
            &mut VecDeque::new(),
        )
    }

    /// A submenu on the menu, sharing its positioner, unmapped.
    fn submenu_object(client: &mut Client) {
        client
            .insert(20, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(21);
        shell.u32(20);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(22);
        hanging.u32(13);
        hanging.u32(30);
        client
            .dispatch(request(21, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();
    }

    /// The grab, end to end: a menu that took one has the keyboard from the
    /// moment it maps, and the window it hangs off has it back the moment it
    /// goes.
    ///
    /// The seam this covers is where the two layers meet. The shell records
    /// the grab on its own object and hands it to the SEAT, and the seat is
    /// what the keyboard is answered from — a landing that recorded only the
    /// first would pass every chain test in this file and leave the menu
    /// typing into the window underneath.
    #[test]
    fn a_menu_that_grabbed_holds_the_keyboard_from_the_moment_it_maps() {
        let pool_path = std::env::temp_dir().join(format!(
            "td-wayland-popup-grab-keyboard-{}-{}.pool",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();
        let (mut client, mut peer, runtime, framebuffer_path) =
            grabbable_popup_on_a_window("popup-grab-keyboard", &pool_path);
        let focus = || runtime.lock().unwrap().keyboard_snapshot().focus;
        assert_eq!(focus(), Some(POPUP_PARENT_KEY));

        // The grab alone moves nothing, because the popup has no pixels yet —
        // and the protocol will not let it grab once it has.
        grab(&mut client, 14, 70).unwrap();
        assert_eq!(focus(), Some(POPUP_PARENT_KEY));

        map_popup_surface(&mut client, &mut peer, 6, 13, 8, &pool_path);
        assert_eq!(focus(), Some(POPUP_KEY));

        // Down with a null attach, which is how a toolkit closes a menu it
        // means to open again.
        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(focus(), Some(POPUP_PARENT_KEY));

        // And painting it back does NOT take the keyboard again: the grab
        // went with the menu, and `invalid_grab` means this popup can never
        // ask for another.
        map_popup_surface(&mut client, &mut peer, 6, 13, 28, &pool_path);
        assert!(
            runtime.lock().unwrap().popup_placement(POPUP_KEY).is_some(),
            "the menu did not come back"
        );
        assert_eq!(focus(), Some(POPUP_PARENT_KEY));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// `grabbable_popup` with two differences, both needed by the tests that
    /// are about the KEYBOARD rather than about placement or accounting.
    ///
    /// The parent is a real WINDOW, with a buffer: a role'd surface with no
    /// buffer is in no layout, holds no focus, and a menu taking the keyboard
    /// from nothing and giving it back to nothing would say nothing about
    /// either half.
    ///
    /// And the positioner puts the menu ON that window. The shared
    /// `menu_rules` anchor at y=26 and the tiled window in these fixtures is
    /// 12 tall, so the menu every other popup test places lands 14 pixels
    /// clear of the surface it hangs off — legal, mapped, and never DRAWN.
    /// That is fine for placement and accounting and fatal here, since a menu
    /// that is not drawn correctly holds no keyboard.
    fn grabbable_popup_on_a_window(
        stem: &str,
        pool_path: &PathBuf,
    ) -> (Client, UnixStream, Arc<Mutex<Runtime>>, PathBuf) {
        let (mut client, mut peer, runtime, framebuffer_path) = popup_fixture(stem);
        adopt_role(&mut client);
        commit(&mut client).unwrap();
        let mut size = wire::Builder::new();
        size.i32(40);
        size.i32(8);
        client
            .dispatch(request(30, 1, size).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut anchor_rect = wire::Builder::new();
        for value in [0, 0, 4, 4] {
            anchor_rect.i32(value);
        }
        client
            .dispatch(request(30, 2, anchor_rect).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut anchor = wire::Builder::new();
        anchor.u32(6);
        client
            .dispatch(request(30, 3, anchor).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut gravity = wire::Builder::new();
        gravity.u32(8);
        client
            .dispatch(request(30, 4, gravity).unwrap(), &mut VecDeque::new())
            .unwrap();
        get_popup(&mut client, 14, 9, 30).unwrap();
        client.insert(70, Object::Seat { version: 3 }).unwrap();

        // The parent's configure is the one the fixture's own commit sent.
        let parent_serial = drain_messages(&mut peer)
            .iter()
            .rev()
            .find_map(|message| {
                ((message.object, message.opcode) == (9, XDG_SURFACE_CONFIGURE))
                    .then(|| wire::Cursor::new(&message.payload).u32().unwrap())
            })
            .unwrap();
        let mut ack = wire::Builder::new();
        ack.u32(parent_serial);
        client
            .dispatch(request(9, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .insert(
                4,
                Object::Buffer(Buffer {
                    serial: 4,
                    file: Arc::new(File::open(pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        let mut attach = wire::Builder::new();
        attach.u32(4);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(5, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit(&mut client).unwrap();
        (client, peer, runtime, framebuffer_path)
    }

    /// The grab dies with the OBJECT that took it, which the mapping rule
    /// cannot cover. A wl_surface outlives its xdg_popup and may be given
    /// another, so a grab left behind by a destroy is one the NEXT popup on
    /// that surface would map holding — a menu that never asked for the
    /// keyboard, taking it.
    ///
    /// Never mapped in between, deliberately: a mapping that ended would drop
    /// the grab by the other road and the test would pass without the destroy
    /// releasing anything.
    #[test]
    fn a_grab_dies_with_the_popup_that_took_it_not_with_its_surface() {
        let pool_path = std::env::temp_dir().join(format!(
            "td-wayland-popup-grab-destroy-{}-{}.pool",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();
        let (mut client, mut peer, runtime, framebuffer_path) =
            grabbable_popup_on_a_window("popup-grab-destroy", &pool_path);
        let focus = || runtime.lock().unwrap().keyboard_snapshot().focus;
        assert_eq!(focus(), Some(POPUP_PARENT_KEY));

        grab(&mut client, 14, 70).unwrap();
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // A second popup on the SAME wl_surface and xdg_surface, which the
        // destroy above freed to take another role object. It takes no grab.
        get_popup(&mut client, 15, 9, 30).unwrap();
        map_popup_surface(&mut client, &mut peer, 6, 13, 8, &pool_path);
        assert!(
            runtime.lock().unwrap().popup_placement(POPUP_KEY).is_some(),
            "the second menu did not map"
        );
        assert_eq!(focus(), Some(POPUP_PARENT_KEY));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// `invalid_grab` is the whole of what `xdg_popup` can refuse, and it is
    /// exactly "tried to grab after being mapped".
    ///
    /// Before the pixels the grab is legal, which is the case a real menu is:
    /// a toolkit asks for the grab on the button press that opens the menu,
    /// long before it has painted one.
    #[test]
    fn a_menu_may_grab_before_it_is_mapped_and_not_after() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-timing");
        grab(&mut client, 14, 70).unwrap();
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup { grabbed: true, .. })
            ),
            "the grab was not recorded"
        );

        // Mapped, and then a second grab, which is the one the protocol names.
        let pool_path = std::env::temp_dir().join(format!(
            "td-wayland-popup-grab-timing-{}-{}.pool",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();
        map_popup_surface(&mut client, &mut peer, 6, 13, 7, &pool_path);
        assert_eq!(
            client
                .mapped_charges
                .get(&6)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(4)
        );

        assert_eq!(
            grab(&mut client, 14, 70).unwrap_err(),
            "xdg_popup 14 grabbed after being mapped"
        );
        assert_eq!(client.protocol_error_code, XDG_POPUP_ERROR_INVALID_GRAB);
        // The popup's OWN error, so raised on the popup rather than the shell.
        assert_eq!(client.protocol_error_object, Some(14));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A popup that mapped, took itself down, and then grabs is still
    /// grabbing AFTER BEING MAPPED, which is what `invalid_grab` names.
    ///
    /// The charge ledger cannot answer this: an unmap clears it, so a check on
    /// what is mapped NOW lets the sequence through. The popup object keeps
    /// the fact instead. No real menu is refused by the difference — a
    /// toolkit destroys the popup and makes another rather than re-mapping
    /// one, and a fresh object has never been mapped.
    #[test]
    fn a_menu_that_unmapped_itself_may_still_not_grab() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-remap");
        let pool_path = std::env::temp_dir().join(format!(
            "td-wayland-popup-grab-remap-{}-{}.pool",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();
        map_popup_surface(&mut client, &mut peer, 6, 13, 7, &pool_path);

        // The client's own null attach, which clears the charge ledger.
        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            client.mapped_charges.get(&6),
            None,
            "the fixture stayed mapped"
        );

        assert_eq!(
            grab(&mut client, 14, 70).unwrap_err(),
            "xdg_popup 14 grabbed after being mapped"
        );
        assert_eq!(client.protocol_error_code, XDG_POPUP_ERROR_INVALID_GRAB);

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// "The parent of a grabbing popup must either be an xdg_toplevel surface
    /// or another xdg_popup with an explicit grab", and the second half is
    /// what makes the chain a chain: a submenu may grab only under a menu
    /// that grabbed.
    ///
    /// The refusal carries `xdg_wm_base`'s `invalid_popup_parent`, because
    /// `xdg_popup` has no code for it — `invalid_grab` is its only one, and
    /// it means something else. So it is raised on the shell object, as td's
    /// other wm_base errors are.
    #[test]
    fn a_submenu_may_only_grab_under_a_menu_that_grabbed() {
        let (mut client, _peer, _runtime, framebuffer_path) = grabbable_popup("popup-grab-chain");
        submenu_object(&mut client);

        // The menu has NOT grabbed, so the submenu may not.
        assert_eq!(
            grab(&mut client, 22, 70).unwrap_err(),
            "xdg_popup 22 grabbed on a popup that took no grab"
        );
        assert_eq!(
            client.protocol_error_code,
            XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT
        );
        assert_eq!(client.protocol_error_object, Some(12));
        assert!(
            matches!(
                client.objects.get(&22),
                Some(Object::XdgPopup { grabbed: false, .. })
            ),
            "a refused grab was recorded anyway"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The same chain, walked the other way: once the menu holds a grab, the
    /// submenu hanging off it may take one too, and becomes the topmost.
    #[test]
    fn a_submenu_may_grab_under_a_menu_that_did() {
        let (mut client, _peer, _runtime, framebuffer_path) = grabbable_popup("popup-grab-nested");
        submenu_object(&mut client);

        grab(&mut client, 14, 70).unwrap();
        grab(&mut client, 22, 70).unwrap();
        assert!(
            matches!(
                client.objects.get(&22),
                Some(Object::XdgPopup { grabbed: true, .. })
            ),
            "a submenu under a grabbing menu was not allowed to grab"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A grab names the seat the user acted on. td advertises one and checks
    /// that the id is that object rather than any number the client had —
    /// a plain error, since the protocol gives no code for an argument of the
    /// wrong INTERFACE and the connection is over either way.
    #[test]
    fn a_grab_that_names_no_seat_is_refused() {
        let (mut client, _peer, _runtime, framebuffer_path) = grabbable_popup("popup-grab-seat");
        assert_eq!(
            grab(&mut client, 14, 30).unwrap_err(),
            "xdg_popup 14 grabbed with 30, which is no wl_seat"
        );
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup { grabbed: false, .. })
            ),
            "a grab naming a positioner was recorded"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A menu whose window has gone is DISMISSED when it grabs, not refused.
    ///
    /// Nothing is left to hold the grab, which is the same fact that has such
    /// a popup dismissed at its initial commit rather than configured. The
    /// answer is the same too: the protocol says a compositor that denies a
    /// grab dismisses the popup, and reserves its one error for a parent that
    /// took no grab. Ending the connection here would be td being stricter
    /// than the thing it implements — and a client that destroyed its own
    /// window and had a grab already queued would lose everything rather than
    /// one menu.
    #[test]
    fn a_menu_whose_window_went_is_dismissed_when_it_grabs() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-orphan");
        destroy_the_parent_window(&mut client);
        drain_messages(&mut peer);

        grab(&mut client, 14, 70).unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![14]);
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup { grabbed: false, .. })
            ),
            "a grab that could not be held was recorded anyway"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A parent whose ROLE OBJECT has gone, with its surface and xdg_surface
    /// still there, reaches the same answer by the other road.
    ///
    /// This is the one that exercises `grab_parent`. The test above never
    /// reaches it: destroying the window's wl_surface nulls the popup's own
    /// parent FIELD, so the walk short-circuits before the helper is called.
    /// Destroying the xdg_toplevel alone leaves the edge pointing at a live
    /// surface whose xdg_surface carries no role object, which only the
    /// helper can see.
    #[test]
    fn a_menu_whose_window_lost_its_role_is_dismissed_when_it_grabs() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-roleless");
        // The toplevel alone. Its xdg_surface 9 and wl_surface 5 stay, so the
        // popup's parent edge still names a surface that exists.
        client
            .dispatch(
                request(10, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup {
                    parent: Some(5),
                    ..
                })
            ),
            "the fixture broke the parent edge, which is the other test"
        );
        drain_messages(&mut peer);

        grab(&mut client, 14, 70).unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![14]);

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A menu that was dismissed and MAPPED BACK holds a grab again.
    ///
    /// The mirror of
    /// `a_grab_under_a_dismissed_submenu_is_dismissed_though_the_chain_is_whole`
    /// — same fixture, same self-take-down, opposite outcome — and the reason
    /// `dismissed` is cleared rather than kept for the object's life. td supports painting a
    /// dismissed popup back — that is what the whole mapping dance after a
    /// take-down is for — and a submenu opened under a menu that is up again
    /// must not be turned away for a dismissal that is over.
    #[test]
    fn a_grab_under_a_re_mapped_submenu_is_granted_again() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-remapped-parent");
        let pool_path = std::env::temp_dir().join(format!(
            "td-wayland-popup-grab-remapped-{}-{}.pool",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();

        grab(&mut client, 14, 70).unwrap();
        map_popup_surface(&mut client, &mut peer, 6, 13, 7, &pool_path);
        submenu_object(&mut client);
        grab(&mut client, 22, 70).unwrap();
        map_popup_surface(&mut client, &mut peer, 20, 21, 27, &pool_path);

        client
            .insert(40, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(41);
        shell.u32(40);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(42);
        hanging.u32(21);
        hanging.u32(30);
        client
            .dispatch(request(41, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();

        // The menu takes itself down, dismissing the submenu with it.
        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![22]);

        // Both painted back, which is legal and which td supports. Fresh
        // buffer ids: the first pair are still live objects.
        map_popup_surface(&mut client, &mut peer, 6, 13, 8, &pool_path);
        map_popup_surface(&mut client, &mut peer, 20, 21, 28, &pool_path);
        assert!(
            !client.popup_dismissed(20),
            "a menu that is up again is still marked dismissed"
        );
        drain_messages(&mut peer);

        grab(&mut client, 42, 70).unwrap();
        assert_eq!(
            dismissals(&client, &mut peer),
            Vec::<u32>::new(),
            "a grab under a menu that is up again was turned away"
        );
        assert!(
            matches!(
                client.objects.get(&42),
                Some(Object::XdgPopup { grabbed: true, .. })
            ),
            "the grab was not recorded"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The walk RECURSES, and this is the test that says so.
    ///
    /// Other chain tests walk further, but every one of them reaches its
    /// answer at the first grabbing popup. Here the menu is
    /// orphaned but never dismissed — it was never mapped, so no cascade
    /// reached it — and the submenu hanging off it is grabbing, undismissed,
    /// and points at a surface that still exists. So the first step of the
    /// walk finds nothing wrong; it is the SECOND, on the menu above it, that
    /// finds the broken edge. A check that accepted at the first grabbing
    /// popup would hand this grab out.
    #[test]
    fn a_grab_two_levels_under_a_gone_window_is_dismissed() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-two-deep");
        grab(&mut client, 14, 70).unwrap();
        submenu_object(&mut client);
        grab(&mut client, 22, 70).unwrap();

        // A sub-submenu on the submenu.
        client
            .insert(40, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(41);
        shell.u32(40);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(42);
        hanging.u32(21);
        hanging.u32(30);
        client
            .dispatch(request(41, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();

        // The window goes. Nothing was mapped, so nothing is dismissed — the
        // only thing that changes is the MENU's parent edge, two steps up
        // from the popup about to grab.
        destroy_the_parent_window(&mut client);
        assert_eq!(
            dismissals(&client, &mut peer),
            Vec::<u32>::new(),
            "the fixture dismissed something, which is the other test"
        );
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup { parent: None, .. })
            ),
            "the destroy left the menu's edge whole, which is what step two catches"
        );
        assert!(
            matches!(
                client.objects.get(&22),
                Some(Object::XdgPopup {
                    parent: Some(6),
                    grabbed: true,
                    ..
                })
            ) && !client.popup_dismissed(20),
            "the submenu is not the clean first step this test needs"
        );

        grab(&mut client, 42, 70).unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![42]);
        assert!(
            matches!(
                client.objects.get(&42),
                Some(Object::XdgPopup { grabbed: false, .. })
            ),
            "a grab two levels under a gone window was granted"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The DISMISSED half of the chain rule, with the parent edge intact.
    ///
    /// The sibling test below reaches `Gone` by the other road — the parent's
    /// edge is broken — so it would still pass if td ignored dismissal
    /// entirely. This one cannot: the menu takes ITSELF down with a null
    /// attach, which cascades over the submenu and dismisses it while leaving
    /// every parent edge in the tree pointing at a live surface. A
    /// sub-submenu grabbing under that dismissed submenu has a chain that
    /// walks cleanly to the toplevel, and must still be turned away.
    #[test]
    fn a_grab_under_a_dismissed_submenu_is_dismissed_though_the_chain_is_whole() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-dismissed-mid");
        let pool_path = std::env::temp_dir().join(format!(
            "td-wayland-popup-grab-mid-{}-{}.pool",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&pool_path, [0x21u8, 0x43, 0x65, 0]).unwrap();

        // Menu: grabs, then maps.
        grab(&mut client, 14, 70).unwrap();
        map_popup_surface(&mut client, &mut peer, 6, 13, 7, &pool_path);

        // Submenu on the menu: grabs, then maps.
        submenu_object(&mut client);
        grab(&mut client, 22, 70).unwrap();
        map_popup_surface(&mut client, &mut peer, 20, 21, 27, &pool_path);

        // Sub-submenu on the submenu, uncommitted.
        client
            .insert(40, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(41);
        shell.u32(40);
        client
            .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut hanging = wire::Builder::new();
        hanging.u32(42);
        hanging.u32(21);
        hanging.u32(30);
        client
            .dispatch(request(41, 2, hanging).unwrap(), &mut VecDeque::new())
            .unwrap();

        // The MENU takes itself down. That cascades over the submenu, which
        // is dismissed — and no edge is broken, because no surface died.
        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(6, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(6, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert_eq!(
            dismissals(&client, &mut peer),
            vec![22],
            "the cascade did not dismiss the submenu"
        );
        assert!(
            matches!(
                client.objects.get(&22),
                Some(Object::XdgPopup {
                    parent: Some(6),
                    grabbed: true,
                    ..
                })
            ),
            "the fixture broke the edge or the grab, which is the other road"
        );
        assert!(
            matches!(
                client.objects.get(&14),
                Some(Object::XdgPopup {
                    parent: Some(5),
                    ..
                })
            ),
            "the menu's own edge went, so the walk would stop short of it"
        );

        // The chain above 42 is whole all the way to the toplevel. It is the
        // DISMISSAL of 22 that has to turn this grab away.
        grab(&mut client, 42, 70).unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![42]);
        assert!(
            matches!(
                client.objects.get(&42),
                Some(Object::XdgPopup { grabbed: false, .. })
            ),
            "a grab under a dismissed submenu was granted"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// A submenu under a menu that GRABBED and was then dismissed is
    /// dismissed itself: "if the parent is a grabbing popup which has already
    /// been dismissed, this popup will be immediately dismissed".
    ///
    /// The state has to be three-valued for this. A dismissed grabbing popup
    /// is neither answer a two-valued flag can give — it did grab, so "took
    /// no grab" is the wrong refusal, and it cannot hold one now, so granting
    /// is wrong too.
    #[test]
    fn a_submenu_under_a_dismissed_grab_is_dismissed_too() {
        let (mut client, mut peer, _runtime, framebuffer_path) =
            grabbable_popup("popup-grab-dismissed-parent");
        submenu_object(&mut client);
        grab(&mut client, 14, 70).unwrap();

        // The window goes, which dismisses the menu. The submenu was never
        // committed, so no cascade reaches it and its edge still names the
        // menu's surface.
        destroy_the_parent_window(&mut client);
        drain_messages(&mut peer);
        assert!(
            matches!(
                client.objects.get(&22),
                Some(Object::XdgPopup {
                    parent: Some(6),
                    ..
                })
            ),
            "the fixture did not leave the submenu hanging off the menu"
        );

        grab(&mut client, 22, 70).unwrap();
        assert_eq!(dismissals(&client, &mut peer), vec![22]);
        assert!(
            matches!(
                client.objects.get(&22),
                Some(Object::XdgPopup { grabbed: false, .. })
            ),
            "a submenu under a dismissed grab was granted one"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The dismissal order follows the TREE, not the order the popups were
    /// placed in — and the two really can disagree, which is why this is a
    /// test rather than a remark.
    ///
    /// The protocol FORBIDS what this fixture does — "the parent of an
    /// xdg_popup must be mapped before the xdg_popup itself" — and td does not
    /// police it, which a compositor need not: `get_popup` checks only that
    /// the parent xdg_surface holds a role object. So a client that ignores
    /// the rule can commit a sub-submenu before the submenu it hangs off, and
    /// the scene's stacking order then runs the opposite way to the chain:
    /// here 40 is placed before its own parent 20 and carries the LOWER order.
    ///
    /// That the sequence is non-conformant is the point rather than a flaw in
    /// the fixture. Reversing the cascade is a property of the tree and holds
    /// whatever the client does; a stacking sort holds only while clients obey
    /// a rule nothing checks, so one misbehaving client could extract from it
    /// the very destroy order td refuses.
    ///
    /// Sorting the dismissal by that order — which reads as the obvious way to
    /// get "topmost first" — would put 20 ahead of 40, a parent ahead of its
    /// child, and a client obeying it would destroy a menu with a submenu
    /// still hanging off it. That is `not_the_topmost_popup`, which td itself
    /// raises. Reversing the cascade cannot make that mistake: the cascade is
    /// breadth-first, so a parent's index is always the lower one whatever
    /// order the placements happened in.
    #[test]
    fn a_submenu_placed_before_its_menu_is_still_dismissed_first() {
        let (mut client, mut peer, runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-dismiss-order");

        // Both role objects first, so neither map below is blocked on the
        // other existing.
        for (surface, xdg_surface, popup, parent) in
            [(20u32, 21u32, 22u32, 13u32), (40, 41, 42, 21)]
        {
            client
                .insert(surface, Object::Surface(SurfaceState::default()))
                .unwrap();
            let mut shell = wire::Builder::new();
            shell.u32(xdg_surface);
            shell.u32(surface);
            client
                .dispatch(request(12, 2, shell).unwrap(), &mut VecDeque::new())
                .unwrap();
            let mut hanging = wire::Builder::new();
            hanging.u32(popup);
            hanging.u32(parent);
            hanging.u32(30);
            client
                .dispatch(
                    request(xdg_surface, 2, hanging).unwrap(),
                    &mut VecDeque::new(),
                )
                .unwrap();
        }

        // The DEEPER one first. This is the whole fixture: it gives 40 a lower
        // stacking order than the 20 it hangs off.
        map_popup_surface(&mut client, &mut peer, 40, 41, 27, &pool_path);
        map_popup_surface(&mut client, &mut peer, 20, 21, 47, &pool_path);
        let _ = dismissals(&client, &mut peer);

        // The inversion this test exists for, asserted rather than assumed:
        // bottom-first, 40 sits below the 20 it hangs off. Without it the
        // fixture would prove nothing, because a reversal and an order sort
        // agree whenever the placements happen to run with the chain.
        let key = |object| SurfaceKey { client: 88, object };
        assert_eq!(
            runtime.lock().unwrap().popup_stack(),
            vec![key(6), key(40), key(20)],
            "the submenu was not placed below its own menu"
        );

        let mut detach = wire::Builder::new();
        detach.u32(0);
        detach.i32(0);
        detach.i32(0);
        client
            .dispatch(request(5, 1, detach).unwrap(), &mut VecDeque::new())
            .unwrap();
        commit(&mut client).unwrap();

        assert_eq!(
            dismissals(&client, &mut peer),
            vec![42, 22, 14],
            "the dismissal followed the placements rather than the chain"
        );

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// Take a popup surface through the whole map: `reconfigure_popup`'s
    /// bufferless commit and acknowledgement, then the buffer.
    ///
    /// Wants a FRESH configure tracker, for the reason `reconfigure_popup`
    /// gives. Callers have one either because the surface is new, because
    /// `xdg_popup.destroy` replaced the tracker, or because a dismissal reset
    /// it.
    fn map_popup_surface(
        client: &mut Client,
        peer: &mut UnixStream,
        surface: u32,
        xdg_surface: u32,
        buffer: u32,
        pool_path: &PathBuf,
    ) {
        reconfigure_popup(client, peer, surface, xdg_surface);
        client
            .insert(
                buffer,
                Object::Buffer(Buffer {
                    serial: u64::from(buffer),
                    file: Arc::new(File::open(pool_path).unwrap()),
                    pool_charge: Arc::new(AtomicUsize::new(4)),
                    offset: 0,
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: SHM_XRGB8888,
                }),
            )
            .unwrap();
        let mut attach = wire::Builder::new();
        attach.u32(buffer);
        attach.i32(0);
        attach.i32(0);
        client
            .dispatch(request(surface, 1, attach).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(surface, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
    }

    /// The dance a DISMISSED popup has to repeat before it may attach a
    /// buffer again: a bufferless commit, and an ack of the configure that
    /// answers it. `map_popup_surface` is this plus the buffer, and calls it;
    /// this one stands alone because a test whose subject is the repaint
    /// keeps its own attach.
    ///
    /// Wants a FRESH configure tracker — an already-configured surface is
    /// sent no initial pair, and the scan below then matches nothing and
    /// unwraps. The LAST configure is the one taken, which is unambiguous
    /// only because the drain empties the socket first.
    fn reconfigure_popup(
        client: &mut Client,
        peer: &mut UnixStream,
        surface: u32,
        xdg_surface: u32,
    ) {
        client
            .dispatch(
                request(surface, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        let serial = drain_messages(peer)
            .iter()
            .rev()
            .find_map(|message| {
                ((message.object, message.opcode) == (xdg_surface, XDG_SURFACE_CONFIGURE))
                    .then(|| wire::Cursor::new(&message.payload).u32().unwrap())
            })
            .unwrap();
        let mut ack = wire::Builder::new();
        ack.u32(serial);
        client
            .dispatch(request(xdg_surface, 4, ack).unwrap(), &mut VecDeque::new())
            .unwrap();
    }

    /// The OTHER edge that named a raw id. A wl_surface points at its
    /// xdg_surface by number, and that number goes back to the client when the
    /// xdg_surface is destroyed — so a role still holding it would resolve, on
    /// the surface's next commit, to whatever the client made next. Not a
    /// refusal but a CROSS-WIRING: the old surface would take a stranger's
    /// role object and configure tracker, and where that stranger is a menu it
    /// would join the popup graph — the one place a parent edge can be made to
    /// point at something younger, which is how a cycle gets built.
    #[test]
    fn a_surface_does_not_commit_through_a_reissued_xdg_surface_id() {
        let (mut client, _peer, _runtime, framebuffer_path) = toplevel_fixture("role-reissued");

        // A surface of its own, given a real role through the real request so
        // the role edge is the one the server writes.
        client
            .insert(60, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(61);
        shell.u32(60);
        client
            .dispatch(request(50, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        assert!(matches!(
            client.objects.get(&60),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::Xdg(61)),
                ..
            }))
        ));

        // The xdg_surface goes, and with it the id — but not the role.
        client
            .dispatch(
                request(61, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(matches!(
            client.objects.get(&60),
            Some(Object::Surface(SurfaceState {
                role: Some(SurfaceRole::XdgRetired),
                ..
            }))
        ));

        // Another surface takes that number for an xdg_surface of its own.
        client
            .insert(70, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut reissued = wire::Builder::new();
        reissued.u32(61);
        reissued.u32(70);
        client
            .dispatch(request(50, 2, reissued).unwrap(), &mut VecDeque::new())
            .unwrap();

        let error = client
            .dispatch(
                request(60, 6, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(
            error.contains("after its xdg_surface was destroyed"),
            "{error}"
        );

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The half a stale id got WRONG in the other direction. Destroying the
    /// wl_surface is refused while its role object lives, and that question
    /// used to be asked by looking the id up — so a client that tore its shell
    /// objects down in the right order and then reused the number was refused
    /// for a role object that was already gone. A retired role answers it
    /// without a lookup, and a surface holding one is still not a cursor:
    /// the role is what is permanent, not the object that carried it.
    #[test]
    fn a_surface_outlives_its_xdg_surface_without_inheriting_its_id() {
        let (mut client, _peer, _runtime, framebuffer_path) =
            toplevel_fixture("role-retired-destroy");

        client
            .insert(60, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut shell = wire::Builder::new();
        shell.u32(61);
        shell.u32(60);
        client
            .dispatch(request(50, 2, shell).unwrap(), &mut VecDeque::new())
            .unwrap();
        client
            .dispatch(
                request(61, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();

        // The number comes back as somebody else's xdg_surface.
        client
            .insert(70, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut reissued = wire::Builder::new();
        reissued.u32(61);
        reissued.u32(70);
        client
            .dispatch(request(50, 2, reissued).unwrap(), &mut VecDeque::new())
            .unwrap();

        // A second xdg_surface is still refused — the role outlives the object
        // — and the destroy is not.
        let mut again = wire::Builder::new();
        again.u32(62);
        again.u32(60);
        let error = client
            .dispatch(request(50, 2, again).unwrap(), &mut VecDeque::new())
            .unwrap_err();
        assert!(error.contains("already has a role"), "{error}");
        client
            .dispatch(
                request(60, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.objects.contains_key(&60));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// The same stale edge seen from the other side: it must not make a NEW
    /// menu undestroyable. `not_the_topmost_popup` scans for a popup naming
    /// this one's wl_surface, so an orphan still holding a recycled number
    /// would answer for a submenu that does not exist — and the client is
    /// disconnected for destroying a menu with nothing hanging off it.
    #[test]
    fn a_stale_parent_id_does_not_make_a_new_menu_undestroyable() {
        let (mut client, _peer, _runtime, framebuffer_path, pool_path) =
            mapped_popup("popup-stale-scan");
        destroy_the_parent_window(&mut client);

        // A fresh surface takes the dead window's id, and a menu of its own.
        client
            .insert(5, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut reissued = wire::Builder::new();
        reissued.u32(60);
        reissued.u32(5);
        client
            .dispatch(request(12, 2, reissued).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut popup = wire::Builder::new();
        popup.u32(61);
        popup.u32(13);
        popup.u32(30);
        client
            .dispatch(request(60, 2, popup).unwrap(), &mut VecDeque::new())
            .unwrap();

        client
            .dispatch(
                request(61, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.objects.contains_key(&61));

        let _ = fs::remove_file(&framebuffer_path);
        let _ = fs::remove_file(&pool_path);
    }

    /// The numbers the shell is spoken in, pinned by VALUE, exactly as
    /// `the_decoration_protocol_numbers_are_the_protocols` pins the
    /// decoration's. Every other test compares what went out against these
    /// same constants, so one that agrees with the code and not with the
    /// protocol is one they would all still pass — while the client on the
    /// other end, which knows the real numbers, decodes something else. That
    /// misdecoding is the whole subject of this commit, so leaving four fresh
    /// numbers unpinned would be the same bug by another route.
    #[test]
    fn the_shell_protocol_numbers_are_the_protocols() {
        assert_eq!(XDG_WM_BASE_ERROR_ROLE, 0);
        assert_eq!(XDG_WM_BASE_ERROR_DEFUNCT_SURFACES, 1);
        assert_eq!(XDG_WM_BASE_ERROR_NOT_THE_TOPMOST_POPUP, 2);
        assert_eq!(XDG_WM_BASE_ERROR_INVALID_POPUP_PARENT, 3);
        assert_eq!(XDG_WM_BASE_ERROR_INVALID_POSITIONER, 5);
        assert_eq!(XDG_SURFACE_ERROR_NOT_CONSTRUCTED, 1);
        assert_eq!(XDG_SURFACE_ERROR_ALREADY_CONSTRUCTED, 2);
        assert_eq!(XDG_SURFACE_ERROR_UNCONFIGURED_BUFFER, 3);
        assert_eq!(XDG_SURFACE_ERROR_INVALID_SIZE, 5);
        assert_eq!(XDG_POSITIONER_ERROR_INVALID_INPUT, 0);
        assert_eq!(XDG_POPUP_ERROR_INVALID_GRAB, 0);
        assert_eq!(XDG_SURFACE_CONFIGURE, 0);
        assert_eq!(XDG_POPUP_CONFIGURE, 0);
        assert_eq!(XDG_POPUP_POPUP_DONE, 1);
        assert_eq!(WL_BUFFER_RELEASE, 0);
        assert_eq!(WL_CALLBACK_DONE, 0);
        assert_eq!(XDG_WM_BASE_VERSION, 1);
    }

    /// The popup direction of `already_constructed`. Deleting the check is not
    /// cosmetic: with the role KIND already popup the permanence rule below it
    /// does not fire either, so a second `get_popup` would insert a second
    /// xdg_popup and overwrite the role object — leaving the first one live,
    /// orphaned, and named by nothing.
    #[test]
    fn a_second_popup_on_one_xdg_surface_is_already_constructed_too() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-second-popup");
        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();

        let error = get_popup(&mut client, 15, 9, 30).unwrap_err();
        assert!(error.contains("already has an xdg_popup"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_SURFACE_ERROR_ALREADY_CONSTRUCTED
        );
        assert_eq!(client.protocol_error_object, None);
        assert!(!client.objects.contains_key(&15));
        // The first is untouched, and the xdg_surface still names IT.
        assert!(matches!(
            client.objects.get(&13),
            Some(Object::XdgSurface {
                role_object: Some(RoleObject::Popup(14)),
                ..
            })
        ));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// An `xdg_wm_base` outlives the xdg_surfaces it made. That is the
    /// protocol's `defunct_surfaces`, and it is what keeps the id each
    /// xdg_surface carries meaningful: destroyed early it would be recycled,
    /// and an error later raised against "the xdg_wm_base" would name whatever
    /// took the number — the exact misdecoding naming it exists to prevent.
    #[test]
    fn a_shell_object_may_not_be_destroyed_before_its_surfaces() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-defunct");
        let error = client
            .dispatch(
                request(12, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("xdg_surface"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_WM_BASE_ERROR_DEFUNCT_SURFACES
        );
        // No override, so the error lands on the object the request arrived
        // at — which for this one IS the xdg_wm_base. Posting it on the
        // xdg_surface instead is the bug the rest of this commit removes.
        assert_eq!(client.protocol_error_object, None);
        assert!(client.objects.contains_key(&12));

        // One that made nothing goes, so the refusal is about this shell
        // object's OWN surfaces rather than about any surface existing.
        client.insert(40, Object::XdgWmBase).unwrap();
        client
            .dispatch(
                request(40, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.objects.contains_key(&40));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// A menu may not be destroyed while a submenu hangs off it — the
    /// protocol's `not_the_topmost_popup`, which for a tree is a popup with a
    /// live child. On its own it does not make a cycle unbuildable; it is the
    /// leg of DESIGN.md §3's argument that PINS a parent edge, so a menu cannot
    /// be destroyed and rebuilt hanging off its own submenu. The recycled-id
    /// roads are closed elsewhere: a wl_surface id, which only a toplevel
    /// parent can give back while a menu names it, by `orphan_popups_of`
    /// breaking the edge at `wl_surface.destroy`; an xdg_surface id by
    /// `SurfaceRole::XdgRetired`.
    ///
    /// The protocol's own wording is "tried to map or destroy a non-topmost
    /// popup", and only the destroy half is here. A naive map check would be
    /// wrong rather than missing: a menu recommits its buffer whenever the
    /// item under the pointer changes, so a popup mapping while a submenu is
    /// open is the ordinary case and not an ordering fault.
    #[test]
    fn a_menu_may_not_be_destroyed_before_the_submenu_hanging_off_it() {
        let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-topmost");
        menu_rules(&mut client);
        get_popup(&mut client, 14, 9, 30).unwrap();

        // A submenu, on a wl_surface and xdg_surface of its own, parented on
        // the menu's xdg_surface.
        client
            .insert(16, Object::Surface(SurfaceState::default()))
            .unwrap();
        let mut xdg_surface = wire::Builder::new();
        xdg_surface.u32(17);
        xdg_surface.u32(16);
        client
            .dispatch(request(12, 2, xdg_surface).unwrap(), &mut VecDeque::new())
            .unwrap();
        let mut submenu = wire::Builder::new();
        submenu.u32(18);
        submenu.u32(13);
        submenu.u32(30);
        client
            .dispatch(request(17, 2, submenu).unwrap(), &mut VecDeque::new())
            .unwrap();

        let error = client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap_err();
        assert!(error.contains("hangs off it"), "{error}");
        assert_eq!(
            client.protocol_error_code,
            XDG_WM_BASE_ERROR_NOT_THE_TOPMOST_POPUP
        );
        assert_eq!(client.protocol_error_object, Some(12));
        // Refused means REFUSED: the menu is still there, so a client that
        // ignored the error has not been left with a half-destroyed stack.
        assert!(client.objects.contains_key(&14));

        // Innermost first is the order the protocol asks for, and it works.
        client
            .dispatch(
                request(18, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        client
            .dispatch(
                request(14, 0, wire::Builder::new()).unwrap(),
                &mut VecDeque::new(),
            )
            .unwrap();
        assert!(!client.objects.contains_key(&14));

        let _ = fs::remove_file(&framebuffer_path);
    }

    /// Every rule a positioner refuses, each with the protocol's own
    /// `invalid_input` and each raised on the POSITIONER, which is the object
    /// the client got wrong.
    #[test]
    fn a_positioner_rule_outside_its_range_is_refused_as_invalid_input() {
        let refusals: [(u16, Vec<i32>, &str); 5] = [
            (1, vec![0, 20], "not positive"),
            (1, vec![40, -1], "not positive"),
            (2, vec![0, 0, -1, 6], "negative"),
            (3, vec![9], "not one of the nine"),
            (4, vec![9], "not one of the nine"),
        ];
        for (opcode, values, expected) in refusals {
            let (mut client, _peer, _runtime, framebuffer_path) = popup_fixture("popup-rule");
            let mut body = wire::Builder::new();
            for value in &values {
                body.i32(*value);
            }
            let error = client
                .dispatch(request(30, opcode, body).unwrap(), &mut VecDeque::new())
                .unwrap_err();
            assert!(error.contains(expected), "{opcode}: {error}");
            assert_eq!(
                client.protocol_error_code, XDG_POSITIONER_ERROR_INVALID_INPUT,
                "{opcode}"
            );
            let _ = fs::remove_file(&framebuffer_path);
        }
    }

    #[test]
    fn malformed_wire_input_still_removes_the_clients_scene() {
        let stem = format!(
            "td-wayland-cleanup-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer = Framebuffer::test_file(&framebuffer_path, 8, 8, 32).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        runtime
            .lock()
            .unwrap()
            .commit(
                SurfaceKey {
                    client: 77,
                    object: 5,
                },
                Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let (server, mut peer) = UnixStream::pair().unwrap();
        let thread_runtime = Arc::clone(&runtime);
        let keymap = test_keymap();
        let worker = thread::spawn(move || serve_client(server, 77, thread_runtime, keymap));
        let mut malformed = Vec::new();
        malformed.extend_from_slice(&1u32.to_ne_bytes());
        malformed.extend_from_slice(&(7u32 << 16).to_ne_bytes());
        peer.write_all(&malformed).unwrap();
        drop(peer);
        assert!(worker.join().unwrap().is_err());
        let frame = fs::read(&framebuffer_path).unwrap();
        assert!(!frame.as_chunks::<4>().0.contains(&[1, 2, 3, 0]));
        fs::remove_file(framebuffer_path).unwrap();
    }

    /// A client's dmabufs are bounded by device memory, beside and apart from
    /// its copies: its swap chain at the output's size, four buffers deep,
    /// plus the allowance for smaller surfaces the copied limit leaves.
    #[test]
    fn a_clients_dmabufs_are_bounded_by_device_memory_apart_from_its_copies() {
        let hd = client_surface_ceiling(OutputDimensions {
            width: 1920,
            height: 1080,
        });
        let uhd = client_surface_ceiling(OutputDimensions {
            width: 3840,
            height: 2160,
        });
        let huge = client_surface_ceiling(OutputDimensions {
            width: 16_384,
            height: 16_384,
        });
        assert_eq!(hd.device_bytes, MAX_UI_FRAME_BYTES + 4 * 1920 * 1080 * 4);
        assert_eq!(uhd.device_bytes, MAX_UI_FRAME_BYTES + 4 * 3840 * 2160 * 4);
        assert_eq!(
            huge.device_bytes,
            5 * MAX_UI_FRAME_BYTES,
            "a frame is capped"
        );
        // Copies to the host limit and dmabufs to the device limit at once.
        let copies = BufferCharge::shm(hd.host_bytes);
        let full = client_surface_total(
            copies,
            BufferCharge::none(),
            BufferCharge::dmabuf(hd.device_bytes),
            hd,
        )
        .unwrap();
        assert_eq!(full.host_bytes(), hd.host_bytes);
        assert_eq!(full.device_bytes(), hd.device_bytes);
        let error = client_surface_total(full, BufferCharge::none(), BufferCharge::dmabuf(1), hd)
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "client surfaces need {} device bytes, exceeding {}",
                hd.device_bytes + 1,
                hd.device_bytes
            )
        );
        // The ledger arithmetic: what a caller hands back as `prior` is
        // returned before the proposal is added, whatever the two kinds are.
        let one = BufferCharge::dmabuf(8_192);
        assert_eq!(
            client_surface_total(one, one, BufferCharge::dmabuf(4_096), hd).unwrap(),
            BufferCharge::dmabuf(4_096)
        );
        assert_eq!(
            client_surface_total(one, one, BufferCharge::shm(4_096), hd).unwrap(),
            BufferCharge::shm(4_096)
        );
        // Over both limits, the refusal names td's own bytes.
        let both = BufferCharge::shm(hd.host_bytes + 1)
            .checked_add(BufferCharge::dmabuf(hd.device_bytes + 1))
            .unwrap();
        let error =
            client_surface_total(BufferCharge::none(), BufferCharge::none(), both, hd).unwrap_err();
        assert_eq!(
            error,
            format!(
                "client surfaces need {} bytes, exceeding {}",
                hd.host_bytes + 1,
                hd.host_bytes
            )
        );
    }

    #[test]
    fn client_memory_and_connection_limits_fail_closed() {
        let hd_limit = client_surface_limit(OutputDimensions {
            width: 1920,
            height: 1080,
        });
        let uhd_limit = client_surface_limit(OutputDimensions {
            width: 3840,
            height: 2160,
        });
        assert_eq!(hd_limit, 41_848_832);
        assert_eq!(uhd_limit, 66_732_032);
        let hd = client_surface_ceiling(OutputDimensions {
            width: 1920,
            height: 1080,
        });
        let uhd = client_surface_ceiling(OutputDimensions {
            width: 3840,
            height: 2160,
        });
        assert_eq!(hd.host_bytes, hd_limit);
        assert_eq!(uhd.host_bytes, uhd_limit);
        assert_eq!(
            client_surface_total(
                BufferCharge::shm(uhd_limit),
                BufferCharge::shm(4096),
                BufferCharge::shm(4096),
                uhd,
            )
            .unwrap(),
            BufferCharge::shm(uhd_limit)
        );
        let error = client_surface_total(
            BufferCharge::shm(uhd_limit),
            BufferCharge::none(),
            BufferCharge::shm(1),
            uhd,
        )
        .unwrap_err();
        // A refusal over td's own bytes names them without a qualifier.
        assert_eq!(
            error,
            format!(
                "client surfaces need {} bytes, exceeding {uhd_limit}",
                uhd_limit + 1
            )
        );
        // Replacing a surface's buffer leaves ONE holding, not two. The four
        // commit paths all subtract the prior charge before adding the new
        // one, and a holding double-counted there would never be given back.
        assert_eq!(
            client_surface_total(
                BufferCharge::shm(4_096),
                BufferCharge::shm(4_096),
                BufferCharge::shm(8_192),
                hd,
            )
            .unwrap(),
            BufferCharge::shm(8_192)
        );
        let mut public = Vec::new();
        for _ in 0..MAX_PUBLIC_CLIENTS {
            public.push(ClientPermit::acquire(ClientAccess::Public).unwrap());
        }
        assert!(ClientPermit::acquire(ClientAccess::Public).is_err());
        let mut portal = Vec::new();
        for _ in 0..MAX_PORTAL_CLIENTS {
            portal.push(ClientPermit::acquire(ClientAccess::Portal).unwrap());
        }
        assert!(ClientPermit::acquire(ClientAccess::Portal).is_err());
        drop(public);
        drop(portal);
        assert_eq!(ACTIVE_PUBLIC_CLIENTS.load(Ordering::Relaxed), 0);
        assert_eq!(ACTIVE_PORTAL_CLIENTS.load(Ordering::Relaxed), 0);

        let stem = format!(
            "td-portal-idle-limit-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let framebuffer_path = std::env::temp_dir().join(format!("{stem}.fb"));
        let framebuffer =
            Framebuffer::test_file(&framebuffer_path, 120, 80 + BAR_HEIGHT, 120 * 4).unwrap();
        let runtime = Arc::new(Mutex::new(Runtime::new(framebuffer)));
        let mut peers = Vec::new();
        let mut workers = Vec::new();
        for id in 1..=MAX_PORTAL_CLIENTS {
            let permit = ClientPermit::acquire(ClientAccess::Portal).unwrap();
            let (server, peer) = UnixStream::pair().unwrap();
            let timeout = Duration::from_millis(20);
            set_portal_read_timeout(&server, timeout).unwrap();
            assert_eq!(server.read_timeout().unwrap(), Some(timeout));
            assert_eq!(server.write_timeout().unwrap(), None);
            let worker_runtime = Arc::clone(&runtime);
            workers.push(thread::spawn(move || {
                let _permit = permit;
                serve_client_with_access(
                    server,
                    u64::try_from(id).unwrap(),
                    worker_runtime,
                    test_keymap(),
                    ClientAccess::Portal,
                    WriteDeadline::for_access(ClientAccess::Portal),
                )
            }));
            peers.push(peer);
        }
        assert!(ClientPermit::acquire(ClientAccess::Portal).is_err());
        for worker in workers {
            let error = worker.join().unwrap().unwrap_err();
            assert!(error.contains("inactivity timeout"), "{error}");
        }
        assert_eq!(ACTIVE_PORTAL_CLIENTS.load(Ordering::Relaxed), 0);
        let mut released = Vec::new();
        for _ in 0..MAX_PORTAL_CLIENTS {
            released.push(ClientPermit::acquire(ClientAccess::Portal).unwrap());
        }
        drop(released);
        drop(peers);
        fs::remove_file(framebuffer_path).unwrap();
    }

    #[test]
    fn message_builder_helper_is_not_vacuous() {
        let mut builder = wire::Builder::new();
        builder.u32(2);
        let message = request(1, 1, builder).unwrap();
        assert_eq!(message.object, 1);
        assert_eq!(message.opcode, 1);
    }

    #[test]
    fn an_axis_carries_its_source_and_notch_count_only_from_version_five() {
        use crate::pointer::{AxisStep, PointerAxis};
        // Decoded from the BYTES rather than read off the builder, so the
        // header the client will parse is what these assertions are about.
        let parse_message = |encoded: &Vec<u8>| {
            let mut bytes = encoded.clone();
            wire::take(&mut bytes).unwrap().unwrap()
        };
        let surface = SurfaceKey {
            client: 1,
            object: 9,
        };
        let event = PointerEvent::Axis {
            surface,
            time: 44,
            step: AxisStep {
                axis: PointerAxis::Vertical,
                value: -20,
                detents: -2,
            },
        };

        // Version 4 gets the axis and nothing else — even ASKED for the
        // source. `axis_source` and `axis_discrete` do not exist for it, and
        // sending one would be a message its object cannot decode.
        let four = pointer_messages(7, 4, None, &event, true).unwrap();
        assert_eq!(four.len(), 1);
        let axis = parse_message(four.first().unwrap());
        assert_eq!(axis.opcode, 4);
        let mut body = wire::Cursor::new(&axis.payload);
        assert_eq!(body.u32().unwrap(), 44);
        assert_eq!(body.u32().unwrap(), 0, "vertical is axis 0");
        assert_eq!(body.i32().unwrap(), -20 * 256, "the value is wl_fixed");
        body.finish().unwrap();

        // Version 5 gets all three when this is the frame's FIRST axis, and
        // the two qualifiers come first: a client reading them in order
        // learns what kind of scroll it is before it is handed a distance.
        let five = pointer_messages(7, 5, None, &event, true).unwrap();
        assert_eq!(five.len(), 3);
        let source = parse_message(five.first().unwrap());
        assert_eq!(source.opcode, 6);
        let mut body = wire::Cursor::new(&source.payload);
        assert_eq!(body.u32().unwrap(), 0, "the source is a wheel");
        body.finish().unwrap();

        let discrete = parse_message(five.get(1).unwrap());
        assert_eq!(discrete.opcode, 8);
        let mut body = wire::Cursor::new(&discrete.payload);
        assert_eq!(body.u32().unwrap(), 0);
        // Sign, not just magnitude: the protocol requires the discrete count
        // to agree with the value beside it, and a client that scrolled by
        // the notch count would go the wrong way on a disagreement.
        assert_eq!(body.i32().unwrap(), -2);
        body.finish().unwrap();
        assert_eq!(parse_message(five.get(2).unwrap()).opcode, 4);

        // Every other event is one message whatever the version, so the
        // branch above is the axis's alone.
        let motion = PointerEvent::Motion {
            time: 1,
            target: PointerTarget {
                surface,
                x: 0,
                y: 0,
            },
        };
        assert_eq!(
            pointer_messages(7, 5, None, &motion, true).unwrap().len(),
            1
        );
        assert_eq!(
            pointer_messages(7, 4, None, &motion, true).unwrap().len(),
            1
        );

        // A second axis in the same frame is asked for no source, and that is
        // the whole of the difference: the notch count still rides with it,
        // being one per axis rather than one per frame.
        let second = pointer_messages(7, 5, None, &event, false).unwrap();
        assert_eq!(second.len(), 2);
        assert_eq!(parse_message(second.first().unwrap()).opcode, 8);
        assert_eq!(parse_message(second.get(1).unwrap()).opcode, 4);

        // And version 8 would get no notch count at all — it is deprecated
        // there in favour of `axis_value120`. Unreachable while `wl_seat` is
        // advertised at 7, which the const assertion beside `SEAT_VERSION`
        // holds it to; asserted here because the encoder is what would send
        // it, and a bound only its caller respects is not one.
        let eight = pointer_messages(7, 8, None, &event, true).unwrap();
        assert_eq!(eight.len(), 2);
        assert_eq!(parse_message(eight.first().unwrap()).opcode, 6);
        assert_eq!(parse_message(eight.get(1).unwrap()).opcode, 4);
    }

    #[test]
    fn pointer_fixed_encoding_is_exact_and_checked() {
        assert_eq!(pointer_fixed(0).unwrap(), 0);
        assert_eq!(pointer_fixed(17).unwrap(), 17 * 256);
        assert_eq!(pointer_fixed(-9).unwrap(), -9 * 256);
        assert!(pointer_fixed(i32::MAX).is_err());
        assert!(pointer_fixed(i32::MIN).is_err());
    }
}
