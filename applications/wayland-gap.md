# The Wayland protocol gap

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

The compositor always advertises exactly ten globals: `wl_compositor` v4,
`wl_subcompositor` v1, `wl_shm` v1, `wl_output` v4, `xdg_wm_base` **v1**,
`zxdg_decoration_manager_v1` v1, `wl_data_device_manager` v3,
`zxdg_exporter_v2` v1, `zxdg_importer_v2` v1,
`wl_seat` v7. An eleventh, `zwp_linux_dmabuf_v1` v4, follows them only
while the compositor names a render node: the driven card's, or vgem's
in a test boot (`td-compositor/DESIGN.md`, "A dmabuf is imported").

`the_registry_advertises_exactly_the_globals_td_serves` pins the name,
order and version of each of the ten against `advertise_globals`, and
`dmabuf_is_advertised_only_with_a_render_node` the eleventh's condition,
so the next change to the list reds a test in the crate rather than
silently falsifying this paragraph.

Three facts the obvious assumptions miss, all checked in
`td-compositor/src/server.rs`:

- **`wl_shm` advertises ARGB8888 *and* XRGB8888**, and
  premultiplied alpha is software-blended into the XRGB framebuffer — so
  GTK's client-side decoration shadows and rounded corners have a path.
  This is the single largest piece of good news in the gap analysis.
- **Pointer axes are implemented and the gate is per event**: `axis`,
  `axis_source`, and `axis_discrete`, with the deprecation at v8
  reasoned about in a comment. In `pointer_messages` the `version >=
  WL_POINTER_AXIS_EVENTS_SINCE` block wraps only `axis_source` and
  `axis_discrete`, and the bare `axis` is pushed outside it, so every
  version receives it; the caller gates only `wl_pointer.frame` at ≥5,
  which is right because `frame` did arrive in v5. It is covered:
  `pointer_worker_encodes_frames_versions_and_shared_serials` asserts a
  version-4 pointer receives the bare axis event while a v7 one gets the
  full triple plus `frame`. Do not gate all three at ≥5 together: a
  client binding `wl_pointer` at v1–v4 would get no scroll at all.
- **Client cursors are rendered** at the hotspot, with per-surface
  contents, a per-client 1 MiB bound, focus-scoped.

`xdg_positioner` and `xdg_popup` are implemented: the positioner's rules
are recorded and copied at `get_popup`, the popup is placed by anchor,
gravity and offset — by its window GEOMETRY's corner, so a toolkit's
shadow margin does not displace the menu — and it floats over its parent
rather than joining the layout: drawn above every window, hit-tested
before the tiles but not over td's own bar, held to the protocol's
requirement that it abut its parent, stacked by td's own order rather
than by an object id libwayland recycles, and dying with its parent
along with any submenus hanging off it. Hovering a menu counts as
hovering the window that opened it, since focus-follows-mouse
deactivating that window is how a toolkit is told to close the menu.

