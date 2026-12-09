# Hardware rendering

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

td will never need Mesa: the runtime brings the client GL stack. td's
side decomposes into (1) a DRM/KMS output backend — atomic modeset, dumb
buffers, page-flip vsync — still software-rendered but with real display
control; (2) `zwp_linux_dmabuf_v1` import for direct scanout of an
eligible fullscreen surface; and (3) GPU composition, which needs a
userspace driver stack td will not write and which the first two are
chosen so as never to require.

But "the seam is small" is only true for direct scanout. On a tiled
desktop, surfaces overlap, KMS has a bounded number of planes, and a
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
fd, and any dmabuf that must be CPU-read is `mmap` plus
`DMA_BUF_IOCTL_SYNC`. That is a **class** of its own in `UNSAFE.md`: not
another syscall-instruction one-shot but a *lifetime-carrying mapping*.
`unsafe/td-compositor.md`'s mapping-class subsection budgets a mapped-region
abstraction with a pinned length, a `Drop`-based unmap, a lent slice
rather than an escaping pointer, and confinement tests in the
`BorrowedFd` guard style. Refusing `mmap` forever is the one way td
could actually paint itself into this corner.

What to change now, while it is cheap — and nothing more:

| today | change |
|---|---|
| a surface owns copied XRGB pixels | store a buffer abstraction; copied pixels become one variant (`ShmSnapshot`) beside a future `Dmabuf { planes, fourcc, modifier, fences }` |
| **every buffer is released immediately** | introduce buffer leases and completion. This is the decision most likely to force invasive change: a dmabuf may not be released at commit — only when GPU work finishes or its scanout is replaced and the page-flip event arrives |
| the renderer writes around `/dev/fb0` assumptions | put scanout behind an `OutputBackend` with `dimensions`/`supported_formats`/`begin_frame(damage)`/`present`/`poll_events`; define `paint` as *submit* (fbdev completes synchronously, KMS completes at flip) so no caller assumes pixels are on glass when it returns |
| resource caps counted in CPU bytes | account per buffer type and per outstanding lifetime |
| dmabuf "refused" | say "not advertised in the software phase" — refused until KMS, not refused as identity |
| one implicit output | give output an id, dimensions, scale and transform even with one at scale 1 |
| `/dev/dri` simply absent | an explicit `devices=dri` policy branch, parsed and refused (`applications/jail.md`) |
| software env vars | keep them strictly per runtime-major and removable, never compiled in |

The buffer row: `td-compositor/src/buffer.rs` holds a `SurfaceBuffer` whose one
variant is `ShmSnapshot`; linear CPU bytes and opacity are questions
asked of the buffer rather than fields read off it, and
`ShmSnapshot::new` holds the packing, non-zero-dimension and format
invariants the renderer and that opacity rule rely on — the format one
because a third `wl_shm` value would blend where it ought to draw
opaque, a changed appearance with no error anywhere. The reach of that
is exact and smaller than it sounds: adding a variant is a compile error
at each accessor, not at each caller. The accounting row is the seam
that makes a CALLER change.

The accounting row, in its UNIT half. Nothing counts a surface's bytes.
`Surface::charge` answers a `BufferCharge`, and the scene's surface
total, its inactive-subsurface reservations, the per-client cursor
allowance and the per-client copied-buffer ceiling each hold one and are
each checked against a ceiling fed one — the four sites a second kind
breaks. The readiness evidence's resource high-waters are split out of a
charge rather than denominated in one. It carries two quantities per
kind — `host_bytes` held and `held` buffers — per buffer type AND per
outstanding lifetime, and the second is not derivable from the first.

The row's other half, a CAP per outstanding lifetime, is not built and
is the leases row's. Holdings are counted and reported; no ceiling bounds them.
Today every copy is released at commit, so holdings track live surfaces
and `MAX_OBJECTS` already bounds those: a cap loose enough to change
nothing could not be tested, and one tight enough to fire would be new
policy refusing clients that work now. The resource that will need
bounding is an outstanding lease, which the leases row introduces — and a kind
carrying a lifetime cost adds a field `fits` must name, so the leases row cannot
skip the decision silently.

The property that makes it a caller change: no ceiling compares a
total. Each names its limit per kind as a `BufferCeiling` literal, and
`fits` destructures both sides without `..`. Adding a `Dmabuf`'s fields
breaks eight places inside `buffer.rs`; answering them there requires a
`device_bytes` limit, which then breaks all four ceiling sites until
each says what it allows of the new resource. A ceiling that summed host
and device bytes would add different things; one that kept counting
only host bytes would be unbounded in the resource that ran out, and
neither is a decision an accessor can make for it.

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

The confinement test names `SETPLANE` and `ATOMIC` as ABSENT, so the
backend adds each by amendment rather than arriving with a module that
already has them; a test naming an admitted request as absent asserts
nothing while still passing. Read the test, not this sentence, for what
it pins.

