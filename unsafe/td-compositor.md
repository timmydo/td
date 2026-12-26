# `td-compositor` — the software Wayland server

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

One `fstatfs(2)` (138) wrapper issues the call through the same
instruction, and the kernel writes its 120-byte result into fifteen
initialized native words. It has two readers. The status worker asks it
of an open directory for `/var/home` and reads the available block count
and fragment size to display free space. The dmabuf import
(`sys::is_dma_buf`, called from `dmabuf.rs` alone) asks it of a client's
`zwp_linux_buffer_params_v1` plane descriptor and reads only the first
word, the filesystem type, admitting the descriptor only when it is
`DMA_BUF_MAGIC` (0x444d4142), the pseudo filesystem every dma-buf's file
and nothing else lives on. That makes a memfd, regular file, pipe or
device node refusable before a buffer exists, and asking has no effect
on whatever the descriptor is: `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` sent to
an unknown driver would be that driver's request (DRM's dispatch ignores
the type byte and would run its own request number 2).

The `td-compositor` software Wayland server, whose one `syscall5` body
in `td-compositor/src/sys.rs` carries `recvmsg(2)` for wl_shm, clipboard
and demo-client keymap SCM_RIGHTS reception, `close(2)` for discarded
raw descriptors and owned clipboard endpoints, and `sendmsg(2)` for the
td-native demo client's wl_shm pool descriptor, the server's wl_keyboard
keymap descriptor, the transport selftest, and the copy helper's request
(`copier.rs`: the record in two sends, the dmabuf plane with the first
and the destination memfd with the second). Stable Rust exposes no
stable ancillary-data API. The bounded parser records the first content
or policy refusal, including an unsupported kind, invalid rights-payload
width, or negative descriptor, but continues over valid framing. Any
recognizable SCM_RIGHTS descriptors that the kernel already installed
are collected and closed before the receive is refused. A structural
framing error instead closes everything collected through the last
trusted boundary and returns immediately because later records cannot be
identified. That parser, the message headers and the receive and send
loops are `td-secret/src/scm.rs`, one safe file with td-portal's module
(`unsafe/td-portal.md`),
mounted beneath this `sys.rs` (staged at `secret/scm.rs` for the target
build). It names no syscall, number, flag or adoption: it reaches the
kernel only through this module's two pinned wrappers, `recvmsg` with
`MSG_CMSG_CLOEXEC` into a 1024-byte control buffer and `sendmsg` with no
flags (Rust ignores SIGPIPE, so a departed client is the EPIPE
`write_peer_disconnected` names). The `syscall5` body also carries
`getsockopt(2)` once per accepted private-portal connection, with level
fixed to `SOL_SOCKET=1`, option fixed to x86-64 `SO_PEERCRED=17`, and an
exact 12-byte `[u32; 3]` result. The wrapper refuses a different
returned length and exposes only the uid word; `server.rs` has one
pinned caller and accepts only portal UID 991 before allocating a
private client slot. The dedicated compositor admits the compiled human
UID 1000 on its public Wayland, control and readiness sockets, and on
public Wayland also the compiled live installer UID 990 and the
deployment's application UIDs, through one pinned `session.rs` caller of
the same peer-uid wrapper. For a public Wayland client that can own a
force-quit target, `quit_target.rs` reads the peer UID and calls the
fixed `SO_PEERPIDFD=77` wrapper. The kernel supplies a four-byte
descriptor, adopted through the received-descriptor wrapper. The peer
pidfd must still name the same live process after the compositor opens
its procfs directory. The private portal listener uses its separate
UID-991 check, not that human admission. These sockets use mode 0666
under compositor-owned directories; the credential check precedes
protocol reads, writes and slot admission. Host development uses private
mode-0600 sockets. Stable `std` exposes neither Unix peer credentials
nor a safe wrapper for this option. It also carries `fcntl(2)` with only
`F_GETFL=3` and `F_SETFL=4`: `conn.rs` temporarily adds x86-64
`O_NONBLOCK=0o4000` while the bounded clipboard writer drains one
destination, then restores the exact prior status word. This closes the
indefinite-write denial of service without holding a registry lock
across I/O; another command, caller, or flag is an amendment here. The
one other command is `F_ADD_SEALS=1033`, and the guard admits it only
with two arguments, each named once and passed by one caller.
`F_SEAL_SHRINK|F_SEAL_GROW|F_SEAL_SEAL` (0x2|0x4|0x1):
`sys::sealed_memfd` seals the copy helper's destination so neither it
nor the helper can resize it, and no seal can be added after; writing
stays open, since the helper's copy writes it. That set with
`F_SEAL_WRITE` (0x8): `sys::sealed_table` seals the dmabuf feedback's
format table once it has written the table by position, so no holder
of any descriptor to it, a client's writable reopen through
`/proc/self/fd` included, can change what every client reads; no
mapping of it exists for the write seal to refuse. The memfds
themselves are x86-64 `memfd_create(2)` (319) through the same
`syscall5` body, in one private `memfd` wrapper with the flags fixed to
`MFD_CLOEXEC|MFD_ALLOW_SEALING|MFD_NOEXEC_SEAL` (0x1|0x2|0x8, so a memfd
is never executable) and the name one of two static NUL-terminated
constants, `td-dmabuf-copy` and `td-dmabuf-formats`, each passed by its
one caller; the kernel installs the descriptor and returns its number,
which `ReceivedFd::adopt` and its one `into_file` take ownership of as
of one SCM_RIGHTS installed, before it is sized with `File::set_len` or
written, and sealed. Only `copier.rs` calls `sealed_memfd` and only
`dmabuf.rs` calls `sealed_table`. The helper cannot read seals (its
filter admits no `F_GET_SEALS`), and neither can td, so the sealing is
the compositor's obligation, which host tests check by growing,
shrinking and (the table) writing and reopening the result. The surface also carries `ioctl(2)`. The compositor owns no
terminal, and its allow-list refuses PTY requests like any other. Two
requests serve the ABSOLUTE pointer: `EVIOCGABS(ABS_X)`/`EVIOCGABS(ABS_Y)`
(0x80184540/0x80184541), reached only from `input.rs`. A tablet reports
a position in its own units, so mapping one to a screen needs the
device's declared range, and nothing but this ioctl reports it — `/sys`
carries which axes exist but not their bounds, and guessing would put
the pointer somewhere other than where the operator is pointing. It is
asked at open, and again only where an answer can have gone stale
without a report saying so — a tablet's recovery, which a `SYN_DROPPED`
and a button overflow both reach, since each discards a report this
crate never sees the axes of; the SPAN is a property of the device
rather than of any report, so nothing asks per frame. A device that
refuses it is relative, which is the ordinary case and not an error. It
carries out four of the six words: the two bounds; `value` — where the
axis IS at the moment it is asked, which is the only account of a
device's position before it has reported anything, and which the kernel
needs because it omits an axis whose value has not changed; and
`resolution`, the units per millimetre that scale a touchpad's finger
travel. The argument is pinned. `EVIOCGABS` copies `sizeof(struct
input_absinfo)` — 24 bytes, six `__s32` — through the pointer, and it
takes that length from the MINIMUM of the REQUEST NUMBER's own size
field and its own `sizeof`. Half of that is protective, and the half
that is not is the reason the two must be pinned TOGETHER: an oversized
number cannot make the copy longer, but a buffer shortened without the
number is 24 bytes written into less — an out-of-bounds kernel write
from code the compiler reads as safe. Both numbers encode that same 24
and a test checks it against `ABSINFO_WORDS`, so the two cannot drift
apart. The axis is named by an ENUM rather than by a number at the call
site, td-sh's `Disposition` shape: the two requests differ in one
nibble, and a caller free to compose one could compose a third. Its
buffer is an `[i32; 6]`, a layout the language guarantees, so its field
ORDER is a tested function — `value`, `minimum` and `maximum` are three
ADJACENT words of the same type, so an index off by one is a well-formed
position and range that maps every report to the wrong part of the
screen, with nothing observable to say so. Five requests serve DRM/KMS
DISCOVERY, reached only from `drm.rs` — a second disjoint module on this
surface, and not a widening of the pointer's. `DRM_IOCTL_VERSION`
(0xc0406400) asks which driver is behind a card node;
`DRM_IOCTL_MODE_GETRESOURCES` (0xc04064a0) asks what it has;
`DRM_IOCTL_MODE_GETCONNECTOR` (0xc05064a7) and
`DRM_IOCTL_MODE_GETENCODER` (0xc01464a6) ask about one connector and one
encoder. `applications/hardware-rendering.md`'s first step is a DRM/KMS
output backend, and these four are the half of it that only READS: none
of them modesets or allocates.