Constraint adjustment flips, slides, and resizes a popup in protocol
order against the visible parent's usable output. The grab takes the
KEYBOARD, and a press outside the chain closes it. td signals its own
dismissal: every popup a take-down cascades over is sent
`xdg_popup.popup_done`, deepest first, so a menu whose window went is
not open as far as its client knows — and is unmapped at the same time,
as the protocol makes those one act, so a client that misses the event
and repaints is refused rather than handed its menu back. A menu that
can never be placed is told sooner and by the same event: a popup whose
parent is already gone when it makes its initial commit is dismissed AT
that commit rather than configured, so td stops inviting a buffer it has
already decided to decline, taking the submenus the scene is holding
down first, as any cascade does. Answering an initial commit with a
dismissal rather than a configure is a deliberate divergence from
xdg_surface's unconditional wording, recorded with its reasoning in
`td-compositor/DESIGN.md` §3. Where the parent is still there, a re-map
gets its serial back but not a second placement, which `xdg_wm_base`
version 1 has no event to revise. The topmost grabbing popup has
keyboard focus, which is what the protocol requires of one, bounded two
ways that are td's own and recorded as divergences: the menu must have a
pixel on screen, and it must hang off the FOCUSED window. The second is
what makes a grab safe to honour — without it a background client could
take every key typed with no way for the operator to get the keyboard
back — and it leaves the two gestures that move focus as the way to take
the seat back. A menu can be driven with the arrow keys and closed with
the Escape its own client sees. Focus-follows-mouse is suspended for the
length of a grab, so the window under the menu is the one that has the
keyboard back when it closes. A press with none of the grabbing menus
under it closes them, deepest first, and the press is consumed rather
than also delivered — except for the grab-owning client, which the
protocol gives its own pointer events as normal. What remains of THIS
row is a chain on a workspace SWITCH.
`td-compositor/DESIGN.md` §3 lists what is still open across all of
them — reposition, with the unenforced "parent must be mapped first"
rule and the dismissal cascade's placement-versus-object-graph gap
recorded beside it.
Conformance beside them: `xdg_wm_base`'s error codes are raised on the
shell object rather than on the xdg_surface the request arrived at, that
shell object may not be destroyed before the surfaces it made, a second
role object on one xdg_surface is `already_constructed`, a surface's
role kind outlives the role object that carried it, and a menu may not
be destroyed while a submenu hangs off it. A popup's parent edge is also
broken rather than left holding a number when the surface it names is
destroyed, so a reissued id cannot re-parent a menu onto a window that
never opened it. The renderer's depth bound stays regardless: it is
termination, where the rules above are only a reason to expect no cycle.
`set_window_geometry` is honoured as a crop on both the paint and the
hit test, with the two divergences it takes recorded in
`td-compositor/DESIGN.md` §3. `wl_surface.attach`'s x and y have the one
role that has a use for them, the cursor whose hotspot the protocol
decrements by them; a tile ignores them.