The DRM/KMS output backend's MAPPING half: the swap chain's two buffers
are dumb buffers at the chosen mode's size, mapped through `mmap`, which
is a rostered, confined surface with a region type owning its unmap —
`unsafe/td-compositor.md` records it against the shape budgeted there.
The QEMU boot check asserts that the stride frames are rendered at
covers the output's width.

The DRM/KMS output backend's MODESET half: the backend takes DRM
mastership, registers both buffers with `ADDFB2`, drives the discovered
connector from its CRTC with `SETCRTC` onto the first, and then reads
the CRTC BACK with `GETCRTC` — because `SETCRTC` answering success is a
weaker claim than the CRTC showing what was asked for, and a driver that
kept the previous framebuffer would answer success while displaying the
old picture. Reading it back is the strongest statement about what is on
a screen that a headless process can make.

The routing that restore puts back is READ rather than assumed. No
ioctl reports a CRTC's connector set, so the backend walks the reverse
mapping — connector to encoder to CRTC — under the mastership it just
took. Substituting the connector it is about to drive gives the same set
only when one sink is connected; on a two-monitor card it would restore
the wrong one and leave the other dark.

When a start fails after the modeset, everything is restored in an order the
types carry: the CRTC is restored, then mastership is released, then the
framebuffers are unregistered. Only `SETCRTC` is flagged `DRM_MASTER`;
`ADDFB2` and `RMFB` need no master, and `RMFB` on a live framebuffer does not
fail — the kernel disables the CRTCs using it, as the DRM ABI requires. What
the order buys is that the restore, a `SETCRTC`, still has mastership when it
runs, and that the screen is not blanked and then repainted on the way out. A
running backend lives until the process exits, where `drm_lastclose` restores
the fbdev client.

The DRM/KMS output backend's PAGE-FLIP half: the backend is NOT
complete. It is specified as "atomic modeset, dumb buffers, page-flip
vsync", and the backend uses the LEGACY `SETCRTC`-plus-`PAGE_FLIP` pair.
`MODE_ATOMIC` is still absent and is what replaces both once more than
one plane is in play. The KMS backend sets a mode onto the first of two
dumb buffers, then queues each frame with `MODE_PAGE_FLIP` and learns of
its completion on the card descriptor. That is what makes a sequence of
pictures a display rather than one modeset.

A completion is matched to its frame through the ABI:
`DRM_IOCTL_MODE_PAGE_FLIP` takes a `u64 user_data` and the kernel copies
it verbatim into the completion event. `FrameId` is that `u64` as a
type, and both `Submission` and `OutputEvent` carry one. The runtime
accepts only the completion of the frame in flight, or the late one of a
frame the watchdog recovered, and the compositor prints its boot flip
marker only after it accepted one, so the marker is the round-trip
rather than a constant. Frames are numbered from 2, so a kernel echoing
a zeroed `user_data` has nothing accepted.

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

The leases row is not built: there are no leases and no completion, and td still
gives a buffer back the moment it stops needing the bytes — because it
copied them, because it declined to keep them, because a newer commit
replaced them, or because the surface or subsurface went away. td does
already hold one uncopied: a synchronized subsurface's buffer waits from
its own commit until td applies, replaces or discards it, so a client's
buffer already crosses that gap without anything calling it a lease.
`td-compositor/DESIGN.md`'s subsurface section is the one place the ends
of that hold are listed. td still decides the moment itself, in one
function, `give_back_buffer`, so the dmabuf answer has one place to go.
After dmabuf a dropped buffer stops being a protocol discourtesy and
becomes retained GPU memory. `td-compositor/DESIGN.md` carries the
serial check the release sites share and the three paths that
deliberately release nothing.

Three seams are already right and must stay: `Scene::render` is pure
bytes-in-bytes-out and needs nothing; `framebuffer.rs` is already the
only module that touches the device; and `server.rs::copy_buffer` is the
single buffer-ingestion point — do not let a second pixel path grow
elsewhere.

The seccomp filter needs **no change**, and that is an underappreciated
payoff of the deny-list decision: `ioctl` is allowed except the two
terminal requests, so DRM and dmabuf ioctls already flow. Record it as a
constraint — no future tightening may blanket-deny ioctl ranges without
checking DRM. Request-level DRM allowlisting in classic cBPF would be
brittle across driver versions; render-node visibility is the stronger
boundary. The jail will also need read-only `/sys/class/drm` and
`/sys/dev/char/<maj:min>` views for Mesa's device discovery — make that
list a data table now so adding them is a row.

Kernel: `DRM`, `DRM_VIRTIO_GPU`, `DRM_VIRTIO_GPU_KMS` and
`DRM_FBDEV_EMULATION` are already pinned, the 7.3.1 virtio-gpu driver
advertises `DRIVER_RENDER`/`MODESET`/`ATOMIC`, and there is no separate
`CONFIG_VIRGL` symbol — the capability is dormant only because QEMU runs
without VirGL. **Step 1 needs zero new kernel symbols.**

---