The fifth exists because "reads only" was not true of the OPEN.
`DRM_IOCTL_DROP_MASTER` (0x641f) writes nothing to a display; it gives
back authority this process is handed without asking for it.
`drm_master_open` in `drivers/gpu/drm/drm_auth.c` makes the first opener
of a PRIMARY node the DRM master whenever `dev->master` is NULL, and an
in-kernel client — fbcon, fbdev emulation — never sets it, so on a td
image the plain `open` of the selected card IS the acquisition. What
holding it costs: the framebuffer console keeps painting, because
`drm_fb_helper_fb_dirty` commits the damage whatever its vblank wait
does: it waits only on a CRTC showing the fbdev framebuffer, none while
another master's framebuffer is up, and ignores the `-EBUSY` that wait
returns under a foreign master (`drm_fb_helper.c:325-327`, `:339`); what
a foreign master actually blocks is any OTHER process becoming master
(`drm_auth.c:260`) plus the `setcmap` and `pan_display` fbdev ioctls
(`drm_fb_helper.c:953`, `:1337`). `open_card`, the one path that opens a
card, drops the mastership the open granted, and the confinement test
pins the DROP rather than the absence of the SET. The one place
mastership is TAKEN is then the backend's explicit `SET_MASTER`.

Three requests serve the MAPPING. `MODE_CREATE_DUMB` (0xc02064b2),
`MODE_MAP_DUMB` (0xc01064b3) and `MODE_DESTROY_DUMB` (0xc00464b4)
allocate a scanout-sized buffer, report the offset to map it at, and
free it. They are what makes `mmap` unavoidable and the mapping class
below real.