| interface | td state | class | cost |
|---|---|---|---|
| `xdg_surface.set_window_geometry` honoured | **present** | — | The geometry is the crop: a tile draws the client's own rectangle from its own origin and a pointer arrives in the client's coordinates. Two deliberate divergences, both in DESIGN.md §3 — the surface intersection is taken where it is used rather than frozen at the applying commit, and a geometry naming no part of the surface leaves the whole surface standing rather than cropping to nothing |
| `wl_shm` ARGB blending | **present** | — | verify with a golden |
| `wl_subcompositor` | **present** | — | Version 1 implements nested compound windows, parent-commit application of association/position/z-order, synchronized and desynchronized commits with recursive inherited synchronization through clean intermediate nodes, exact sibling validation, permanent role-kind and inert-object lifecycle, recursive rendering and child-local hit testing. A compound is clipped to its root's owned client rectangle, so signed children cannot cover compositor chrome or another tile. Parent plus synchronized descendants, and a parent-destruction cascade, mutate and settle under one runtime lock; their wire events wait until that lock is released. Cached callbacks are retired on teardown and cached input regions remain inside the aggregate quota |
| `wl_data_device_manager` v3, selection | **present** | — | Versions 1–3 bind one seat clipboard. Selection offers follow client keyboard focus, precede `wl_keyboard.enter`, survive focus changes between one client's surfaces, and become stale on cross-client leave or replacement. Server-created ids, MIME strings, retained offers, incoming descriptors and the cross-client seat queue all have explicit ceilings. `receive` preserves the supplied open-file description and rechecks current source identity and destination focus before forwarding exactly one descriptor to `wl_data_source.send`; a lost race or stalled source closes it as EOF. Source generations close id reuse. Replaced sources receive `cancelled`, source destruction/departure clears the selection, and version-3 DnD sources are immediately cancelled while older and NULL-source requests remain explicit no-op divergences because drag-and-drop is deferred |
| `xdg_positioner` + `get_popup` | **present** | — | Rules recorded and copied at `get_popup`; anchor, gravity and offset resolved on independent axes; the popup floats over its parent, above the tiles and below td's own bar, hit-tested first (though never over the bar), placed by its window geometry, required to abut its parent, stacked by td's own order, and relative to the parent so a submenu hangs off the menu that opened it. A null parent is refused (td implements no protocol that could supply one later) and a zero-area anchor rectangle is accepted as a point |
| popup grabs + dismissal | **part** | **U** | 1,200–2,000, ~1,300 spent — `popup_done` is sent for every popup a take-down cascades over, deepest first, which is the order the protocol makes a client destroy nested popups in; a menu whose window went is not left open to its client. The surface is UNMAPPED with it, which the protocol makes the same act: the configure tracker is reset, so a client that ignores the event and repaints gets `unconfigured_buffer` instead of its menu back, and the runtime refuses to place a menu it has recorded as over, so a commit already in flight when the press landed is dropped rather than painting the menu back over a grab that has gone — the dismissal is enforced rather than advised. A popup whose parent went before its own initial commit is dismissed AT that commit rather than configured and then refunded, taking the placed submenus down with it, deepest first, and one that maps again under a live parent gets the xdg_surface serial alone, since version 1 has no event that may revise a placement. `grab` is recorded and checked. The chain is walked to a toplevel rather than read one level deep, since a menu whose window went keeps both its grab and its role object and would otherwise go on lending grabs to submenus opened under it. Only an ungrabbed popup parent is an error, `invalid_popup_parent` on the shell object; a chain that is dismissed, orphaned or gone gets the dismissal the protocol asks for instead of a closed connection. `invalid_grab` refuses a grab after the popup has ever been mapped, and the seat must name a `wl_seat`. The grab takes the KEYBOARD: the topmost grabbing popup has focus, read off the same stacking order the paint uses, and bounded two ways td records as divergences from the protocol's "always" — the menu must have a pixel on screen, and it must hang off the focused window. The second is the operator's way back: without it a background client's popup would be an inescapable keystroke sink, since the override outranks click-to-focus and `Super+arrow` and a grab suspends focus-follows-mouse. The seat's record is dropped when a mapping ends, and separately when the popup object or its surface is destroyed, so neither a menu painted back nor a reused id holds a grab it never asked for. Focus-follows-mouse is suspended for the grab's length, so the window under the menu is what focus falls back to. What is NOT enforced is that the parent is the topmost grabbing popup — the protocol names no error for it, so a branching client gets the keyboard on whichever branch it mapped last. A PRESS is routed through a grab too — motion and the wheel are not, and still go to whatever the pointer is over: a press with none of the grabbing menus under it closes them, deepest first, taking the pixels down and sending `popup_done`. "Outside" is a question about the chain — a grabbing menu survives a press on itself or on anything hanging off it, so a submenu's own press does not close the menu it hangs off — and the set asked is the seat's unfiltered, so a menu that holds no keyboard is still one a press ends. The press is CONSUMED rather than also delivered, since closing a menu must not click what it covered — except for the grab-owning client, which the protocol gives its pointer events for all of its surfaces as normal, so only somebody else's press is td's to take. Everything that decides a dismissal happens on the thread that read the press — grab, pixels, focus, the configure reset and the record that the menu is over — because a record left for another thread leaves a gap a client's own commit paints the menu back through. Only the wire event is the client's seat thread, since addressing it needs that client's registrations; the delivery carries the xdg_popup as well as the surface so that thread can prove the surface still wears the menu the press was about, and it holds the outbound lock across that lookup so `popup_done` cannot cross `delete_id` — never the registration lock, which the runtime takes with the runtime lock held, and which a blocking socket write must therefore not span. One cost is recorded: the byte ceiling is refunded on destroy rather than on dismissal. What is NOT dismissed yet is a chain on a WORKSPACE SWITCH. The input-event serial is read and not checked: td keeps no ledger of issued input serials to check one against |
| popup protocol conformance (error object, permanent role, `not_the_topmost_popup`, `defunct_surfaces`, `already_constructed`) | **present** | — | `xdg_wm_base`'s errors name the shell object rather than the xdg_surface they arrived at, and it outlives the surfaces it made so that id stays meaningful; a surface's role kind outlives its role object, so a former menu cannot come back as a tiled window; and a menu may not be destroyed before the submenu hanging off it |
| shell edges across id reuse | **present** | — | Neither shell edge keeps a number the client has back: a popup's parent edge is broken when the surface it names is destroyed, and a wl_surface's role edge is retired when its xdg_surface is. So a reissued id cannot re-parent a menu onto an unrelated window, commit a surface through a stranger's role object, close a popup cycle, or answer a `not_the_topmost_popup` scan for a submenu that does not exist. Per surface rather than a sweep, so one window closing leaves other windows' menus alone. The byte accounting it left open is the row below |
| popup byte accounting across a cascade | **present** | — | A take-down reports the menus it dropped and the client's ledger gives back exactly those, rather than a second walk of the parent edges — which by then reads the edges that walk removed. An application that opens and closes menus is not charged for buffers td discarded, and so does not approach its own ceiling for holding nothing. All three refunds are reachable, including the one at `wl_surface.destroy`, which looked dead: `get_popup` refuses a parent with no role object, so no new menu can hang off a window whose toplevel has gone — but an existing one only has to be REPAINTED, since its popup object outlives the toplevel and puts the placement back in the scene. Dismissal unmaps, so that repaint is a whole mapping again rather than a bare attach; it reaches the same refund by a longer road |
| popup constraint solving (slide/flip/resize) | **present** | — | The six version-1 adjustment bits are applied in protocol order, independently per axis, against the usable output in the mapped parent's coordinates; unknown bits remain inert permissions |
| client cursor rendering | **present** | — | — |
| `zxdg_decoration_manager_v1` (answer `server_side`) | **present** | **U** | Suppresses CSD, fits tiling, and removes most of the geometry problem for cooperating apps. One divergence, deliberate: `destroy` asks the compositor to stop decorating, and td keeps drawing the band because it is layout rather than a decoration td can withdraw |
| `zxdg_exporter_v2`/`importer_v2` | **present** | — | Version-1 exporter/importer globals issue 128-bit random fixed-width bearer handles for currently constructed toplevel surfaces and retain no unknown or oversized handle. Foreign and ordinary toplevel requests share one cycle-checked parent relation: a mapped child joins its mapped parent's workspace and run, grouped overlap keeps the highest child focused, and unmapping bypasses a parent without restoring it on remap. Export revocation batches all of one importer's affected generations into one bounded asynchronous delivery and removes relationships in one pass; generation checks close object-id reuse without letting a stalled importer block its exporter or the runtime. The handle authenticates no application identity: private portal policy still owns that decision |
| `zwp_primary_selection_v1` | absent | C | ~1,000 |
| `xdg_wm_base` v2→v6 | v1 | C | 1,000–1,800 after popups |
| `wp_viewporter` | absent | C at scale 1 | 1,500–2,500 |
| `wl_compositor` v4→v6 | v4 | C | 500–900 |
| `xdg_activation_v1` | absent | C | 1,500–2,500 |
| `zwp_idle_inhibit_v1` | absent | C | 800–1,200 — **not** needed for `.Inhibit`, which uses the private `create_idle_inhibitor` so the inhibitor is attributed to the app rather than to the portal (`applications/portals.md`). Never advertise it on a jailed connection |
| `zxdg_output_manager_v1`, `wp_single_pixel_buffer_v1` | absent | C | ~800 each |
| `zwp_relative_pointer_v1` + `pointer_constraints_v1` | absent | app-specific | 2,500–4,000 |
| `zwp_text_input_v3` / `input_method_v2` | absent | **R** until an IME exists | 3,000–5,000 each |
| `wp_fractional_scale_v1`, `wp_presentation` | absent | **R** at scale 1 | — |
| `zwp_linux_dmabuf_v1` v4 | **part** | **U** for GPU clients | Advertised only while the compositor names a render node; linear `XRGB8888`/`ARGB8888` imported and composited on the CPU. GPU clients also need the render-node grant (`applications/hardware-rendering.md`, "Accepting GPU buffers") |
| `linux-drm-syncobj` explicit sync | absent | **R** | clients use implicit sync |
| touch, layer shell, output hotplug, Xwayland | absent | **R** | — |

