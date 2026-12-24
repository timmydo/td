# Hardware rendering

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

td's own processes never load Mesa. An application's GL, Vulkan and
VA-API drivers come from its runtime's GL extension, inside its jail.
The compositor reaches the GPU only through code td writes:

1. a DRM/KMS output backend: atomic modeset, page-flip vsync and
   planes;
2. `zwp_linux_dmabuf_v1` import, so a client's GPU-rendered buffers
   reach the compositor without a copy through shm;
3. a CPU composition path, in which a separate copy helper reads linear
   client buffers so that the compositor still never maps client memory;
4. direct scanout and overlay planes, which composite in the display
   engine;
5. `td-gpu`, a td-written GPU backend that composites with hand-assembled
   compute kernels submitted through amdgpu.

The CPU path is permanent. It serves every GPU td has no backend for,
td-vmm, a GPU reset, and a desktop with no network or no Flathub.

**The compositor never waits on a client.** A GPU buffer becomes
eligible for display only when its fence has signalled. A fence-waiter
thread observes that and delivers it to the runtime, the way flip
completions are delivered. Until then, the surface keeps showing what it
showed before ("Accepting GPU buffers").

## Decisions

The maintainer made these decisions, for these reasons:

- **td writes its GPU backend itself, without Mesa.** This reverses the
  earlier rule that td would not write a userspace driver stack ("I
  don't want to be afraid of writing anything"). A compositor needs a
  few fixed kernels, not a shader compiler. Mesa inside the compositor
  was refused because the compositor is DRM master, sees every window
  and every input event, and hosts principle 7's trusted path. A
  confined Mesa helper was refused because it would put foreign code in
  the system tier and make accelerated display depend on Flathub.
- **Planes and CPU composition land first; `td-gpu` follows.** The
  fallback is needed regardless, and planes alone carry fullscreen
  video.
- **Free codecs only.** Clients get `GL.default//25.08`, not
  `25.08-extra`, and `codecs-extra` is not admitted. Hardware decode
  covers AV1 and VP9 (and Mesa's other free decoders). Firefox's jail
  has no H.264 or HEVC decoder, in hardware or in software.
- **Two machines are the acceptance targets**: the ThinkPad T14s Gen 4
  AMD and the Framework Desktop ("Targets and acceptance").

- **Browser grants may ship before GPU memory is bounded.** On both
  targets the GPU's memory is ordinary system RAM, and the jail's memory
  cap does not bound all of it ("Device memory").
  - The exception covers Firefox and the packaged td-web browser only.
  - Recheck the pinned kernel's accounting before extending the grant.
  - Every other application's grant waits for a bound.

## Targets and acceptance

| | ThinkPad T14s Gen 4 AMD | Framework Desktop |
|---|---|---|
| APU | Ryzen 7 PRO 7840U (Phoenix) | Ryzen AI Max+ 395 (Strix Halo) |
| graphics | Radeon 780M, GC 11.0.1, gfx1103 | Radeon 8060S, GC 11.5.1, gfx1151 |
| display | DCN 3.1.4: 4 pipes, 2 overlay planes | DCN 3.5.1: 4 pipes, 3 overlay planes |
| video | VCN 4.0.2 | VCN 4.0.6, two instances |
| output | 1920x1200 eDP | external DP/HDMI |

Both machines already run amdgpu and Display Core built into the kernel,
with their firmware pinned in `recipes/src/recipes/device-firmware.rs`.
A large or high-refresh external output can need ODM combine. ODM
combine spends pipes that would otherwise carry overlays, so the
Framework's usable plane count depends on its monitors.

The landing that claims each item records the evidence for both machines
in its commit message:

- **Hardware WebRender.** Firefox's `about:support` reports WebRender,
  not WebRender (Software). `DMABUF` and `HARDWARE_VIDEO_DECODING` are
  available, and the driver is Mesa radeonsi.
- **Hardware decode.** While YouTube plays VP9 and AV1, the card's
  `vcn_busy_percent` is non-zero.
- **Smooth fullscreen video.** Fullscreen YouTube at 1080p60 drops under
  1% of frames over 60 s, by Firefox's own count. The instance's
  `cpu.stat` `nr_throttled` does not grow during that playback.
- **Direct scanout.** Fullscreen playback is on a plane. The compositor's
  readiness evidence says so, and its CPU time during playback is
  recorded.
- **Smooth windowed video.** The same dropped-frame bound holds for
  windowed playback at each machine's native resolution. This is claimed
  only by the path that meets it: CPU composition if the measurement
  allows, `td-gpu` otherwise.
- **Denied path.** Without the grant, or on a machine the grant does not
  cover, the jail has no `/dev/dri` and Firefox runs Software WebRender
  as it does today.
- **Trusted drawing.** The status bar, trusted prompts and the attention
  screen draw correctly over an accelerated fullscreen client.
- **Hostile client.** None of these leaves the compositor or the trusted
  drawing unresponsive, and none goes unrefused where the rules refuse
  it:
  - a test client that offers a memfd where a dmabuf belongs (refused at
    import);
  - a fence that never signals;
  - a client that renders into a buffer again after committing it.

  The VM checks this through `native-boot-dmabuf` ("Testing"), and each
  later increment that adds a placement claims it again.

## The software-phase seams

Direct scanout alone is not enough. On a tiled desktop, surfaces overlap, KMS has a bounded number of planes, and a
plane may not scale or crop a given format — so somebody composites.
And a client cannot be told through `zwp_linux_dmabuf_v1` that its buffer
is acceptable *only while fullscreen*: once a format and modifier are
advertised, they must be handled in ordinary placement. **Therefore do
not advertise dmabuf until a reliable linear-mapping CPU composition
fallback exists.**

**The honest toll is `mmap`.** The current stack's no-mmap property —
client pixels copied out of pools with `FileExt::read_exact_at`, the
device written with `seek`+`write_all` — does not survive KMS. A dumb
buffer has no `write(2)` path; pixels enter through `mmap` of the card
fd. A client dmabuf that must be CPU-read is `mmap` plus
`DMA_BUF_IOCTL_SYNC`, done in the copy helper rather than in the
compositor ("CPU composition of GPU buffers"), because the client still
owns that memory. A mapping of memory the compositor owns is a **class**
of its own in `UNSAFE.md`: not
another syscall-instruction one-shot but a *lifetime-carrying mapping*.
`unsafe/td-compositor.md`'s mapping-class subsection budgets a mapped-region
abstraction with a pinned length, a `Drop`-based unmap, a lent slice
rather than an escaping pointer, and confinement tests in the
`BorrowedFd` guard style. Refusing `mmap` forever is the one way td
could actually paint itself into this corner.

What to change now, while it is cheap — and nothing more:

| today | change |
|---|---|
| a surface owns copied XRGB pixels | store a buffer abstraction; copied pixels become one variant (`ShmSnapshot`) beside `Dmabuf { planes, fourcc, modifier, fences }` |
| **every buffer is released immediately** | introduce buffer leases and completion. This is the decision most likely to force invasive change: a dmabuf may not be released at commit — only when GPU work finishes or its scanout is replaced and the page-flip event arrives |
| the renderer writes around `/dev/fb0` assumptions | put scanout behind an `OutputBackend` with `dimensions`/`supported_formats`/`begin_frame(damage)`/`present`/`poll_events`; define `paint` as *submit* (fbdev completes synchronously, KMS completes at flip) so no caller assumes pixels are on glass when it returns |
| resource caps counted in CPU bytes | account per buffer type and per outstanding lifetime |
| dmabuf "refused" | say "not advertised in the software phase" — refused until KMS, not refused as identity |
| one implicit output | give output an id, dimensions, scale and transform even with one at scale 1 |
| `/dev/dri` simply absent | a conditional `devices=dri` grant for Flathub Firefox (`applications/jail.md`) |
| software env vars | keep them strictly per runtime-major and removable (the table is compiled per runtime; see "Client drivers") |

The buffer row: `td-compositor/src/buffer.rs` holds a `SurfaceBuffer`
whose variants are `ShmSnapshot` and `Dmabuf`, a client's GPU buffer
held by descriptor, which nothing constructs while dmabuf is not
advertised. Linear CPU bytes and opacity are questions asked of the
buffer rather than fields read off it. `ShmSnapshot::new` holds the
packing, non-zero-dimension and format invariants the renderer and that
opacity rule rely on — the format one because a third `wl_shm` value
would blend where it ought to draw opaque, a changed appearance with no
error anywhere — and `DmabufBuffer::new` holds the same rule over
fourccs, admitting only linear `XRGB8888` and `ARGB8888` in one plane
inside its dmabuf. The reach of that is exact and smaller than it
sounds: adding a variant is a compile error at each accessor, not at
each caller. The accounting row is the seam that makes a CALLER change.

The accounting row. Nothing counts a surface's bytes.
`Surface::charge` answers a `BufferCharge`, and the scene's surface
total, its inactive-subsurface reservations, the per-client cursor
allowance and the per-client buffer ceiling each hold one and are each
checked against a ceiling fed one. A charge carries two quantities per
kind — bytes held and buffers held — per buffer type AND per outstanding
lifetime, and the second is not derivable from the first. A dmabuf costs
`device_bytes`, its whole allocation counted once per held buffer, and
no host bytes. The readiness evidence's resource high-waters are split
out of a charge rather than denominated in one.

No ceiling compares a total. Each names its limit per resource as a
`BufferCeiling` literal — `host_bytes` and `device_bytes` — and `fits`
destructures both sides without `..`, so each of the four sites states
what it allows of device memory (`td-compositor/DESIGN.md`, "What
buffers cost, per kind"). A ceiling that summed host and device bytes
would add different things; one that kept counting only host bytes
would be unbounded in the resource that ran out, and neither is a
decision an accessor can make for it. The cap per outstanding lifetime
is that device limit, which leases charge once per held buffer, not a
count of holdings: what an outstanding lease costs is memory.

The output-backend row: `td-compositor/src/output.rs` holds
`OutputBackend`, implemented by fbdev's `Framebuffer` and by the KMS
swap chain in `drm.rs`. Its required methods are `output`,
`supported_formats`, `begin_frame(damage)`, `present`, `frame_presented`
and `recover_stalled_frame`, and it provides two more: `dimensions`, a
view of `output`, and `paint`, which is defined as submit. It returns a
`Submission`, so no caller can read a return as pixels on glass; fbdev
answers `Presented` and the KMS backend answers `Queued`. The
whole-output repair a tiling command reaches for is `Damage::Whole`
passed in rather than a reach into fbdev's shadow copy, which is the
same request stated in terms a backend without a shadow copy can honour.
Formats are answered as a `Fourcc` newtype, which is what actually keeps
the DRM namespace apart from `wl_shm`'s — an alias would leave both as
`u32` and prevent nothing.

The KMS backend runs behind `run --card`, and completions are DELIVERED
rather than polled: a thread blocks on a duplicate of the card
descriptor and hands each one to the runtime, which holds one flip in
flight and owes any paint requested meanwhile. A watchdog recovers a
flip that never completes by modeset. Presentation-dependent evidence
waits for completion: application readiness, cursor evidence and the
trusted prompt's receipt each wait for the paint epoch that shows them
to be on glass, and frame callbacks are answered when their commit's
paint lands, so a client that changes the screen is paced by it rather
than by its own commits. `td-compositor/DESIGN.md` carries the design.

The output-identity row: `Output` names the screen — an `OutputId`, the scanout
dimensions, an `OutputScale` and an `OutputTransform` — and a backend
answers it rather than inheriting a default. The wire carries the
SCANOUT size, and so does everything else in td: nothing consumes a
logical size yet, because doing so needs a renderer that scales and
rotates. Naming the two apart is what this row buys.
`td-compositor/DESIGN.md` carries why each caller reads what it reads.

The DRM/KMS output backend's DISCOVERY half: `td-compositor/src/drm.rs`
opens a card node, asks which driver is behind it, enumerates
connectors, encoders and CRTCs, and chooses the connector to drive, the
mode to ask for, and a CRTC that can drive it. Its kernel ABI is four
value-pinned `ioctl` requests and their `#[repr(C)]` structs, in
`sys.rs` with the rest of the crate's syscalls; what is in `drm.rs` is
policy, which is what makes the selection testable against recorded
connector shapes rather than against a card. `unsafe/td-compositor.md`
carries the amendment and the current count.

The confinement test names `SETPLANE` and the legacy `SETCRTC`,
`PAGE_FLIP`, `CURSOR` and `CURSOR2` as ABSENT, so the backend adds a
request by amendment rather than arriving with a module that already has
it; a test naming an admitted request as absent asserts nothing while
still passing. Read the test, not this sentence, for what it pins.

The DRM/KMS output backend's MAPPING half: the swap chain's two buffers
are dumb buffers at the chosen mode's size, mapped through `mmap`, which
is a rostered, confined surface with a region type owning its unmap —
`unsafe/td-compositor.md` records it against the shape budgeted there.
The td-vmm boot check asserts that the stride frames are rendered at
covers the output's width.

The DRM/KMS output backend's MODESET half: the backend takes DRM
mastership, asks for atomic commits, reads the property ids its commits
set, registers both buffers with `ADDFB2`, and commits the discovered
connector, its CRTC and the mode (as a blob) with the first buffer on the
primary plane, in one blocking `ATOMIC` commit with `ALLOW_MODESET`. It
then reads the CRTC BACK with `GETCRTC` — because a commit answering
success is a weaker claim than the CRTC showing what was asked for, and a
driver that kept the previous framebuffer would answer success while
displaying the old picture. Reading it back is the strongest statement
about what is on a screen that a headless process can make.

The routing that restore puts back is READ rather than assumed. No
ioctl reports a CRTC's connector set, so the backend walks the reverse
mapping — connector to encoder to CRTC — under the mastership it just
took. Substituting the connector it is about to drive gives the same set
only when one sink is connected; on a two-monitor card it would restore
the wrong one and leave the other dark.

When a start fails after the modeset, everything is restored in an order the
types carry: the CRTC is restored, then mastership is released, then the
framebuffers are unregistered. Only `ATOMIC` is flagged `DRM_MASTER`;
`ADDFB2`, `RMFB` and the blob requests need no master, and `RMFB` on a live
framebuffer does not fail — the kernel disables the CRTCs using it, as the
DRM ABI requires. What the order buys is that the restore, an atomic commit
built at open from the saved state, still has mastership when it runs, and
that the screen is not blanked and then repainted on the way out. A running
backend lives until the process exits, where `drm_lastclose` restores the
fbdev client.

The DRM/KMS output backend's PAGE-FLIP half: the backend sets a mode onto
the first of two dumb buffers, then queues each frame as a nonblocking
`ATOMIC` commit with `PAGE_FLIP_EVENT` that changes the primary plane's
framebuffer, and learns of its completion on the card descriptor. That is
what makes a sequence of pictures a display rather than one modeset. Off,
a wake and a stalled frame's recovery are blocking commits with
`ALLOW_MODESET`. Every modeset turns off the overlay planes on the CRTC;
placing anything on them is "Atomic KMS and planes"'s plane assignment.

A completion is matched to its frame through the ABI: a nonblocking
`DRM_IOCTL_MODE_ATOMIC` takes a `u64 user_data` and the kernel copies it
verbatim into the completion event. `FrameId` is that `u64` as a type, and
both `Submission` and `OutputEvent` carry one. The runtime accepts only
the completion of the frame in flight, or the late one of a frame the
watchdog recovered, and the compositor prints its boot flip marker only
after it accepted one, so the marker is the round-trip rather than a
constant. Frames are numbered from 2, so a kernel echoing a zeroed
`user_data` has nothing accepted.

The delivery path is the other half. A compositor cannot wait for its
own flip, because a flip arrives asynchronously and draining only from a
repaint means an idle screen never observes one — the client waits for
a frame callback that waits for a completion that waits for a repaint
that waits for the client. The card descriptor joins the event loop: the
KMS backend reads completions on a thread of its own, as the
output-backend row records.

The image runs the KMS backend on td-seatd's selected card, with the
fbdev backend as its fallback only on a machine without a card. Driving
the card takes the screen from the fbdev console, and the mechanism is
the modeset, not the mastership: once the compositor's framebuffer is on
the primary plane, the console's damage stops reaching the screen,
because the kernel skips every plane whose current framebuffer is not
the one being damaged. So the VT console is not visible while the
compositor runs. That loss is accepted: the serial greeter remains the
recovery console, and `drm_lastclose` gives the screen back to fbcon
when the compositor exits.

Opening a PRIMARY node makes the opener master whenever `dev->master` is NULL,
which is exactly the state fbcon leaves it in, so the `open` is the
acquisition. `open_card` drops it at once, and the backend takes it back with
`SET_MASTER` — permitted to the non-root compositor account only because its
descriptor was master at open — and holds it for its life.

`count_modes = 0` is the kernel's FORCE-PROBE request, which its own
header says "can be slow, might cause flickering and the ioctl will
block"; the counting form the UAPI documents is `count_modes = 1` with
room for one mode, and that is what discovery sends.

Discovery therefore reads the mode list the kernel already had — on a td
image, the one fbcon's probe produced at boot — and never forces a probe. A
connector reporting no modes fails the compositor's start rather than falling
back, since the card exists.

Two things discovery does not settle on its own, recorded because assuming
otherwise is the expensive mistake. The card node is `root:root` mode 0600
under devtmpfs, and td has no udev, so `td-seatd` assigns it to the
compositor's own account, beside `/dev/fb0` and `/dev/input`. It is a row in
the list of nodes seatd assigns rather than a new mechanism, and it is
optional so that a machine without a card still boots. The compositor opens
the card as that account, so its boot marker proves the grant on every boot
check. And
`possible_crtcs` is a bitmask over INDEXES into the resources' CRTC list, not
over CRTC ids; reading it as ids is the classic way to modeset onto a pipe an
encoder cannot drive, and it is silent, because ids are small integers
too. A test pins the distinction on a list whose ids and indexes
deliberately disagree.

The leases row: a dmabuf committed to a tile, popup, subsurface or
role-less surface is leased by the runtime rather than given back at its
commit. The commit
step and every surface that shows the buffer hold a token of the lease;
when none is left the lease waits for the paint that renders the scene
without the buffer to be on glass, then returns its device charge and
hands the buffer to the client's configure worker to give back. A copy is
still given back the moment td stops needing the bytes — because it
copied them, because it declined to keep them, because a newer commit
replaced them, or because the surface or subsurface went away — and a
synchronized subsurface's uncopied buffer still waits in its cache, which
is the client's state and holds no lease. `give_back_buffer` decides a
release on the dispatch thread and the worker's `give_back_from_worker`
makes the same serial check against the client's shared buffer
registrations. `td-compositor/DESIGN.md` ("A dmabuf is leased") carries
the design, the serial check the release sites share and the three paths
that deliberately release nothing.

Three seams are already right and must stay: `Scene::render` is pure
bytes-in-bytes-out and needs nothing; the output backends
(`framebuffer.rs` and `drm.rs`) are the only modules that touch the
display device; and `server.rs::copy_buffer`, with the `copy_new` and
`read_buffer` beneath it, is the
single buffer-ingestion point — do not let a second pixel path grow
elsewhere.

## How a frame reaches glass

1. Firefox renders with radeonsi, inside its jail, into a dmabuf.
2. It attaches the buffer through `zwp_linux_buffer_params_v1` and
   commits.
3. The compositor holds the commit as pending, exports the buffer's
   fence as a sync file, and polls it.
4. Once the fence signals, the buffer becomes the surface's current
   buffer. The copy helper supplies stable snapshots for both current
   renderers. Direct plane placement and direct GPU imports remain
   future work. The placement options are:
   - **plane**: registered with `ADDFB2` and its modifier, and committed
     atomically with the signalled sync file as its in-fence;
   - **`td-gpu`**: sampled by a compute kernel into the compositor's
     scanout buffer;
   - **CPU**: the copy helper copies the damaged rows of a linear buffer
     into the surface's snapshot, which `Scene::render` reads like any
     shm snapshot.

The buffer is held for as long as any placement may still read it,
across frames that move it between placements. It is given back when a
newer buffer has replaced it and nothing in flight reads it any more
("Accepting GPU buffers").

## Client drivers: the runtime's GL extension

The base Freedesktop 25.08 Platform carries glvnd's `libEGL`, a
backend-less `libgbm`, `libva` and the Vulkan loader, but no driver.
radeonsi, RADV, the gallium VA-API driver, an amdgpu-enabled libdrm and
the LLVM they link live in the Platform's GL extension.
Without the extension there is no EGL vendor and Firefox falls back
to its own Software WebRender.

**The extension.** It is `runtime/org.freedesktop.Platform.GL.default/x86_64/25.08`,
whose metadata names it `ExtensionOf` Platform 25.08. It carries Mesa
26.2.x and takes about 460 MB installed. Its Mesa moves with each 25.08.x
point release. Firefox is the only client that needs it.

**Admission.** A runtime extension is a third Flathub item kind beside
the application and its runtime:

- `engine/src/flathub_app.rs` selects the extension by the Platform's
  name and exact ref, outside the workspace runtime list. After signature
  and ref verification, `GlExtension::check_metadata` requires the signed
  `xa.metadata` to identify the driver in `[Runtime]` `name`, the Platform
  without its `runtime/` prefix in that group's `runtime`, and its full
  ref in `[ExtensionOf]` `ref`. An optional `runtime` in the latter group
  must agree with the former. Those two groups must each occur once,
  with no other group or ungrouped field. Identity fields may occur
  only once. Spaces and tabs around `=` are allowed. Values must match
  exactly, including any trailing whitespace.
- td-app fetches it as the runtime account into its own store,
  `/var/lib/td/runtimes/freedesktop-platform-25-08-gl-default/`. It
  admits the extension by the runtime's rules: the signature, the
  collection-ref binding and a monotonic commit time.
- `engine/src/dynamic_application.rs` checks the extension's ELF graph
  against the Platform plus extension without an `/app` mount. It
  requires a direct Platform GL mount point, hides its original
  contents and resolves the merge links below. All regular files in
  the extension undergo the same bounded walk as an application's.
  Providers in the extension must resolve inside its own `lib`, even
  though the entire mount lies below a Platform library root. The
  driver's library directory precedes the Platform defaults.
- Updates and rollback follow the runtime's (`applications/updates.md`).

The extension is a separate class of foreign payload under
`TRUST.md`'s "Foreign application payloads". td-app's runtime verbs
admit the driver and record the exact Platform commit used for its ELF
check. A Platform change requires a fresh check even when the driver
commit stays the same. Firefox's Install and Check now request the
driver on every machine after the Platform and Firefox succeed. A driver
failure leaves both updated and reaches Software through the existing
operation error. Launch never fetches it. The jail mounts it only
when the render-node grant takes effect. The driver is never a recipe
input, and no td process loads it.

**Mounts.** td-jail holds the extension's current generation just as
it holds the Platform. Its recorded Platform row must equal the one
already held for the application. A missing or stale driver at the
initial check selects the software profile. With a match the launch lock lasts
through the launch. td-jail binds the generation's `files/` read-only
at `/usr/lib/x86_64-linux-gnu/GL/default`. This is step 7 of
`applications/jail.md`'s mount plan. Flatpak merges each extension's
`merge-dirs` into `/usr/lib/x86_64-linux-gnu/GL/<dir>`. With one
extension the merge is a link, so the jail mounts a small read-only
tmpfs at `/usr/lib/x86_64-linux-gnu/GL` holding:

- `default`, the bind;
- a symlink per merged directory, from a data table copied from the
  Platform's `merge-dirs`: `glvnd/egl_vendor.d`, `lib/dri`, `lib/gbm`,
  `vulkan/icd.d`, `vulkan/explicit_layer.d`, `vulkan/implicit_layer.d`,
  `egl/egl_external_platform.d`, `OpenCL/vendors` and `vdpau`.

glvnd, libva and the Vulkan loader compile those paths in, so no loader
environment variable is needed.

**Library path.** The reviewed exact `LD_LIBRARY_PATH` gains
`/usr/lib/x86_64-linux-gnu/GL/default/lib`. That places the extension's
`libgbm` and `libdrm` ahead of the runtime's copies. `/etc/ld.so.conf`
stays the runtime's own, bound as today. Firefox's RDD sandbox broker
admits the `/usr/lib` tree, which contains the extension.

**Environment.** The per-runtime-major table is compiled into
`engine/src/application_spec.rs`, one row per runtime, removable per
row. The 25.08 row gains a GPU profile:

- a launch whose grant is in effect runs without
  `LIBGL_ALWAYS_SOFTWARE`;
- every other launch keeps today's software profile.

**Not admitted:** `GL.default//25.08-extra` and `codecs-extra` (see
"Decisions").

## The render-node grant

The native graphical session receives supplementary group 983 when
td-login starts the human's fixed `terminal-exec` wrapper. This covers
both directly launched programs and commands started in a terminal.
It lets each open the selected amdgpu render node independently. The
group persists across exec and screen lock for the life of those
processes. It carries no display or input authority. With no eligible
node the group gives no GPU access. This policy does not depend on
Firefox, a driver extension or an environment variable. Other launches
under the same UID are not an isolation boundary. The credential rules
are in `td-login/threat-model/account-database.md`.

The terminal and an unconfined native td-web use the caller's existing
permissions for client rendering. See [the UI contract](../td-ui/DESIGN.md#the-gpu-path).

Confined workloads run under separate identities. Two profiles can
request `devices=dri`. The source-built `web` package has the fixed
`/app/bin/td-web` entry on `static-runtime-1`. Its wrapper receives the
render group, and the jail binds the selected node after verifying
its identity, ownership and mode. No eligible node means SHM. A device
change during the mount checks refuses the launch. The native driver
needs neither sysfs nor the GL extension. Its ten render ioctls are
available only with that mount. Site workers have no GPU descriptors
and their own filter denies device access before any page input.

The declared Flathub Firefox profile's grant takes
effect only when all of these hold at launch:

- td-seatd's selected card (`/run/td-seat-card`) is driven by a driver
  on the grant's roster;
- that card has a render node;
- the application's GL extension is admitted.

The roster is amdgpu alone, because the argument below has been made
only for amdgpu. Adding a driver (i915 on the T430s, virtio-gpu on a machine that exposes it)
means making that argument for it.

`engine/src/render_node.rs` checks the hardware part of the grant.
It follows the root-owned seat selection, requires the amdgpu PCI
driver and matches the primary and sole render minor to the same PCI
device through sysfs and their DRM device numbers. In the initial
user namespace the primary must belong to the compositor and the
render node to root. Recheck the render node's type, link count,
device numbers and inode at assignment or bind time. Its host owner
may be unmapped after the jail enters its user namespace.
Discovery opens neither device and confers no permission.

Before assigning credentials, check eligibility as the application
account without the render group. If any condition fails, launch
without the grant in the software profile and log the fallback.
`td-jail --probe-firefox-gl` checks the selected node, its host
ownership and mode, and briefly leases the Platform and driver.
It runs no application and fetches nothing.

After assignment, check again against the probe result with the
launch leases held. If the node changed, either commit changed or a
lease failed, refuse this launch. A retry starts with a fresh probe.
The unprivileged jail cannot drop a supplementary group to fall back
at this point. No process needs to carry leases across the switch.

The grant gives exactly one device node: that card's render node. It
never gives `card*`, `/dev/kfd`, `/dev/udmabuf` or another GPU.
Every client's dmabuf feedback names that node's `dev_t` ("Accepting GPU
buffers"). A number grants nothing. A jail without the grant has no
render node in its `/dev` and stays in the software profile.

- **Ownership.** td-seatd assigns the render node to `root:td-render`,
  mode 0660, and leaves every other render node root's. An application
  launch carries `td-render` as a supplementary group only while the
  grant is in effect. GID 983 is reserved without an `/etc/group`
  entry (td-authd/DESIGN.md, "Principal registry prerequisite").
  The launcher checks the probe and the Firefox ledger assignment
  before granting the group (`td-authd/DESIGN.md`). The probe
  requires both seat assignment (`td-compositor/DESIGN.md`) and a
  request in the installed Firefox spec.

  The paired compositor receives `td-render` at service launch for
  the copy helper. Display composition continues to use the card
  descriptor it already holds ("td-gpu").
- **`/dev`.** td-jail binds the node at its own name under `/dev/dri`.
  It is one row in `device_nodes()`, so the mount, the readback and the
  mountinfo check all cover it. td-jail checks the node's `rdev` against
  the selected card's render minor before binding. The jail checks
  the node again after binding. Its internal launch record pairs the
  canonical render name and PCI slot with the driver profile.
- **`/sys`.** The application path binds no host `/sys`
  (`applications/jail.md`). The DRM discovery view is built the way the
  security-key view is: a data table of read-only binds and symlinks,
  each read back. It reproduces the paths libdrm, Mesa's loader and
  Firefox's broker resolve.
  - `/sys/dev/char/226:<minor>` is a symlink to the render minor's own
    directory. That directory holds `dev`, `uevent`, and a `device`
    link to the GPU's PCI device directory.
  - The PCI device directory shows only `vendor`, `device`, `class`,
    `revision`, `subsystem_vendor`, `subsystem_device`, `uevent`, a
    `subsystem` link that resolves to `/sys/bus/pci`, and `drm/` listing
    the render minor.
  - `/sys/bus/pci/devices/<slot>` is a symlink, kept as a row because
    Firefox's startup probe uses libpci to read the vendor, device
    and class through it before testing EGL.

  The PCI directory is synthetic at `/sys/devices/<slot>`. Its nine
  attribute mounts, including the render minor's two, are the only
  host files involved. The profile and device rows are implemented
  together. Selecting them requires the recipe to opt in and both
  the node and launch credentials to carry the render group.
- **Seccomp needs no change.** The filter is a deny-list whose only
  `ioctl` rules are the two terminal requests, so DRM, dma-buf, sync_file
  and amdgpu requests already pass. That is a constraint on the filter:
  no tightening may deny ioctl ranges without checking DRM. Allowlisting
  individual DRM requests in classic cBPF would be brittle across driver
  versions. Render-node visibility is the boundary.

**What the grant costs.** Native graphical session programs, including
arbitrary shell commands, and qualified Firefox and td-web workloads can submit
commands, allocate buffer objects and map GPU memory through amdgpu.

- **Isolation.** Each render-node file has its own GPU address space, so
  one client cannot address another's buffers. A driver bug is still a
  kernel bug reachable from the jail.
- **Resets.** A client can hang the GPU. amdgpu's job timeout then
  resets it, and every GPU user loses in-flight work, the compositor
  included ("td-gpu", "Failure").
- **Memory.** A client can allocate GPU memory outside its memory cap
  ("Device memory").

These costs apply to the whole graphical session. Each workload still
requires an explicit policy.

## Accepting GPU buffers

**Protocol.** The compositor advertises `zwp_linux_dmabuf_v1` version 4.
Firefox binds `min(advertised, 4)` and ignores the global below version
3. Mesa learns the render node only from version 4's `main_device` or
from the legacy `wl_drm`, which td never advertises.

- **What is named.** The global is advertised only when the driven card
  (td-seatd's selected card, the one the KMS backend opens) has a render
  node. The default feedback's `main_device`, and its tranche's
  `tranche_target_device`, are that render node's `dev_t`, found in sysfs
  beside the card and never assumed to be `renderD128`. The compositor
  names the node and never opens it. The primary node is never named.
  With no render node (simpledrm, fbdev with no card, headless) the global
  is not advertised and clients use shm.
- **The test mode.** A boot whose kernel command line carries both
  `td.autotest=1` and `td.vgem-dmabuf=1` names vgem's render node
  instead, found by name and never opened, so a td-vmm check can run
  without a GPU ("Kernel", "Testing"). The compositor reads the command
  line once at start; either word alone is a normal boot. Only
  `native-boot-dmabuf` appends the word, beside the autotest token.
- The format table is a sealed, read-only memfd: sealed against
  shrinking, growing and writing, and sent as a read-only descriptor.
- Its tranches list exactly what td can composite. Advertising a format
  and failing to composite it is never acceptable
  ("The software-phase seams").
  - Before `td-gpu`, that is `XRGB8888` and `ARGB8888` with the
    `LINEAR` modifier, so Mesa and Firefox allocate linear buffers.
  - `td-gpu` adds the GFX11 tiled modifiers it can sample, intersected
    with the primary plane's `IN_FORMATS`.
  - `NV12` is added when a path can convert it.
- A client bound at version 3 receives the same set as `modifier` events.
  One bound below 3 receives none, since a bare `format` event promises a
  layout of the driver's choosing, which td cannot read.
- When the composable set shrinks (`td-gpu` disabled), the compositor
  re-sends feedback with the reduced tranches ("td-gpu", "Failure").
- Per-surface feedback answers the default tranche, and adds a scanout
  tranche for a plane candidate once planes take client buffers.
- `wp_viewporter` is not advertised in this plan. Firefox's
  `WEBRENDER_COMPOSITOR` needs it, so Firefox composites each window
  into one buffer. One buffer per window is what direct scanout wants.
- `wl_surface.set_opaque_region` is honoured. A buffer is opaque when
  its format has no alpha or its opaque region covers it, and only an
  opaque buffer can take a plane.

**Import.** `zwp_linux_buffer_params_v1` is validated before a buffer
exists:

- each file descriptor must be a dma-buf, not merely a mappable file. A
  truncatable memfd would let a client fault its reader. The test is the
  descriptor's filesystem type (`fstatfs`), which only a dma-buf has and
  which asking cannot change;
- plane count, offsets, strides and sizes are checked against each
  dmabuf's size, measured with `lseek`. Every advertised format has one
  plane, so a params object holds one descriptor;
- the format and modifier are checked against the advertised table;
- dimensions are checked against the surface budgets.

A mistake the client could have avoided is the protocol's error; a
refusal it could not predict (not a dma-buf, flags, td's limits, a
stride narrower than a row) is
`failed` for `create` and `invalid_wl_buffer` for `create_immed`
(`td-compositor/DESIGN.md`, "A dmabuf is imported").

The buffer becomes `SurfaceBuffer::Dmabuf { planes, fourcc, modifier,
fences }`, where `fences` is the sync file pending for its latest commit.
That sync file is a commit's, not the buffer's, since a client may
commit the same buffer again, so the pending commit carries it and
`DmabufBuffer` holds the other three.

The card-fd handle (`PRIME_FD_TO_HANDLE`) is taken only when a plane or
`td-gpu` needs it. Importing the same dmabuf again returns the same
handle, and `GEM_CLOSE` does not count references, so the compositor
keeps one reference-counted handle per dmabuf.

`copy_buffer` stays the single ingestion point.

**Fences.** Firefox and Mesa use implicit sync, so td does not advertise
`linux-drm-syncobj`. The compositor never waits on a fence:

- **Waiting.** When a commit is decided it exports the buffer's fence
  with `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (a synchronized child's at the
  child's own commit). A commit is a transaction the client's dispatch
  thread decides and the runtime applies (`td-compositor/DESIGN.md`, "A
  commit is a transaction"); one whose sync file has not signalled is
  held by the runtime. A sync file cannot be read, only polled, so one
  fence-waiter thread `poll(2)`s every held sync file and delivers to the
  runtime under the runtime lock, as the flip reader delivers
  completions; the runtime applies each held commit that waits on
  nothing and hands its releases and frame callbacks to the client's
  configure worker. `poll` and the export are entries in the
  compositor's syscall and request rosters.
- **Pending commits.** A client's commits apply in commit order, one
  queue per client: while one waits on a fence, every later commit of the
  same client waits behind it, on any surface, so one slow fence delays
  that client's other surfaces and popups and never another client's. At
  most two are held per client: the one whose fence is being awaited, and
  one queued behind it.
  - The awaited commit is never replaced, so a client whose fences are
    slower than its commit interval is still shown.
  - Every later commit, whether shm, dmabuf, state-only or a window with
    its subsurfaces, merges into the queued one per surface, as Wayland's
    pending state does: the latest state of each surface wins, its damage
    and frame callbacks accumulate, so no callback is lost. The queue is
    bounded by the client's surfaces, and a client is never disconnected
    for committing faster than its fences.
  - A queued buffer is released without being shown when a later commit
    attaches a different buffer, or when its own fence passes the bound.
    A state-only commit never drops it.
  - A synchronized subsurface's held commit holds its parent's apply:
    the parent's commit, which applies the child's cache, waits on the
    child's fence.
  - Frame callbacks are answered when the commit carrying them has
    applied and its paint is on glass.
- **Planes.** Every atomic commit that includes a client plane carries
  that buffer's signalled sync file as the plane's explicit in-fence,
  not only the commit that first places it. That matters because
  `prepare_fb` runs for unchanged planes in the state too. An explicit
  in-fence excludes ordinary implicit writes from the GEM helper's
  fence selection. A buffer move can still depend on a later client
  write ("Client buffer pinning"). Keep client buffers off the planes
  until that wait is ruled out.
- **`td-gpu`.** It samples a buffer only after its sync file has
  signalled. If amdgpu's command submission still applies implicit sync
  to an imported buffer, a client rendering again after commit can delay
  `td-gpu`'s submission ("td-gpu", "Failure").
- **The bound.** When a held commit's fences have not all signalled
  within 3 s, the rest of the commit applies: each surface whose buffer's
  fence is still out keeps its previous content, its buffer is given back,
  and its next buffer is read whole. Three such expiries in a row, with no
  dmabuf commit applying between them, disconnect the client, as other
  budget violations are.

**Leases.** This is the leases row (see "The software-phase seams").

- A dmabuf is held while it is the surface's current or pending buffer:
  every commit step that will place it and every surface that shows it
  holds a token of its lease.
- After it is replaced, it is held until every placement that read it
  has finished: the paint that renders the scene without it is on glass
  (for KMS, the flip that replaced it has completed), the `td-gpu`
  submission that sampled it has signalled, and the copy helper's copy
  is done. A GPU copy helper replies successfully only after retirement.
  If completion is uncertain, keep the lease until disconnect and send
  no release for that buffer.
- `give_back_buffer` decides every release on the client's dispatch
  thread; a lease's is sent by the client's configure worker with the
  same serial check, since the dispatch thread may be blocked on a
  client that sends nothing.
- The per-lifetime cap is device memory. `BufferCharge` carries
  `device_bytes`, each dmabuf's size, and each of the four ceiling sites
  states its device limit (`td-compositor/DESIGN.md`, "What buffers
  cost, per kind"). Leases charge each held buffer once, until they end,
  however many surfaces show it.

## Atomic KMS and planes

**The backend is atomic.** Every change it makes to the screen is an
`ATOMIC` commit; the legacy `SETCRTC` and `PAGE_FLIP` are not on the
roster. The atomic backend lands only once it is proven on every machine
the compositor drives, not only in td-vmm: amdgpu on both targets and on
the Cezanne desktop, i915 on the T430s, virtio-gpu, and simpledrm; the
landing's commit message records which. The KMS marker says `atomic=1`
and names the primary and cursor planes the commits drive, so a machine
is checked by reading that state rather than the screen.

The request roster in `unsafe/td-compositor.md` holds:

- `SET_CLIENT_CAP` for atomic, which lists every plane, and a virtual
  driver's cursor plane with its hotspot;
- `GETPLANERESOURCES`, `GETPLANE`, `OBJ_GETPROPERTIES`, `GETPROPERTY`
  and `GETPROPBLOB`;
- `CREATEPROPBLOB` and `DESTROYPROPBLOB` for the mode;
- `ATOMIC`.

It gains:

- `PRIME_FD_TO_HANDLE` and `GEM_CLOSE`;
- `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` on client dmabufs;
- from the grant's increment, amdgpu's `CTX` request, for the reset
  query ("td-gpu", "Failure").

The compositor's syscall roster gains:

- `poll`, for the fence-waiter thread;
- `memfd_create`, with `fcntl`'s `F_ADD_SEALS`, for the sealed
  feedback format table and the copy helper's destination;
- a second reader of its `fstatfs`: the import's dma-buf test.

Each lands with the increment that first uses it.

The pointer rides the cursor plane on the plane's own properties, in the
same commits as the frame (`td-compositor/DESIGN.md`, "The pointer on the
cursor plane"); `GET_CAP` reads its size. Motion with no frame to make is
a position-only commit: no composition, and at most one per vblank,
since it is the commit in flight. The cursor plane is tested with
`TEST_ONLY` before it is used, and a virtual driver's is asked for with
`CURSOR_PLANE_HOTSPOT` and told the hotspot. The KMS marker names the
cursor plane the commits drive (`cursor-plane=`).

`FrameId` travels as each commit's user data, a cursor change committed
alone included.

**Client buffer pinning.** A signalled `IN_FENCE_FD` alone cannot
guarantee the compositor never waits on a client. In Linux 7.3.11,
under `drivers/gpu/drm/`:

- `drm_atomic_helper.c` prepares planes before queuing a nonblocking
  commit. In `amd/display/amdgpu_dm/amdgpu_dm_plane.c` the display
  driver reserves and pins the object before asking the GEM helper
  for fences. In `amd/amdgpu/amdgpu_object.c`, `amdgpu_bo_pin`
  can call `ttm_bo_validate` with GPU waits allowed.
- If placement needs a move, `amd/amdgpu/amdgpu_ttm.c` has paths
  through `ttm_bo_wait_ctx` (`ttm/ttm_bo.c`, up to 15 seconds)
  and an accelerated copy path through `amdgpu_move_blit`. The latter
  passes the object's reservation to `amdgpu_ttm_prepare_job` via
  the copy helpers. Both can depend on fences through
  `DMA_RESV_USAGE_BOOKKEEP`, including client writes.
- `ttm_bo_move_accel_cleanup` in `ttm/ttm_bo_util.c` adds the move
  fence as `DMA_RESV_USAGE_KERNEL`. In `drm_gem_atomic_helper.c`,
  `drm_gem_plane_helper_prepare_fb` still chains those fences to an
  explicit plane fence. Even when the ioctl returns promptly, the
  commit worker can wait before presenting the frame.

A second fence export cannot close the interval between that export
and pinning. A successful `TEST_ONLY` validates a configuration
without ensuring a later commit avoids a move.

Even a buffer already in place shares a reservation with its producer.
For the same amdgpu device, `amdgpu_gem_prime_import` in
`amd/amdgpu/amdgpu_dma_buf.c` returns the original GEM object. The
following paths all take its reservation with waiting allowed
(`amdgpu_bo_reserve` in `amd/amdgpu/amdgpu_object.h` passes false for
`no_wait` to `ttm_bo_reserve`):

- Framebuffer registration reads tiling and protection information in
  `amdgpu_display_get_fb_info` in `amd/amdgpu/amdgpu_display.c`.
- Plane preparation reserves even an already pinned object.
- After replacement, `amdgpu_dm_plane_helper_cleanup_fb` in
  `amd/display/amdgpu_dm/amdgpu_dm_plane.c` reserves the old object
  to unpin it. A flip event does not mean cleanup has finished.
  In `drm_atomic_helper.c`, `stall_checks` can wait up to ten seconds
  for the second preceding commit's `cleanup_done` even when the new
  commit is nonblocking.

A commit thread can keep dispatch running while submission waits.
It cannot make the same CRTC present a trusted frame independently
of pending display work. Client scanout needs a client-independent
path through registration, preparation, presentation and retirement.
The primary and cursor use compositor-owned buffers. The overlay
probe tests a spare compositor-owned buffer only. The CPU path keeps
its client reads inside the bounded copy helper.

**Plane assignment.** Assignment runs per frame over the scene.

- **The primary plane always carries the compositor's own frame**: the
  status bar, the background and every composited surface. A fullscreen
  window fills the tiling area and never covers the bar, so no client
  ever owns the whole output. "Direct scanout" therefore means a client
  buffer on an overlay plane.
- **Candidates.** A surface is a candidate when:
  - its current buffer is an opaque dmabuf, unscaled and unrotated;
  - its format and modifier appear in an overlay plane's `IN_FORMATS`;
  - no composited content lies above it within its rectangle: no other
    surface, popup, drag hint, composited cursor or trusted drawing.
- **Which planes.** Candidates take overlay planes in z-order. A plane
  is used only if its `zpos` value or range, read at startup, can place
  it above the primary's, and each commit sets that `zpos` explicitly.
  Under a client plane, the primary frame shows
  that rectangle as background.
- **Testing.** Every configuration is first committed with `TEST_ONLY`.
  A refusal moves the least valuable candidate back into composition and
  tries again, and that loop is bounded by the plane count.

The cursor follows amdgpu's rule. A native cursor inherits the scaling
of the plane beneath it and cannot sit over a YUV plane, so in those
cases the cursor is composited, which then disqualifies the plane
beneath it.

Assignment is a pure function from the scene and the planes' properties
to a configuration. Host tests run it over plane shapes recorded from
both targets, because virtio-gpu has no overlay planes to test against.

**Trusted drawing never depends on a client.**

- Trusted drawing means the status bar, trusted prompts, the attention
  screen and drag hints.
- **Where it is drawn.** The CPU writes trusted drawing into the
  primary frame last. After compute submission, CPU writes to the
  primary and presentation wait for a timely signal.
  - Only the public status strip may instead be sampled by `td-gpu`.
    The CPU paints it into private staging. Its opaque copy runs last
    in a batch restricted to compositor-owned storage and fixed kernels,
    with no client buffer objects or fences. A strip-only repair can
    include the clipped software pointer. If direct client imports join
    a batch, the strip must stay on the post-fence CPU path.
  - Prompts, attention and drag hints remain CPU-only. Trusted drawing
    never uses an overlay and never lies under a client plane. Compose
    any overlapping candidate.
  - So it depends on no client buffer, no client fence and no plane
    ordering beyond the `zpos` the compositor reads.
- **Unreadable clients.** In a frame the CPU composes, a client whose
  buffer the CPU cannot read (tiled while `td-gpu` is disabled, or whose
  fence has not yet signalled) shows its last copied snapshot. If it has
  none, it shows a placeholder in the band colour.

## CPU composition of GPU buffers

This path is for correctness, not speed. It is what makes advertising
dmabuf safe on every GPU.

**The copy helper, not the compositor, maps client memory.** The
compositor's design says it never maps client memory, and this keeps
that true. Mapping a client dmabuf can fault with `SIGBUS`, and
`DMA_BUF_IOCTL_SYNC` waits without a bound for the client's GPU work. So
the mapping happens in a small helper process, where both of those end
the helper, not the compositor.

- **Who runs it.** The compositor spawns one helper per client that has
  dmabuf surfaces. It runs as the compositor's own account with no
  capability. Since it shares that account, its isolation is its seccomp
  allow-list alone. After setup it has no network or filesystem access
  beyond its open and received descriptors. The compositor reaps it and
  respawns it. No new account or supervisor is needed, and one client's
  stalled copy delays only that client.
- **What it does.** For each copy it receives the dmabuf and a
  compositor-owned memfd sealed against shrinking and growing (not
  against writing, which the copy needs). The CPU path maps the dmabuf read-only
  (`PROT_READ`, `MAP_SHARED`), brackets the read with
  `DMA_BUF_IOCTL_SYNC` start and end, and copies the damaged rows into
  the memfd. It reports completion on its socket.
- **Accelerated snapshots.** The paired compositor may supply its
  feedback render path before confinement. Up to two helpers can each
  open a fresh gfx1103 render file. They use read-only PRIME imports
  for large single rectangles. Prefer writing into a spare private
  compositor GPU image, with packed memfd output as the fallback
  (`td-dmabuf-copy/DESIGN.md`). To repair a stale spare the same
  helper may first copy from the completed private image of that
  surface with a read-only GPU binding. Both operations use the
  same deadline and only the spare is writable by the GPU.
  The display file never
  imports the client plane for this path. Retry failures on a fresh
  CPU helper within the original deadline only when there can be no
  outstanding read. Otherwise disconnect without releasing the plane.
- **How the compositor reads the result.** A completed private image
  can enter the display batch directly. The compositor reads a fallback
  memfd with `pread` into the damaged area of the surface's snapshot.
  The CPU helper writes at frame positions. The GPU helper packs the
  rectangle from byte zero in one write.
- **Bounds.** A copy that does not complete within its bound ends that
  client's helper. The compositor marks the client's buffer unreadable,
  respawns the helper, and disconnects a client that causes this
  repeatedly.
- **Tiled buffers.** radeonsi places tiled buffers where the CPU cannot
  map them. Linear-only advertisement is therefore what lets a buffer
  reach this path at all.
- **Fast reads.** Linear buffers are write-combined, so uncached reads
  are slow. The helper copies through raw pointers with SSE4.1
  streaming loads into a cached buffer it writes to the memfd, never
  through a slice over the mapping, because the client can still write
  that memory. That is a
  new unsafe shape, the crate `td-dmabuf-copy` with its own `UNSAFE.md`
  entry (`td-dmabuf-copy/DESIGN.md`).
- **Migration.** amdgpu's CPU-access hook can migrate the buffer into
  GTT, and the client's next submission may move it back.
- **Measurement.** The cost per frame on both machines at native
  resolution decides whether windowed video needs `td-gpu`, recorded in
  the landing that measures it.

## td-gpu: the compositor's GPU backend

**Scope.** [`td-gpu`](../td-gpu/DESIGN.md) encodes solid fills, linear
copies, source-over dispatches and an offscreen-only opaque glyph
grid with a resident coverage atlas. A separate offscreen test submits
them on the compositor's card through the [recorded Linux boundary](../unsafe/td-gpu.md).
Each chip requires its own selftest, verified packet comparison and
primary-plane checks. Only gfx1103 is enabled for live compute. The
Framework's gfx1151 stays on CPU composition pending those checks.

The live compositor fills the background and borders, copies opaque
layers and blends premultiplied layers on the GPU. It stages visible
linear client snapshots and CPU-rasterized titles and status bar.
A clock tick alone can reuse a current slot without staging any
windows. If staging or command space runs short, the CPU can paint
the decorations. Retain the hardware cursor plane, software cursor
and a separate CPU swap chain. Attention, lock, modal
and unsupported scenes use the CPU. A first confirmed primary flip
logs `TD-GPU-LIVE Gfx1103 flip=ok`. Check this separately from the
offscreen benchmark. A session reset or ambiguous device result
disables compute. See [live composition](../td-compositor/DESIGN.md#live-composition)
for the bounds and fallback.

The remaining backend design describes the target integration,
including direct client imports and recovery after an innocent reset.
The kernels use compute dispatches only.

**Kernel interface.** It drives amdgpu through the card descriptor the
compositor already holds as DRM master. That gives it two things the
render node would not:

- buffers it creates register with `ADDFB2` directly, with no
  `PRIME_HANDLE_TO_FD` round trip;
- amdgpu permits above-normal context priority only to DRM master or
  `CAP_SYS_NICE`, so the compositor is not competing with clients at
  normal priority.

The requests it needs:

- `AMDGPU_INFO`, for device, firmware and memory facts;
- `CTX`, including the query that reports a reset and whether this
  context caused it;
- `GEM_CREATE`, `GEM_MMAP` and `GEM_VA`;
- `CS`;
- `WAIT_CS` or the syncobj waits;
- the `SYNCOBJ_*` requests needed to import a sync file.

Each request is value-pinned in the roster, as the KMS requests are.
Mapped buffer objects are a construction site of a mapping class owned
by `td-gpu`. They are compositor-owned, and no client can write them.

**Command stream.** It writes PM4 type-3 packets:

- `SET_SH_REG` for the compute program address, resources, thread
  counts and user data;
- `DISPATCH_DIRECT`;
- `ACQUIRE_MEM` and `RELEASE_MEM` for cache maintenance and the fence.

A table records where GFX11 and GFX11.5 differ.

**Kernels.** The kernels are wave32 RDNA3 instructions, hand-written and
encoded by a small td assembler in Rust that knows only the instructions
the kernels use. They are compiled into the binary:

- a rectangle copy with source-over blending, clip and opacity;
- a solid fill;
- later, NV12 to RGB with BT.709 matrices.

**Descriptors.** Each client buffer is sampled through an image
descriptor that encodes its format, size, pitch and swizzle mode from
its modifier, so the texture unit undoes the tiling. A compressed (DCC)
modifier is advertised only once the descriptors and metadata for it are
implemented and tested.

**Output.** It composites client surfaces into compositor-owned buffer
objects in a linear, CPU-mappable layout the primary plane's
`IN_FORMATS` accepts. The CPU then writes any remaining trusted drawing
into that buffer ("Trusted drawing never depends on a client"). A trusted blend
that reads the destination back, such as a translucent drag hint, would
read write-combined memory per pixel. So the destination rectangle is
read once into cached scratch, blended there, and written back.

**Quarantine.** A buffer that an unsignalled `td-gpu` submission
targets is neither presented nor written by the CPU until the
submission signals or a reset retires it. Fallback frames use the dumb
swap chain, which no submission ever references, so a late job cannot
overwrite a frame on glass.

**Failure.**

- **Reset detection.** After any GPU reset the compositor repaints the
  whole output, on every path, including dumb buffers. It detects a
  reset by its context's reset query, which it polls:
  - at each flip completion;
  - on the flip watchdog's tick, so an idle screen or a hung GPU that
    delivers no completion is still noticed.

  The CPU-only path keeps a context for that query alone.
- **A late submission.** A `td-gpu` submission that has not signalled by
  its frame's deadline is not a verdict. The compositor presents
  CPU-composed frames from the dumb swap chain until either the
  submission signals or amdgpu resets.
  - Before each submission, the compositor re-checks every sampled
    buffer's fence and leaves out any surface whose buffer is busy
    again, showing that surface's previous content.
  - So one client re-rendering after commit delays only its own window,
    not every GPU client's.
- **An innocent reset.** If the query says `td-gpu`'s context was not
  the guilty one, a client hung the GPU. `td-gpu` recreates its context,
  re-uploads its kernels and descriptors if VRAM was lost, and continues.
  So a client cannot turn acceleration off by hanging the GPU or by
  delaying `td-gpu` through implicit sync.
- **A guilty reset.** If `td-gpu`'s own work caused the reset, `td-gpu`
  is disabled for the session.
  - The compositor re-sends dmabuf feedback with linear-only tranches.
  - A surface whose buffer is still tiled shows its placeholder until
    the client reallocates.
  - The failure goes into the compositor's evidence, and nothing
    retries in a loop.

**Sources and proof.**

- Sources of truth are AMD's RDNA3 and RDNA3.5 instruction set
  references, the kernel's `amdgpu_drm.h`, and register definitions read
  as documentation, never linked.
- Host tests pin the encoders against encodings stated in those
  references and against recorded packet streams.
- On each machine in an unlocked session, `td-compositor gpu-selftest`
  or `td-ctl gpu-selftest` queues the diagnostic once. From SSH use
  `td-ctl --socket /run/td-compositor/1000/td-control gpu-selftest`
  for the default session. Check `/var/log/svc/wayland.log` for
  `TD-GPU-SELFTEST` with the expected chip, five initial passes
  (Fill, Copy, Over, 1920×1080 Desktop and a partial Move), final
  Move and Desktop verification, initial and final Glyphs verification,
  three 120-sample latency summaries
  and a final `PASS`. Each readback must agree exactly with the
  scalar reference. A command acknowledgement alone cannot establish that.
  Save the six `TD-GPU-PM4` lines with the chip and revision. Compare
  them word for word with that chip's output from the host test
  `packet_records_cover_exactly_the_submitted_words` run with
  `--nocapture`. These are readbacks of the submitted indirect buffers.
  They cannot show the kernel's additions to the command stream.
  Check separately for `TD-GPU-PRIMARY PASS` with the display dimensions,
  pitch, primary plane and two framebuffer IDs. This proves KMS accepted
  both private amdgpu GEM objects in primary-plane tests. The requested
  layout uses write-combined GTT and the CPU chain's pitch. Actual
  placement, GPU writes and live flips require separate verification.
- The separate [render-node diagnostic](../td-gpu/DESIGN.md#render-node-diagnostic)
  runs from a graphical terminal with its own device permissions.
  Use the `td-gpu-selftest` binary beside the resolved `td-ctl`
  executable and pass `--client` and the actual assigned render node
  path. This test supports only render minors 128 through 191.
  Require `TD-GPU-CLIENT` with `pixels=ok export=ok reuse=ok import=ok`
  and the final `TD-GPU-SELFTEST PASS`. The import tests a second render
  file on the same device with a private producer. The live compositor
  retains its bounded copy helper. This does not queue the compositor
  test or consume its once-per-session allowance.

## Firefox

- **Policy.** Firefox's recipe requests `devices=dri`. Its Flathub
  declaration selects the GL extension for its Platform. The installed
  spec keeps the software override. Only a launch that passes both
  checks in "The render-node grant" switches to the driver profile
  (`applications/jail.md`).
- **No prefs.** td sets no Firefox prefs: Firefox's own blocklist allows
  DMABUF and hardware decode on AMD with Mesa 24.2 or newer.
- **Decode.** Decoding runs in Firefox's RDD process through its bundled
  ffvpx, which drives VA-API for VP9 and AV1 itself.
- **CPU quota.** Firefox's declared CPU quota
  (`applications/packages.md`) is measured again once decode is in
  hardware.

## Device memory

On both APUs the GPU uses system RAM for GTT backing pages and for
the VRAM carve-out. The application's `memory.max` cannot bound all
that RAM. This conclusion follows from the pinned Linux 7.3.11 source
and the resolved `recipes/src/recipes/linux-x86-64.config` lock.

- **GTT.** For ordinary driver-allocated backing pages,
  `amdgpu_ttm_tt_populate` in `drivers/gpu/drm/amd/amdgpu/amdgpu_ttm.c`
  calls `ttm_pool_alloc`. In `drivers/gpu/drm/ttm/ttm_pool.c`,
  `__ttm_pool_alloc` reuses pool pages without charging the requesting
  cgroup. For fresh pages it starts with `GFP_USER` and adds DMA32 or
  high-memory flags. Neither those flags (`include/linux/gfp_types.h`)
  nor `ttm_pool_alloc_page` requests `__GFP_ACCOUNT`, which gates the
  kernel memory charge in `mm/page_alloc.c`. The lock enables
  `CONFIG_MEMCG`. That alone supplies no per-application GTT bound.
  This finding concerns the driver's allocations. User pointers and
  imported buffers have separate backing.
- **Device controller.** The lock leaves `CONFIG_CGROUP_DMEM` off.
  Even with it enabled, amdgpu registers only `drm/%s/vram` in
  `amdgpu_vram_mgr.c`. Its GTT manager has no region. The charge path
  in `drivers/gpu/drm/ttm/ttm_resource.c` returns without charging
  when the manager has no region.

The premise 6 exception covers Firefox and the packaged td-web browser
(`applications/resource-caps.md`). Every other application's grant
waits for a bound. The compositor's `device_bytes` ceilings limit
what a client can make td retain. A client can allocate buffers it
never submits to td.

## Kernel

`DRM`, `DRM_AMDGPU` and `DRM_AMD_DC` are built in, and both machines'
firmware is pinned.

- **Guarded.** `DMA_SHARED_BUFFER` and `SYNC_FILE` are selected by the
  pinned `DRM`. They are guarded in the resolved lock (`HELD`) with a
  named reason, so applying a lock diff that drops one fails with why
  it matters.
- **`DRM_VGEM`, built in.** It is the dmabuf boot check's GPU stand-in
  and its hostile-fence source, and it is guarded (`HELD`).
  - vgem's dumb buffers, exported through PRIME, are linear, mappable
    dmabufs, so they are the test client's buffers.
  - Its fence requests attach a fence, which the test harness signals or
    never signals, to one of vgem's own buffer objects. The test exports
    that object as the dmabuf it commits.
  - vgem's own fence timeout (about ten seconds) sits above the
    compositor's bound.
  - Built in, vgem adds a card with no connector to every machine, and
    it may take `card0` and `renderD128`. td-seatd's selection ignores
    vgem by its device's or driver's name, including on a machine with no
    other card, which still falls back to fbdev
    (`td-compositor/DESIGN.md`). The render minor is never assumed to be
    128.
- **`UDMABUF` stays off.** vgem's buffers cover every case the boot check
  makes, so `/dev/udmabuf` does not ship; it is guarded off
  (`HELD_OFF`).
- **Test nodes stay root's.** vgem's card and render nodes stay
  `root:root` 0600 and td-seatd grants them to no one, so only root can
  open them: in the test boot only the privileged test harness does,
  `td-dmabuf-probe` as root, which then drops to the human's identity
  ("Testing"). In a test boot the compositor names vgem's render node as
  `main_device` ("Accepting GPU buffers") and never opens it.
- **New, if admitted.** `CGROUP_DMEM` would be a new enable, if its
  evaluation admits it ("Device memory").

td-vmm exposes a framebuffer. Its tests cannot establish GPU acceleration.

## Testing

- **td-vmm.** `native-boot-dmabuf`, a step of the integration tier
  (`INTEGRATION.md`), boots the persistent system under td-vmm with
  `td.autotest=1 td.vgem-dmabuf=1`, so the compositor names vgem's render
  node. The test client, `td-dmabuf-probe` (`td-dmabuf-probe/DESIGN.md`),
  is staged only on that disposable volume and run as root by the
  `dmabuf-evidence` unit under both tokens. It opens vgem's card node,
  drops to the human's identity, and makes linear dmabufs from vgem's dumb
  buffers. It proves, reading the compositor's `dmabuf` control report,
  which only this test boot answers, rather than the screen:
  - `main_device` is vgem's render node, found by name;
  - the import (`create` answered `created`) and its CPU composition
    through the copy helper;
  - a commit held on an unsignalled fence, applied once it signals;
  - the leases: a replaced buffer is given back once its lease ends,
    while the shown one is kept.

  Hostile variants, each refused or bounded:
  - a memfd, a pipe and `/dev/null` where a dmabuf belongs, a stride
    narrower than a row, and a width past the largest surface: `failed`
    for `create`, the client living on; a memfd and that width through
    `create_immed`: `invalid_wl_buffer`, ending the client;
  - a buffer smaller than its declared rows (`out_of_bounds`), a format
    and a modifier never advertised (`invalid_format`);
  - the device ceiling: a commit of a buffer past the client's device
    memory ceiling ends the client (a never-written vgem buffer, so the
    guest spends nothing on it); the lease count and scene ceilings are
    held by host tests;
  - a vgem fence that never signals: each commit expires at the 3 s
    bound with the previous content kept, and the third in a row ends the
    client;
  - rendering again after commit: an unsignalled write fence on a
    committed buffer stalls the copy helper, the 1 s copy bound kills it,
    and three such failures end the client;
  - flooding: at most two commits held on a fence, every frame callback
    answered once it signals; a client holds exactly 512 objects and the
    513th ends it.

  Trusted drawing itself is not observed. That nothing hostile leaves the
  compositor unresponsive is inferred: a well-behaved client keeps
  committing through every hostile variant with each frame callback
  within 2 s, and the control socket answers each ask within 2 s. The
  host requires every probe line in order and the compositor's own log of
  naming vgem's node and of ending the ceiling, fence and copy clients,
  each beside its client's lines. Atomic KMS runs on virtio-gpu.
- **Plane assignment.** Host tests over plane shapes recorded from both
  targets.
- **Hardware.** "Targets and acceptance" is the hardware oracle, run on
  both machines and recorded in the landing that claims each item.
- **`td-gpu`.** Encoders are covered by host tests, and composition by
  the on-hardware selftest.

## Increments

Each increment is independently landable and green:

1. Guard the kernel symbols. Enumerate planes and their properties.
   Migrate to atomic KMS, proven on every driven machine.
2. Add the `Dmabuf` variant, the fence-waiter thread, pending commits,
   the leases and the `device_bytes` ceilings, with nothing advertised.
3. Add the copy helper, `wl_surface.set_opaque_region` and
   `zwp_linux_dmabuf_v1` version 4 with linear formats.
   - td-vmm tests this through vgem.
   - It meets the hostile-client item in td-vmm.
4. Admit the GL extension (amending `TRUST.md`), its jail mounts and
   library path, and the GPU environment profile. The extension is
   mounted only for a launch whose grant is in effect.
5. Add the `devices=dri` grant.
   - Its parts: the roster gate, `td-render`, the `/dev` row, the `/sys`
     view, the compositor's reset query, and Firefox's policy.
   - It amends `td-compositor/DESIGN.md`, `td-authd/DESIGN.md` and
     `applications/jail.md` as "The render-node grant" and "Firefox"
     list, and `applications/resource-caps.md` with premise 6's
     browser GPU-memory exception ("Device memory").
   - It first records whether the kernel bounds GPU memory ("Device
     memory").
   - It meets hardware WebRender, hardware decode and the denied path on
     both machines using CPU composition, and the hostile-client item
     again.
6. Add direct scanout on overlay planes. This meets smooth fullscreen
   video, direct scanout, trusted drawing and the hostile-client item
   again.
7. Measure CPU composition cost on both machines, windowed video at
   native resolution, and record it.
8. Build `td-gpu`, in these steps:
   - the crate, its `DESIGN.md` and offline encoders;
   - device access, its roster entry and the selftest;
   - composition;
   - tiled modifiers;
   - then NV12.

   This meets smooth windowed video if increment 7's measurement did
   not, and the hostile-client item again.
9. Later: `wp_viewporter`, NV12 overlays for video, and
   `wp_presentation`.

## Unverified

Each item is settled by the increment that relies on it, before that
increment claims anything:

- **Firefox:**
  - the exact `about:support` labels;
  - whether the pinned Firefox's RDD broker admits the `/usr/lib` tree,
    as upstream's does;
  - whether Firefox's startup probe needs the PCI bus symlink once EGL
    succeeds;
  - whether Firefox sets an opaque region on its toplevel, and whether
    it presents `XRGB8888` or `ARGB8888`;
  - how much linear rendering costs radeonsi in WebRender.
- **amdgpu and the kernel:**
  - whether VCN decode output is linear;
  - whether amdgpu's and TTM's fault paths can raise `SIGBUS` on a
    mapped dmabuf under memory pressure (the copy helper contains it
    either way);
  - whether amdgpu's command submission applies implicit sync to an
    imported buffer, and whether a submission can opt out;
  - how to prevent a client-dependent wait at pin time or on a
    kernel move fence ("Client buffer pinning");
  - whether the Framework's overlay planes can sit above its primary.
    On the T14s the primary reports 2, both overlays allow 0 through
    254 and the cursor reports 255.
- **Cost:**
  - the copy path's per-frame cost.