Four requests hold MASTERSHIP and FRAMEBUFFERS. `SET_MASTER` (0x641e) is
the authority for every commit: opening a primary node already grants
mastership when `dev->master` is NULL and `open_card` gives it straight
back, so `open_kms` re-takes it deliberately and holds it for the KMS
backend's life; the backend's teardown gives it back with `DROP_MASTER`
after restoring the CRTC. `MODE_GETCRTC` (0xc06864a1) reads one CRTC's
mode, framebuffer and position into the 104-byte `drm_mode_crtc`: the
state the restore puts back, and the read-back that confirms a modeset.
`MODE_ADDFB2` (0xc06864b8) registers a buffer as a scanout framebuffer and
`MODE_RMFB` (0xc00464af) unregisters one, and `RMFB`'s size field is 4
rather than a struct's because it takes a bare `unsigned int`.

Three requests COMMIT, and this is the group that CHANGES WHAT IS ON
SCREEN (applications/hardware-rendering.md, "Atomic KMS and planes").

- `MODE_ATOMIC` (0xc038_64bc, 56-byte `drm_mode_atomic`) applies a set of
  object properties at once. Its flags come from a three-armed
  `AtomicMode` enum: `Modeset`, a blocking commit with `ALLOW_MODESET`,
  for the first lit state, a wake, a stalled frame's recovery, off and
  the restore; `Flip`, a nonblocking commit with `PAGE_FLIP_EVENT`, for
  each frame and each cursor change committed alone; and `Test`,
  `TEST_ONLY` alone, which tests the cursor image and, on amdgpu,
  the cursor together with the compositor's spare dumb buffer on a
  cleared overlay plane. The offscreen diagnostic worker also tests
  the primary plane with each of two private amdgpu GEM objects using its
  saved framebuffer property and `Test` alone. No caller composes another flag, so
  `PAGE_FLIP_ASYNC` arrives by amendment. The kernel only READS the three arrays and the
  per-object counts it points at, and it reads as many properties as the
  counts add up to: `AtomicRequest` holds all four in fixed storage (32
  objects, 128 properties), adds to them only through `set`, which keeps
  an object's properties together and its count in step, and the wrapper
  refuses a request whose counts do not add up to its properties before
  it is issued. `reserved` is zero; the kernel refuses anything else.
- `MODE_CREATEPROPBLOB` (0xc010_64bd, 16-byte `drm_mode_create_blob`)
  copies one 68-byte `drm_mode_modeinfo` into a blob a CRTC's `MODE_ID`
  names. Its length is `size_of::<DrmModeInfo>()`, which the size test
  pins at 68, the one length `MODE_ID` accepts.
- `MODE_DESTROYPROPBLOB` (0xc004_64be, 4-byte `drm_mode_destroy_blob`)
  releases a blob this descriptor created; a commit that named it keeps
  its own reference. Only the blob guard's `Drop` issues it.

`MODE_ATOMIC` is `DRM_MASTER` (`drm_ioctl.c:714`); the blob requests are
not. They issue through the quiet loop and report a `Copy` `DrmFailure`.
The struct size and field-offset tests pin all three against the request
numbers and the kernel's byte counts: 56, 16 and 4. Pure functions build
every commit's property list, and host tests pin each object by object:
the lit state (mode blob, `ACTIVE`, the connector's `CRTC_ID`, the primary
plane's framebuffer, CRTC and both rectangles, the cursor plane as
staged, other routed connectors detached and overlays off), a frame (the
primary plane's `FB_ID`, and the cursor plane's placement and hotspot or
its clear when it changes), off, and the restore.

Once the backend's framebuffer is on the primary plane, the fbdev console's
damage stops reaching the screen: `drm_atomic_helper_dirtyfb` skips every
plane whose current framebuffer is not the one being damaged
(`drm_damage_helper.c:168`), so the console commits its updates to a buffer
nothing scans out. That is the accepted cost of driving the card; the serial
console is the recovery path, and `drm_lastclose` restores fbcon when the
compositor's descriptors close.

Boot evidence is the compositor's own `TD-COMPOSITOR-KMS-READY` and
`TD-COMPOSITOR-FLIP-OK` lines.

A frame's commit carries a `u64` `user_data` that comes back in its
completion event, so a frame is SELF-IDENTIFYING: a caller with two frames
in flight can tell which one completed without keeping a side table and
without assuming completions arrive in the order frames were queued.
`FrameId` is the newtype that keeps that identity from being a bare
integer.