**B** blocks a first window, **U** blocks a *usable* one, **C**
cosmetic, **R** refused.

**dmabuf is advertised only for what td can composite.** Advertising it
and rejecting every useful format is worse than letting clients pick the
shm fallback immediately. So only formats and modifiers the CPU
composition path reads are advertised, today `XRGB8888` and `ARGB8888`
with `LINEAR` (`applications/hardware-rendering.md`).

## Software rendering

The runtime's Mesa can present through `wl_shm` with no dmabuf: against
a registry with neither dmabuf nor `wl_drm` advertised and with
`LIBGL_ALWAYS_SOFTWARE=1`, a Wayland-EGL client on the pinned Platform
reports `GL_RENDERER=llvmpipe` and commits a `wl_shm` buffer. That
experiment ran under Flatpak, which mounts the GL extension; the base
Platform alone has no driver, so a td jail without the extension gets no
EGL at all (`applications/hardware-rendering.md`, "Client drivers"). The
pinned Firefox deploy likewise attaches shm buffers against a no-dmabuf
compositor, rendering with its own Software WebRender.

**GTK4 with no GL at all is the designed configuration, not a
fallback.** `GSK_RENDERER=cairo`
plus `GDK_DISABLE=gl,vulkan,dmabuf,offload` gives a pure-CPU renderer
submitting shm buffers; GTK3's default renderer is already cairo; and
Firefox's Software WebRender presents via shm natively. What still fails
is `GtkGLArea`, Vulkan, dmabuf offload, and hardware video — which is
darktable's OpenGL darkroom view, so darktable is a *later* and less
certain target than Firefox.