Reading those completions adds NO syscall surface. They arrive on the card
descriptor as ordinary readable bytes, so `File`'s own `read` serves: the
backend blocks in it on a `dup` of the card from a thread of its own, and no
`fcntl` touches the card. The parser is byte-at-a-time through `get` rather
than a cast over the buffer: the bytes come from a `Vec<u8>` with no alignment
guarantee, an
event shorter than its header must be refused rather than advanced past, and
an event type this build has never heard of is stepped over by the length it
declared rather than by any assumption here.

The plane-discovery six READ, but for the capability that opens atomic
commits (applications/hardware-rendering.md, "Atomic KMS and planes").

**The requests.**

- `SET_CLIENT_CAP` (0x4010_640d, 16-byte `drm_set_client_cap`) sets
  `ATOMIC` (3), which also lists primary and cursor planes, and
  `CURSOR_PLANE_HOTSPOT` (6), without which a virtual driver hides its
  cursor plane from an atomic client, each to 1 and nothing else. The
  capability comes from a two-armed `ClientCap` enum. A driver without
  atomic refuses the first, which fails the start; every driver but a
  virtual one refuses the second, which changes nothing.
- `GETPLANERESOURCES` (0xc010_64b5) lists plane ids.
- `GETPLANE` (0xc020_64b6) reads one plane's current CRTC, CRTC mask and
  formats.
- `OBJ_GETPROPERTIES` (0xc020_64b9) reads an object's property ids and
  values. The object type comes from a `DrmObject` arm, `Crtc`,
  `Connector` or `Plane`, so an id is never read as another kind of
  object.
- `GETPROPERTY` (0xc040_64aa) reads a property's name, flags and values.
  It never reads enum names.
- `GETPROPBLOB` (0xc010_64ac) reads a blob such as `IN_FORMATS`. The
  kernel copies a blob only when offered exactly its length, so it is
  asked the length first.

**Struct sizes.** Two of the structs carry an explicit trailing `pad`
word, so the 16 and 32 bytes the kernel copies are all initialized
fields. The size tests pin all six against the request numbers and
against the kernel's own byte counts: 16, 16, 32, 32, 64 and 16.

**Storage.** Discovery offers fixed caller storage: 64 plane ids, 128
formats, 64 properties, 16 values and a 16 KiB blob. Every count the
kernel reads is derived from the same slice whose address it writes
through, and a confinement test pins each such pairing.

**What the kernel copies.**

- Plane ids, property ids and values, and a property's values are
  copied up to the count offered, and the full count is reported.
- A plane's formats are copied all or nothing.
- A blob is copied only at exactly its length.

So nothing is written past the storage. A plane or property list past
it is refused, never truncated. A property whose value list is longer
is reported with its full count, and its values are not read. Only
`zpos`'s two bounds are ever consumed. The property ids an atomic
commit sets are matched by whole name.

**Errors.** These wrappers report a `Copy` `DrmFailure` rather than a
`String`, so their own diagnostics allocate nothing
(td-alloc/DESIGN.md). They issue through `drm_ioctl_quiet`, the same
bounded retry as `drm_ioctl`, which reaches the one allow-list through
`ioctl_checked`. That guard formats a string only when it refuses, and
it cannot refuse a rostered constant on an open card.

**Fatal only for the commit.** A card that will not describe its
planes, or whose CRTC has no primary plane free for it with every
property a commit sets, fails the start: an atomic commit has nothing
else to name. An unreadable `IN_FORMATS` blob costs only that plane's
pair count and its linear format tags.

The pointer rides the driven CRTC's cursor plane on the plane's own
properties, in the atomic commits above (td-compositor/DESIGN.md, "The
pointer on the cursor plane"). One more request serves it:

- `GET_CAP` (0xc010_640c, 16-byte `drm_get_cap`) reads the plane's
  width or height. The capability comes from a two-armed `CursorCap`
  enum, so no other capability can be read. The kernel answers 64 for a
  driver that never set a size, so the plane's presence is read from
  discovery instead. It issues through the quiet loop and reports a
  `Copy` `DrmFailure`; the size and field-offset test pins its 16 bytes.

The cursor images are dumb buffers this crate created, mapped as the
scanout buffers are and registered with `ADDFB2` as ARGB8888, the format
chosen by a two-armed `FbFormat` enum. A refusal is never fatal: at open
the KMS marker's `cursor=` field says why the plane is unused, and later
a commit that carried a refused cursor change is retried without it and
the pointer goes back into the frame. The modeset and the restore clear
the plane in their own commits.

The compositor issues `DRM_IOCTL_AMDGPU_CTX` (0xc010_6442) through
`drm_ioctl_quiet` only on the KMS card whose `DRM_IOCTL_VERSION` named
amdgpu. The command number is driver-specific. Linux 7.3.11's
`include/uapi/drm/amdgpu_drm.h` defines the 16-byte union. It is four
initialized native u32 words aligned to eight bytes, with no pointers.
The three `AmdgpuCtx` variants set op 1 (allocate), 3 (query state) or
4 (query flags), flags and priority zero, and word 2 the context id
for queries, zero for allocation. Allocation returns word 0, including
a valid id of zero. The first query reads reset status in word 3 and
the second reads the low flags in word 0. One context monitors resets.
The live renderer allocates a separate submission context. Both
belong to this DRM file until last close
(`amdgpu_kms.c`, `amdgpu_ctx_mgr_fini`). Tests pin the driver check,
request number, storage, input words, result fields and call sites.

The offscreen worker and live renderer allocate private compute
objects on that same card after reset context admission. Each issues
`DRM_IOCTL_AMDGPU_GEM_CREATE` (0xc020_6440) with the 32-byte union
from that header. Four initialized u64 words give the page-rounded
size (one page through 64 MiB), 4096 alignment, domain GTT (2) and
CPU access required plus GTT USWC (1 | 4). Linux 7.3.11's
`amdgpu_display_supported_domains` requires USWC for GTT scanout.
The handle is the first u32 on x86-64. The worker's test objects
remain unmapped. Each guard owns a fresh handle,
attempts `MODE_RMFB` if registered, then `DRM_IOCTL_GEM_CLOSE`
(0x4008_6409, `drm.h`, two u32 words for the handle and zero pad).
Both handle operations use `ioctl_checked` directly, once each, so an
ambiguous result cannot replay a mutation on the shared descriptor.
Failed cleanup can leave a resource until the card's last close.

For a new private snapshot only, issue DRM_IOCTL_PRIME_HANDLE_TO_FD
(0xc00c642d, drm.h) once with three u32 words, the new handle,
DRM_CLOEXEC | DRM_RDWR and an invalid fd. Adopt the returned fd exactly
once via ReceivedFd. The confined worker writes only an exclusive
spare. For repair it may also receive a duplicate of the completed
front of the same surface as its source. The duplicate retains the
export's file mode. The worker binds this source read-only on the
GPU, never maps it on the CPU, and retires both imports before the
client copy. The job owns the duplicate and a second reference to the
slot reservation independently of surface teardown. Never export a
framebuffer, staging, or the card itself.

Five further amdgpu requests use `compute_ioctl` on this card only.
It checks the encoded operand size against the initialized u64 array
and issues exactly once. The same Linux UAPI header defines each.

- `INFO` (0x4020_6445) takes 32 bytes for hardware IP info query 2,
  compute instance zero. Only a 40-byte local output array receives
  the answer. Require GC 11.0.1, compute ring zero and start and length
  alignments dividing 256.
- `GEM_MMAP` (0xc008_6441) exchanges one 8-byte handle and zero pad
  for a nonzero page-aligned offset. Use the allocation's own length.
- `GEM_VA` (0x4040_6448) maps only, without replacement. The 64-byte
  operand names one handle, operation 1 and the fixed permissions,
  address, offset and length with all extension fields zero. At 8 GiB
  map two pages read/execute for the fixed shaders and IB. Immediately
  above, map the rest of the same object read-only for up to 32 MiB of
  copied input. Map two separate objects of up to 16 MiB each at 64 and
  96 MiB above the base, read/write. At 128, 160, 192 and 224 MiB above
  the base allow one private read-only snapshot each up to 16 MiB.
  No pixel mapping is executable.
  The diagnostic at 4 GiB cannot replace these mappings.
- `CS` (0xc018_6444) has a 24-byte operand naming two stack-resident
  chunks. BO_HANDLES has a 24-byte list of two to six distinct 8-byte
  entries, staging, the selected output and up to four completed private
  snapshots at priority zero. IB has one 32-byte
  descriptor for the second page at compute instance and ring zero,
  EMIT_MEM_SYNC and a nonempty 256-byte multiple up to 4096 bytes.
  The headers, pointer array, entries and descriptors remain live
  for the call. Only `td_gpu` encodes the programs and dispatches.
- `WAIT_CS` (0xc020_6449) takes 32 bytes with the exact sequence,
  zero timeout, compute ring and instance zero and the live context.
  A healthy QUERY_STATE2 and a zero completion status are required
  before CPU access or display. Ambiguous work retains its objects
  and mappings through teardown. No client descriptors are submitted.

`MODE_SETPLANE`, and the legacy `MODE_SETCRTC`, `MODE_PAGE_FLIP`,
`MODE_CURSOR` and `MODE_CURSOR2`, hold the ABSENT role: a request named
"not ours" after it is admitted asserts nothing while still passing, so
the stand-in moves when one is rostered. The confinement test refuses
each one's declaration and number in the shipped source, and the
allow-list test proves each is refused.

Every rostered DRM request is pinned for `EVIOCGABS`'s reason, arriving at it
a third way.
`_IOC` packs the argument's SIZE into bits 16..30 of a request number, and the
kernel copies exactly that many bytes through the pointer, so each number
states the layout of the struct it is issued with: a Rust `#[repr(C)]` that
drifts from its request is an out-of-bounds kernel write through code the
compiler reads as safe. A test extracts that size field from each of the four
and compares it to `size_of` of the struct, and a second test writes out the
kernel's own byte counts — 64, 64, 80 and 20 for Linux 7.3.11 on x86-64 —
rather than deriving them from the request numbers, because deriving them
would let both sides move together. `DrmModeInfo` is pinned at 68 bytes in
that second test for a reason no request number can express: it is never an
ioctl argument but the ELEMENT of the array `modes_ptr` points at, so its size
is the kernel's copy STRIDE, and a drift there walks a 68-byte record across a
differently-sized slot.

Two properties of these four are unlike the evdev requests. They are issued
through a SECOND entry point, `drm_ioctl`, which retries `EINTR` and `EAGAIN`
up to a bounded count: `drm_ioctl` in the kernel takes the mode-config lock with
`mutex_lock_interruptible`, so a restart is an ordinary answer rather than a
failure, which is why libdrm's own `drmIoctl` is a loop. Bounded rather than
unbounded, because a device answering `EAGAIN` forever is a broken device and a
compositor that hangs in discovery never gets to say so. That second entry
point shares the ONE allow-list — it calls the same `ioctl_checked` — so the
roster remains one list rather than two. And three of the four are two-call
requests, where the first asks a COUNT and the second offers buffers sized from
it: a count read from the device is then used as an allocation length, so each
is checked against a ceiling (64 objects of a kind, 256 modes) before anything
is allocated from it, and a fill reporting more than it was given is retried
rather than believed, since the kernel copies a connector's mode and encoder
arrays all-or-nothing.

The request roster is enforced in code, not only in a test — one
allow-list refuses anything outside the thirty-five before any entry
point issues the syscall. Received Wayland descriptors preserve the
exact open-file description installed by SCM_RIGHTS. Reopening a regular
file checks inode permissions again and can fail across the
compositor/human UID boundary even though the receiver owns a valid
descriptor. `sys::take_received` consumes that number through the
`ReceivedFd` owner and its one `into_file` conversion. The conversion's
scoped allow calls `File::from_raw_fd`; `ManuallyDrop` suppresses the
raw owner's close after File assumes sole ownership. The source-pinned
consumers are `conn.rs` for keymaps, `server.rs` for SHM pools, and
`client.rs` for the shipped descriptor selftest. Each removes the number
from its raw disposal queue before adoption and uses positional reads,
preserving shared offsets. Server-routed clipboard endpoints retain an
opaque `TransferEndpoint` File owner, consuming their received
descriptor through the same pinned `ReceivedFd::into_file` conversion in
`server.rs`. A VM export can supply a native owned Unix socket endpoint
without raw adoption; an imported selection consumes its destination
File in the bounded clipboard writer. The compositor's own clients adopt
no selection endpoint. No registry or runtime lock spans endpoint I/O.
The VM worker may call exactly the bounded `conn::write_clipboard`
helper; its source pin refuses every other reach into that Wayland
transport module. Deliberately NOT in that surface: framebuffer and
evdev READING (ordinary files — every input REPORT td acts on arrives as
bytes off a `File`; the one thing that does not is the POSITION a resync
reads, since `EVIOCGABS` answers `value` beside the bounds and a
tablet's recovery frame publishes it, which is a cursor move that came
through this surface rather than through a file; a touchpad's recovery
publishes nothing, and its `resolution` scales how far a finger moves
the cursor), Unix socket setup and byte I/O (`std`), mmap beyond the
owned GEM mappings below (wl_shm pixels are copied with `FileExt`), device
ownership (safe `td-seatd`), or any terminal control: the compositor
starts processes only through `Command`. Nor, on the evdev side:
`EVIOCGABS` for any axis but X and Y (a pressure or tilt axis is not a
place on a screen, and the request number is composed from the axis, so
serving one would mean composing them);
`EVIOCGBIT`/`EVIOCGNAME`/`EVIOCGPROP` (which axes a device HAS is
answered by whether `EVIOCGABS` reports a SPAN — the call itself
succeeds for every axis on a device that has an absinfo table at all,
zeroed where it has none — its name by `/sys`, and whether it is a
touchpad by the `properties` and `capabilities/key` bitmaps `/sys`
prints); and `EVIOCGRAB`, which would take a device away from everything
else on the machine. The kernel's text console does get the same keys;
td-init keeps its echo off instead (`unsafe/td-init.md`), since a grab
that outlived a crash would leave a keyboard nothing can type on.
`td-compositor/DESIGN.md` is the
normative UI-stack specification. Its confinement tests pin the allow
count, assembly body, syscall numbers, callers, and absence of unsafe
from every other module; adding another syscall or scoped allow is an
amendment there AND here. The syscall families are pinned to their
modules: transport to `client.rs`/`conn.rs`/`server.rs` and, for the
copy helper's request alone, `copier.rs`, absolute axis
queries and evdev clock selection to `input.rs`, peer authentication to
`server.rs` and `session.rs`, DRM to `drm.rs`, the dmabuf fence export to
`server.rs`, the copy destination's memfd to `copier.rs`, the dmabuf
format table's memfd and the import's dma-buf test to `dmabuf.rs`,
`poll` to
`fence.rs` (which also makes its wake pipe
non-blocking, the one module beside `conn.rs` to reach that wrapper), and
the monotonic cutoff
to `runtime.rs`. The runtime has two total `sys::` references to the
same monotonic-clock wrapper: one after ordinary-screen restoration and
one after complete trusted-prompt presentation. Session policy has one
pinned peer-UID reference. No other module may reach a syscall wrapper,
but for sys.rs's own child `scm.rs`, whose one pinned import reaches
only `recvmsg`, `sendmsg`, `close_raw`, `raw_errno` and
`CONTROL_CAPACITY`. `conn.rs` is the demo client's transport; the
descriptor queue is intrinsic to that connection. A `Connection` is
crate-visible, though, so a module could reach `sendmsg`/`recvmsg`
through one without ever spelling `sys::` — which is all the caller scan
looks for. The transport's USERS are therefore pinned by that same test
to `client.rs` and `conn.rs`, and a module joining that roster is an
amendment here, as a new caller is. The demo client's keymap descriptor
is claimed with `Connection::take_fd` and validated by
`conn::verify_keymap`, both in the module the roster names.

## The mapping class

The DRM/KMS output backend (`applications/hardware-rendering.md`) cannot
keep the no-mmap property — a dumb buffer has no `write(2)` path, so
pixels enter through a mapping of the card descriptor.

It is a separate CLASS rather than one more syscall on an existing one.
Every other surface on the roster is a syscall-instruction one-shot: the
unsafe begins at the instruction and ends when it returns, and what
returns is a number that safe code then owns. td-profiler's perf ring
(`unsafe/td-profiler.md`) and td-dmabuf-copy's dmabuf reader
(`unsafe/td-dmabuf-copy.md`) are the
other rostered mappings and neither is this shape — each copies
bytes out before they leave the module, so no pointer and no borrowed
region escapes `sys.rs`, which is exactly why "owns the pointer accesses
into the mapping" is enough to describe them. A scanout target
inverts that. The mapping IS the destination: the renderer writes pixels
INTO it, so a slice over kernel-owned memory must cross a module
boundary and stay valid while the frame is drawn. Neither "one
instruction" nor "nothing escapes the module" covers a lifetime-carrying
mapping, and a class nobody named is a class somebody adds quietly.

- `mmap(2)` and `munmap(2)` are on this surface. `mmap` is issued
  from `map_owned` as a `PROT_READ | PROT_WRITE`, `MAP_SHARED`
  mapping of one owned card descriptor at the offset
  `DRM_IOCTL_MODE_MAP_DUMB` reported for a buffer this crate created
  with `DRM_IOCTL_MODE_CREATE_DUMB`, or the private amdgpu GEM offset
  described above. `munmap` receives only the owned
  pair, from `Drop`. That is td-profiler's pinning, for td-profiler's
  reason. The protection and visibility are constants, not parameters,
  so this maps only private display and staging storage.
- `MappedRegion` owns the pair. Its `length` is the length `mmap` was
  called with, held in the type rather than recomputed at each use; both
  come from the single construction site, so there is no second path on
  which they could disagree. A length that can drift from its mapping is
  an out-of-bounds write the compiler reads as safe — the `EVIOCGABS`
  buffer's failure mode, one layer up, and the reason that request
  number and `ABSINFO_WORDS` are pinned together.
- `Drop` unmaps and nothing else does. The type is neither `Clone` nor
  `Copy`: the region's lifetime is the value's, which is the property
  its name claims.
- `bytes_mut` lends a slice and no pointer escapes, and the borrow
  cannot outlive the guard — the `ReceivedFd` and `BorrowedFd` guard
  style this section uses for descriptors, applied to bytes instead. It
  is the crate's ONE `core::slice::from_raw_parts_mut`, and the
  confinement test pins that count. The single `from_raw_parts` in
  `bytes` lends completed scanout for the same lifetime. The runtime
  owns all access. No CPU borrow of writable output survives submission
  or starts before retirement. A completed snapshot used as read-only
  input may also be read by the CPU during a late display job. Its
  registration stays pinned and no writer can reuse it until retirement.
  Sequentially consistent
  fences order WC writes before GPU submission and KMS presentation.
- Confinement tests pin the allow count, both syscall numbers, the
  single owning module, the single construction site, and the length.
  `drm.rs` is pinned as naming neither `SYS_MMAP`, `SYS_MUNMAP` nor
  `from_raw_parts`.
- A client dmabuf is never mapped here. A client still owns its
  memory, can fault a reader with `SIGBUS`, and can hold
  `DMA_BUF_IOCTL_SYNC` without a bound. The copy helper that
  `applications/hardware-rendering.md` specifies therefore maps it, and
  owns that unsafe shape in its own roster entry. This crate's other
  dmabuf imports (`PRIME_FD_TO_HANDLE`) will be
  value-pinned `ioctl` requests,
  not a widening of the entry point. They are listed there so the count
  is right when they arrive rather than discovered in a diff.

The class also carries an allowance rather than a body: `unsafe impl
Send for MappedRegion`. The backend is owned by the compositor's
runtime, which crosses threads behind its lock, and a raw pointer field
makes the region `!Send` by default. It is sound for the reasons the
region type already holds. It is the sole owner of one process-wide
mapping that is not tied to a thread. Its bytes are reached only through
borrows of the guard, so moving the owner moves the only way in.
`munmap` from any thread unmaps the same pair. The confinement test
pins the impl by its exact text and the allowance count at seven.
Only the SnapshotMapping wrapper adds Sync. Shared surfaces expose
immutable bytes after a confirmed worker fence and context check.
The next writer holds the spare exclusively, outside the scene, with
no pending display reads. Failed writes are never published. Each
buffer has its own guard.

`mmap(2)` takes six arguments and the `syscall5` body five, so
`syscall6` is a second `core::arch::asm!` body rather than a widened
first, which would append a zero at every call site this crate's tests
pin by exact text. `ScanoutBuffer` releases in a deliberate ORDER — the
region unmaps, then the framebuffer is unregistered and the GEM handle
freed — expressed as field declaration order with no `Drop` of its own,
because a type's own destructor runs BEFORE its fields are dropped and
writing the release there would invert exactly the order it is meant to
guarantee. A confinement test pins both halves.

That ordering is hygiene, not a kernel requirement: `drm_gem_mmap_obj`
takes its own reference for the mapping
(`drivers/gpu/drm/drm_gem.c:1237`, "Take a ref for this mapping of the
object ... cleaned up by the corresponding vm_close"), while
`MODE_DESTROY_DUMB` is `drm_gem_handle_delete` and drops only the
handle's reference. Closing the handle while mapped leaves the mapping
valid, which is what libdrm and Mesa do routinely, and
`MappedRegion::drop` never touches the handle in any case. The order is
kept because releasing in the order things were acquired is worth having
by default; it is recorded as a preference so a later reader does not
build on it as a constraint.

Refusing `mmap` forever is the one way td could paint itself out of
hardware rendering.

The fence waiter (`fence.rs`) issues x86-64 `poll(2)` (7) through the same
`syscall5` body, over a caller's slice of `PollFd`, the kernel's 8-byte
`struct pollfd` (`#[repr(C)]` `i32` descriptor, `i16` events, `i16`
revents), each for `POLLIN` only, with the slice's own length and a
millisecond timeout. The kernel writes only the `revents` fields inside
that slice. Every descriptor in it is one the waiter keeps alive for the
call: its wake pipe, and an `Arc` clone of each held commit's sync file.
An interrupted poll answers zero. `fence::signalled` asks one sync file
with a zero timeout. The compute tests also poll a fresh sync file
with zero timeout and require POLLIN alone for a read. The copy worker
polls the job's held plane directly with zero timeout and requires
POLLIN alone before requesting GPU access.

Commit and the pre-submission check export a client dmabuf's fences
with
`DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (0xc008_6202), through `ioctl_checked`
on the dmabuf's own plane descriptor, with an 8-byte
`dma_buf_export_sync_file` (`u32` flags fixed to `DMA_BUF_SYNC_READ`, `i32`
descriptor out). The kernel installs the sync file and writes its number
into the operand; `ReceivedFd::adopt` and its one `into_file` take
ownership of it exactly as of a descriptor SCM_RIGHTS installed, so it is
closed once. Only `server.rs` calls the export, and only on a plane the
import admitted as a dma-buf. On a host the only descriptors a test has
are not dma-bufs, so host tests reach its refusal alone, and the import's
dma-buf admission likewise only its refusal; the success of both needs a
real dma-buf, which the dmabuf boot check, `native-boot-dmabuf`, offers
with vgem's buffers (`applications/hardware-rendering.md`, "Testing").

The trusted evdev profile selects `CLOCK_MONOTONIC` with the additional
`EVIOCSCLOCKID` request `0x400445a0`. Its operand is one live four-byte
`i32`, fixed to clock ID 1; no caller supplies a clock or a request. At
startup a refusal is fatal before that reader starts. A node the hotplug
poll admits later (td-compositor/DESIGN.md, "Input hotplug") is dropped
on `ENODEV`, left a candidate on `EINTR` and otherwise retired, and its
reader is not started. The compositor's `clock_gettime(2)` (syscall 228
on x86-64) uses the same fixed clock and a live 16-byte `[i64; 2]`
timespec. It validates the seconds/nanoseconds ranges and returns
nonwrapping nanoseconds. Both operations use the shared syscall body and
no scoped allow of their own. Source confinement pins the clock, operand
widths, request, syscall, and caller modules. Input selects the clock;
runtime orders its cutoff sample after ordinary-screen restoration,
exercised by its transition tests. The presentation sample bounds a disk
installation's Enter confirmation and every elevation's approving Enter,
an update's included: only a later physical evdev timestamp can confirm
the still-visible exact request.