Do **not** rely on `MOZ_WEBRENDER=0`; current Firefox treats
`MOZ_WEBRENDER` as an enable input and has its own Software WebRender
fallback. Select it through a per-profile policy and prove the result in
`about:support`.

The env policy is a small **per-runtime-major table** reviewed when a
new major is first installed, not one global set, because each yearly
runtime rebases Mesa and GTK.

## Budgets

The browser-scale compositor boundary retains the 512-object cap. One client
may retain at most 256 shm pools, params planes and GPU buffers, each a
descriptor td keeps open, and all clients together what the process's limit
of open files leaves (td-compositor/DESIGN.md, "Descriptors"). A pool's
declared size costs td nothing and has no cap of its own. The charge follows
each pool resource through live buffer
objects, pending attaches and synchronized subsurface caches after the pool
object is destroyed. A resize raises one monotonic declared charge shared by
the pool and every buffer created from it; an older buffer cannot partially
refund that charge, which leaves only with the last reference. The compositor
also enforces a budget tied to the output size for the pixels it retains from
the client's toplevel, popup and subsurface images (td-compositor/DESIGN.md,
"Wayland surface").

Every non-cursor buffer commit is checked before copying against twice the
scale-1 output's width and height; synchronized child commits receive the same
check when cached and again when applied. The factor admits client-side shadow
and decoration extents outside an XDG window geometry while keeping the bound
derived from the actual output; the independent copied-surface byte ceiling
still applies. Cursor surfaces keep their tighter 256-by-256 rule. At most 128
synchronized subsurfaces may hold an unapplied
commit and at most 256 frame callbacks may be pending, including those held
until their commit's paint is on glass. A compound scene transaction retains
at most 2,048 events and 256 KiB of encoded event bytes, including no more
than 512 buffer releases, before the runtime lock is released. Exact
saturation and last-reference regressions pin every limit. Ordinary
surface destruction also retires all of its pending callback objects in
one bounded transaction; the regression holds client output stalled
while proving that scene teardown released the runtime lock before the
transaction flush. A malformed or greedy client is disconnected without
taking the compositor down.

The deterministic offline-document lifecycle records Firefox's object, pool,
declared-shm, callback, synchronized-commit, queued-event, queued-byte,
copied-byte and copied-buffer high-water marks on every td-vmm boot and rejects
the record if any compiled ceiling is crossed. Startup requests a fifth
simultaneous pool resource, and the staged physical-input trace, with a
native Firefox cursor and context menu, reaches nine retained pools, far
under the 256 a client may hold. Item 10 adds a five-minute mixed workload, but the
structured resource record is the first-window snapshot rather than a
post-soak high-water query. A cap change therefore needs explicit
resource evidence from the broader run.

And a performance caveat that belongs in the claim rather than in a
surprise: the renderer copies client pixels and software-composites the
whole scene into fbdev. A 60 fps 1080p Firefox is several hundred MiB/s
of memory bandwidth. **"Draws a window" does not imply watchable video.**

---
