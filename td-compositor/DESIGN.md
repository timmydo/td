# td UI stack

This is the normative design for td's graphical stack. The first increment is
a deliberately narrow, software-rendered Wayland environment for the td-vmm
system profile. It proves the kernel, seat, compositor, protocol, image, and
boot-service seams without importing a second native build ecosystem.

## 1. Stack and trust boundary

The target stack is:

```
Linux devtmpfs + sysfs + fbdev + evdev
  -> td-seatd
  -> td-compositor
  -> td-ui-demo and later wl_shm Wayland clients
```

`td-seatd` is a root oneshot for one permanently configured local seat, and
in its `watch` mode the root daemon `[seat-watch]`, which gives each evdev
node that appears later the same assignment, and each playback node the
audio account's (`applications/audio.md#the-daemon-and-its-account`). It
creates the private human runtime `/run/user/1000` and the compositor's
`/run/td-compositor/1000` below root-owned parents. It selects one DRM
card: the lowest-numbered `/dev/dri/cardN` with a connector reporting
`connected`, else the lowest-numbered, and names it at the root-owned
link `/run/td-seat-card`, which the compositor opens. vgem's card is
never selected: the kernel builds vgem in as a GPU stand-in for tests,
it may take `card0`, and seatd knows it by its sysfs device's
name or that device's driver's (`vgem`), never by a number. A machine
whose only card is vgem's has none and falls back to the framebuffer,
and a card whose sysfs identity cannot be read fails selection rather
than count as drivable. vgem's card and render nodes stay as the kernel
makes them, `root:root` 0600, and seatd grants them to no one, so only
root can open them ("A dmabuf is imported"). The `probe-access` boot
check runs as the human without the graphical session's render group
and requires every card and render node to refuse access. Seatd selects once,
at boot: a display turned on later does not move the choice, and a card
that registers later stays root's until the next boot. A link whose card
has gone is an error rather than the framebuffer fallback. It validates
the framebuffer, that card and the evdev nodes as character devices, the
evdev nodes of input major 13, assigns them to compositor UID/GID 993
with mode 0600, and verifies the result. Any other card stays root's.
The human cannot open those devices. The card is optional: a framebuffer
with no card has no link and boots with `card=none` on the ready line.
The kernel builds in simpledrm (td-install/ENCRYPTION.md "Keyboard
console"), so a UEFI GOP display is itself a card, simpledrm's `card0`,
and a machine has none only when its display has neither a UEFI GOP
framebuffer simple-framebuffer can describe nor a td driver, or when it
has no display at all. A card that appears after assignment is not taken
as assigned: the compositor cannot open it until the next assignment.
The compositor names the selected card's render node to dmabuf clients
and keeps display composition on its own card ("A dmabuf is imported").
Only for the selected amdgpu PCI device, seatd assigns its sole render
node to root and the launch-only group 983, mode 0660. The human's
graphical programs and their shell descendants get that group. The
paired compositor service receives it for its copy helper, and Firefox
receives it when its workload qualifies
(`applications/hardware-rendering.md`, "The render-node grant").
Seatd pins the discovered inode with O_PATH and O_NOFOLLOW, checks the
device and ownership, changes group then mode through /proc/self/fd
and verifies the published node again. It accepts root-owned mode
0600 with group 0 or 983, or an already complete assignment. A failed
assignment is logged and does not block display startup. Other render
nodes stay root's. seatd also
assigns playback, capture and mixer nodes to the audio account and
creates `/run/td-audio` and `/run/td-voice`.
`applications/audio.md#the-daemon-and-its-account` owns that boundary.
There is no multi-user arbitration, VT switching or live seat
reassignment. The watcher handles evdev and audio hotplug. Deployment reboot discards
earlier open descriptors. "Input hotplug", under "Physical
secure attention", specifies evdev hotplug and records the repository
owner's decisions on it.

Assignment uses safe std path ownership and permission operations, with a
check/use window between rejecting a symlink and changing the node. The fixed
`/dev` and `/run` parents remain root-owned, so unprivileged identities cannot
replace checked device or runtime entries. Supporting hot reassignment would
require a separately reviewed descriptor-based syscall surface.

`td-compositor` runs as service UID/GID 993. It opens the assigned framebuffer
and evdev nodes, renders software pixels, and reads Linux input events. Its
Wayland, private portal, optional control and application-readiness sockets
live beneath the compositor-owned runtime directory. Stock sockets permit
cross-UID connection. Public Wayland admits the human, the live installer
wizard's fixed UID 990 and application UIDs from the immutable deployment
table; control/readiness admit only human UID 1000 and the private portal
listener only UID 991. Root is refused;
diagnostics use the appropriate checked identity.
Mode 0666 avoids giving shared supplementary groups authority over service
state or devices; unrelated local UIDs can reach only accept-and-refuse.
These accepts run serially on each listener: a local connection flood can
consume accept/credential-check/close work, though it obtains no protocol
access or admitted client slot.

The authority flag selects one complete deployment profile: a root-paired
service with cross-UID sockets. Direct development mode has private sockets
and a direct launcher. The two mixed combinations are deliberately absent.
The root greeting and enrolled-session check precede devices and workers.
Readiness follows the initial framebuffer paint, opening every input node
startup admits (a USB device still probing is left to the hotplug poll) and
binding both Wayland listeners. The optional control socket binds before
that marker as well, and a failed bind is fatal.

All target-side UI code is dependency-free Rust built by td's pinned Rust
toolchain. The target closure contains no Mesa, libdrm userspace,
libinput, libudev, libseat, libwayland, Cairo, Pango, fontconfig, Meson,
Ninja, or pkg-config.

`td-ui-demo` is the second argv[0] entry point of the same dependency-free
multicall executable as `td-compositor`; the package installs it as a relative
symlink rather than storing or compiling the artifact twice. The invoked name
selects the client protocol loop, but the artifact contains both sides and is
not a privilege-separation boundary. Keeping the pair in one package avoids a
separate unsafe exception for the client half of wl_shm.

## 2. Hardware profile

The image drives the card td-seatd selects, simpledrm under td-vmm, through the KMS
backend of section 4, and falls back to the fbdev backend only on a machine
with no card. The kernel builds in the firmware framebuffer
(td-install/ENCRYPTION.md "Keyboard console"): a UEFI GOP display td has
no driver for becomes simpledrm's `card0`, which the KMS backend drives as any card,
one connector at the firmware's mode, its flips completed by the atomic
helpers' substitute vblank events since it has none. virtio-gpu, i915 and amdgpu
disable the firmware framebuffer before it registers, so where they drive
the display it stays their `card0`. A
native driver whose probe is deferred until after simpledrm bound
replaces it, but its card may then not be `card0` (DRM takes the lowest
free minor, and simpledrm's is freed only once nothing holds it open),
which td-seatd's selection allows for.
The fbdev backend drives `/dev/fb0`, exposed by the kernel's
DRM fbdev emulation. Width, height, and stride come
from `/sys/class/graphics/fb0`; the compositor refuses any format other than
32 bits per pixel and treats it as little-endian XRGB8888. Renderer tests pin
that interpretation against a file-backed framebuffer.

Panel brightness uses the dependency-free `td-backlight` crate, shared by
seatd and the compositor. The kernel-owned `/sys/class/backlight` entries
must resolve beneath `/sys/devices`; their brightness, maximum and type
attributes must be regular files. Discovery is bounded to 64 entries and
128-byte attributes. Native (`raw`) control wins over platform and firmware
interfaces, with lexical names breaking ties, so an Intel panel uses
`intel_backlight` ahead of an overlapping ACPI interface. No backlight is
normal on external displays and td-vmm; malformed or inaccessible controls
produce diagnostics without failing graphical boot.

Seat assignment delegates only that panel's `brightness` attribute to the
compositor identity, mode 0644. Other users can read it for diagnosis but
cannot write it; no parent, maximum, power or other sysfs control is delegated.
The same bounded discovery is used for assignment, probe and use. Sysfs and
its directory parents remain kernel-owned; this is the fixed-seat model
above, not hotplug support. No new syscall surface or root command channel
is involved. A compromised compositor can already blank its framebuffer;
backlight control adds no authority over another account or hardware secret.

After the first display paint, only the installed authority-paired compositor
initializes the panel to at least 60 percent, preserving a brighter setting.
This ordering repairs a dim inherited firmware/native-driver setting after
the modeset. Development and headless compositors do not touch host brightness.
Physical `KEY_BRIGHTNESSDOWN` (224) and `KEY_BRIGHTNESSUP` (225), including
repeat events, adjust by five percent, clamped to 5–100 percent and rounded
up to at least one hardware unit. Every write is read back. The keys work
on the lock and attention screens, and their press, repeat and release events
never reach Wayland clients or select a secure-attention operation. Security
key keyboard interfaces remain excluded. Native automation has no brightness
implementation. A short status notice shows the resulting percentage or
failure; startup and failures also go to the compositor log. The startup floor
is reapplied on compositor restart; brightness is not a persistent preference.

VOLUME. Physical `KEY_MUTE` (113), `KEY_VOLUMEDOWN` (114),
`KEY_VOLUMEUP` (115) and `KEY_MICMUTE` (248, a ThinkPad's F4 from its
`ThinkPad Extra Buttons`) are the compositor's, as the brightness keys are:
they work on the lock and attention screens, never reach a Wayland
client, and the keymap no longer names them. A step is five percent and
lands on a multiple of five, clamped to 0–100, and repeats while held;
either step unmutes. Mute toggles on the press alone, since a repeating
toggle would land wherever the key was let go. The compositor is an
ordinary Pulse client of `td-audio`
(`applications/audio.md#the-daemon-and-its-account`), admitted in the
output role the audio unit names its uid for: it reads and sets the
output's level and mute and hears the output change, and reaches no
stream. Two threads, on two td-pulse connections, keep the daemon off
the input path. `td-audio-control` takes keys from a two-entry queue the
input path only `try_send`s to, so a held key's repeats beyond it are
dropped rather than waited on; each key is a read, the writes it asks
for to the index that read named, and a read back, all within one
two-second deadline for the key, on a connection kept between keys. A
kept connection that fails before anything was written, as one to a
restarted daemon does, is retried once fresh inside that deadline;
nothing else is, so a key never lands twice, and a failure goes to the
compositor log. `td-audio-watch` holds a sink subscription and re-reads
the output on each sink event, so a change made by the CLI reaches the
bar; while the daemon is away it reconnects after one second, doubling
to thirty, and starting over only once a connection showed a reading.
Only the installed authority-paired compositor starts them, after giving
the runtime the key queue so no first reading is lost; a development or
headless compositor has no volume control and no field. A key's outcome
is a notice, `VOLUME 45%`, `MUTED` or `NO AUDIO`, shown at once, and a
console line, `TD-VOLUME level=45 muted=no` or `TD-VOLUME unavailable`,
written as one write beginning a line of its own. The physical-input
boot waits on those lines: it presses volume-down four times, each after
the last was applied, before Firefox's tone, and requires the recorded
tone at 80%, the cube of which is the amplitude td-audio plays. The
audit boot that repeats that input later on the same volume steps down
from the 80% td-audio kept, so its lines read 75% to 60%.

The mic-mute key toggles td-audio's microphone mute
(`applications/audio.md#reaching-the-hardware`, "The microphone mute")
on the press alone, through the same queue and connection: it reads the
one source the output role is shown, sets its opposite and reads it
back, touching no sink, and a daemon showing no source is `NO AUDIO`.
Its notice is `MIC MUTED` or `MIC ON` and its console line `TD-MIC
muted=yes`; a mic-mute key that fails is any audio key's failure, `NO
AUDIO` and `TD-VOLUME unavailable`, which no oracle presses it for. The
bar's field keeps showing the output, since only an output reading sets
it. Like the other audio keys it works while locked, so the locked
machine's microphone can be unmuted by anyone at it. Lock closes the
recording prompt. A remote viewer supplies its own audio. Neither a
locked screen nor remote input can start local microphone capture.

A status bar owns the top 24 rows. It is BUILT IN rather than a client,
because a client would need a way to be placed and to reserve space —
layer-shell, or a private protocol standing in for it — and none of that is
here. The tiling area is therefore the output minus those rows, and every
consumer of tiling geometry goes through one pair of helpers in `scene.rs`:
the renderer, the layout published to clients, and the pointer hit test.
That is not tidiness. Two of them disagreeing is a click landing on a tile
other than the one under the cursor, with nothing on screen to say so. It
half-happened while this landed: the two entry points left reaching
`layout.placements` directly were the `#[cfg(test)]` hit-test wrappers, not
the production one, so what it would have shipped is not a mis-aimed click
but tests measuring a geometry the compositor no longer used — the same
defect one step further back, since those tests are what certify the click.
A click anywhere in the bar's own rows reaches no tile at all. FULLSCREEN
fills the tiling area rather than covering the bar, which is deliberately
unlike i3 — a user-visible divergence from the window manager this is modelled
on, and the reason the reservation has a test of its own: fullscreen is the
one arrangement with no gap, so it is the only one whose pixels would reach
row 0 if the reservation were dropped.

The status line shows network, battery when present, load, CPU
temperature, memory, free disk space, uptime, audio output and a clock.
The battery field follows the network so it stays visible on narrow
screens. Each tick checks `/sys/class/power_supply` for supplies of type
`Battery`, excluding device-scoped batteries and packs reporting
`present=0`. Without a system battery the field takes no space.
`BAT 87%` shows the rounded mean of readable capacity percentages,
weighted by full energy when all those packs report `energy_full`.
If no present pack has a valid capacity the field reads `BAT ?`.

The audio field, just before the clock, is what the
volume threads last read: `VOL 45%`, `MUTE`, or `NO AUDIO` until the
daemon answers and whenever the watcher loses it; a key that fails
says so in its notice and leaves the field to the watcher. A press on
the field opens the sound panel, td-mixer, as the launcher's SOUND entry
does and only when that entry is shown, with the authority there, a
panel per press as per activation of the entry; a vertical wheel notch
over it steps the volume through the volume keys' queue, louder pushed
away, one step a report as one key press is, under the gates a
workspace notch has. A sideways tilt over it is the strip's. The
volume's own notice, which takes the line's place after each step, keeps
the field where the line draws it, so a run of notches keeps stepping
and a press still opens the panel; any other notice, a screenshot's,
takes it away. A wheel anywhere else over the bar still switches
workspaces.
Load is the one-minute average. Temperature is the hottest readable Intel
coretemp package or AMD k10temp die, rounded to whole degrees Celsius.
On AMD the control temperature is the fallback when the die channel is
unavailable. The bar samples these drivers under `/sys/class/hwmon` and
shows `TEMP ?` if neither supplies a reading. Load, memory and uptime come
from `/proc`. The clock samples `SystemTime` and reads ordinary timezone files.
The worker opens `/var/home`, the parent of the installed user homes, and
reads its filesystem with `fstatfs(2)`. FREE shows space available to an
unprivileged account, in the same binary units as memory. Memory is total minus
MemAvailable rather than minus MemFree,
which counts neither cache nor reclaimable slab and reads alarmingly low on
an idle machine. A reading that could not be taken shows its label with `?`
rather than vanishing, so a broken source looks broken instead of looking
like a machine with less to report; each field fails on its own, so a
garbled `loadavg` does not take the clock down with it. Both the bar's line
and the help sheet's rows are held to Unifont having every character they
spell, since Unifont draws whatever the outline face lacks.

The strip's first cell is the LAUNCHER'S BUTTON: a square as wide as the band
is tall, marked with three bars drawn as fills rather than a glyph, so it
needs nothing from the font. A free left press on it opens the launcher, which
makes it the pointer's `Super+Enter`, and the button is inverted while the
overlay is up, as the active workspace is. The press is taken where a press on
a cell is — after the ownership check, so a press a client was given is never
spent, and before the bands — and like a cell press it spends a wheel notch in
the same report. The runtime only NOTES it, and the input adapter opens the
overlay through the launcher's one door, the call a key takes, so the
overlay's keyboard capture follows it whichever device opened it and any
launch stays outside the scene lock except the application card's start
request, a nonblocking queue send made under the lock so that no window can
map between the card finding none and the request. The adapter asks only after
a report in which that device itself pressed a button. The button names no
workspace: a drop on it is a cancelled drag.

After the button the strip names the WORKSPACES, which is the one
thing on it that is not a reading. A workspace switch is otherwise invisible:
moving to an empty one leaves a bare desktop, and that is what the workspace
just left looks like from behind a fullscreen window, so an operator who
pressed `Super+7` by accident has nothing to tell them where they are. The
strip names every workspace holding a window, plus the ACTIVE one whether or
not it holds anything — a workspace exists in the layout's map as soon as
anything asks for it, so holding a root is what separates one somebody is
using from a number nobody has been to.

The active one is the strip's own two colours EXCHANGED. It needs no third
colour and no glyph beside the number, and inverse video says "you are here"
without an operator being told which of two shades of one hue means what. Each
cell is its number and a little air either side rather than a fixed column, so
a workspace costs the fields beside it sixteen pixels and not a reserved strip.
Each face centres a glyph's advance across its text cell, and the bar's test
holds Unifont's digits centred in theirs, so equal padding centres the number,
which the block of ink around an active cell would show if it did not.

After the workspaces, while an application's card entry has asked for a start
that has no window yet, the strip shows that LAUNCH in a cell of its own,
inverted as the active workspace is, before the status line: the uppercase
display name, a phase and the time since the request, as `FIREFOX STARTING
0:04` or `FIREFOX LOADING 2:05`, then `FIREFOX FAILED TO START`, `FIREFOX
EXITED` or `FIREFOX NOT STARTED`. The phase is only what root's `0f` answer
says of the unit (td-authd/DESIGN.md): `STARTING` until the request is sent
and root reads the unit up, `04` unknown included, `LOADING` once td-svc holds
a live leader, which is where a launch spends its start before a window maps,
`FAILED TO START` when root refused the request or reads the unit failed, as it
does when td-jail refuses an application not installed, `EXITED` when
it reads it stopped or exited without one, and `NOT STARTED` when the request
was never sent: the worker's one-request queue held another, or, in the direct
profile, there is no authority to ask. The compositor learns nothing of what
the application does inside its run, so it never claims a download or its
progress; that belongs to the program that installs. A failure stays thirty
seconds, unless a later read sees the unit up again, as a supervised restart
does; the cell goes when a matching window maps, which the paint that shows
the window also clears, and after thirty minutes without one. The authority
worker asks `0f` on each turn of its loop only while a launch is shown. An
activation of that application while its launch is under way asks nothing, so
a second press cannot send a second start; one after a failure asks again; one
of another application starts that one's launch, which takes the cell, even
while the queue still holds the first's start: the second then shows `NOT
STARTED` and the first, which root may still start, is no longer watched. The
cell ends on a mapped toplevel whose own app id is the launched application's
launcher table row's. For the Firefox row with ID `org.mozilla.firefox`
it also accepts `firefox`. A client claiming either ID can end the cell
early. Only root's answer sets the phase. Screenshots omit the cell with the other
moment's furniture.

The workspaces are painted from the LAYOUT on every frame rather than folded
into the status line, and that is what makes the mark follow a switch at once:
the line is composed by the bar's own thread on a one-second tick, so a
workspace in it would lag the keystroke by up to a second. Every tiling
command repaints unconditionally, which is what makes a switch between two
EMPTY workspaces — where the strip is the only thing that changes — reach the
screen at all.

Beside those the strip always names one SPARE workspace: the lowest-numbered
one holding nothing, which is never the active one. That cell is the only way
the pointer can reach a workspace that does not exist yet. Without it the strip
names only what is already there, so a machine using one workspace offers
nowhere to drop a window except where it already is, and a second workspace can
be reached solely from the keyboard. The lowest free number rather than one
past the last, so a workspace emptied by moving its last window away is offered
again instead of the range walking off its end; and never the ACTIVE one even
when it is empty, because a window can only be dragged from the workspace in
view, so a cell naming it is a drop that moves nothing — which would leave an
operator standing on an empty workspace with no way to reach a new one. There is
no spare only when every workspace in 1..=9 holds something except the active
one, and the strip says so by not growing.

The strip answers three pointer gestures: a DROP, a PRESS, and the WHEEL. It
used to answer only the drop, on the argument that a region of the bar taking a
press would be a pointer surface of its own rather than a label. That argument
was wrong about which way the surprise runs. A number an operator can see, can
drop a window onto, and watches change as they press `Super+2` is already a
control; refusing its click makes the bar a display that lies about what it is,
and the operator who tries it learns nothing from the nothing that happens. The
keys still reach every workspace, and `Super+Shift+N` is still the way to send
a window to one without the mouse — but they are no longer the only way, which
is what "not clickable" cost.

A PRESS on a cell switches to that workspace, and that is the whole gesture:
nothing is picked up, and the release that follows has nothing left to do. It
is a press rather than a release because that is when a button acts — the same
answer the title band's own presentation buttons give, and the same code path,
which asks the strip before the bands and after the grab. Before the bands
because no band reaches the bar's rows, so the order is documentation rather
than a tie-break; after the grab because a press made while a client holds one
was DELIVERED to that client, and taking it would make one button both the
window's and the compositor's. Over the bar there is no client to take it from:
every tile is offset below it and a popup takes no clicks there (§3), so this
is the compositor's press to answer — the same seam that makes a band draggable
without a client seeing it. The cell an operator is already standing on
switches nothing, exactly as a drop on it moves nothing.

Alt makes no difference to a press on a cell. The Alt gesture is CLAIMED from
its client only where it could pick a window up, and over the bar there is no
window, so an Alt-held press is an ordinary one and switches. That is the
answer to want either way: a modifier held for a gesture the bar has no part
in should not make a number on it stop working.

A press that closes a MENU is not also a switch. A press outside the popups
holding the seat is spent dismissing them, everywhere on screen and here too,
so the strip answers the next one; that is the rule for a click on a window
and there is no reason the bar should be the exception. The wheel is not
spent that way, a notch dismissing nothing — a menu no more stops it than it
stops `Super+2`, and its window taking the workspace with it is what an
operator asked for either way.

The WHEEL over the bar walks the WORKSPACES one at a time, toward the higher
numbers when it turns toward the operator. Two things distinguish it from the
press. The WHOLE BAR answers it, cells and status line alike: a notch names a
direction rather than a target, so the line beside the cells has an answer for
one and not for the other, and the row a hand flicks the wheel over is the bar
rather than a twenty-pixel cell within it. The audio field alone keeps its
vertical notch for the volume (above). And it reads the ACTIVE workspace
rather than the cell under the pointer, being a relative gesture.

It walks `1..=9` and not the strip, which is the correction of a draft that
walked the cells. Walking what the operator can SEE is the obvious reading of
a gesture made on the bar, and it does not survive the spare. The spare is the
lowest free number, so ARRIVING on it moves it: from one workspace in use the
cells reach 3 and stop, 4..=9 being unreachable by wheel on a machine that has
never been to them, and with gaps in the numbers a notch back does not undo a
notch forward — 1, 2, 3, 5 walks rightward to 5, whose own strip is 1, 2, 5,
so the notch back lands on 2. A gesture whose inverse is not its opposite is
not a walk. Nine numbers hold still: every workspace is reachable, a notch is
exactly reversible, and nothing invisible is being counted after all, because
the workspace the walk lands on is a cell by the time the frame is painted —
the strip always names the active one, which is the property this whole
section opens with.

The workspaces are a list and not a ring. A notch at either end stays where it
is rather than arriving at the other, which is a switch the operator did not
aim at; a spin carries as far as it turned, and stops.

The strip takes exactly the notch the pointer model DROPPED, which is what
makes one notch a switch or a client's scroll and never both. The model sends
the wheel to its focus and drops it where there is none (§3), so the strip
asks whether anything has focus rather than forming a second opinion about
grabs.

It asks AFTER the report's buttons have been replayed, and so does every other
question the notch turns on. What the report LEAVES is what owns the wheel,
which is the same ordering the model itself keeps by routing axes after
buttons. A report carrying a notch and the last release of a grab — a client's,
or td's own drag — ends with neither holding it, and the notch is the strip's;
asked beforehand, that notch reached nobody at all, the model having dropped it
for want of a focus and the strip having refused it for a gesture that was over
by the time it was asked.

One report is also one SWITCH. A gesture that named a workspace outright is
the more deliberate half, so a notch beside it is spent rather than applied on
top — and it is answered first for a second reason: applying the notch would
move the cells out from under a press that hit-tests the strip as it stands.

A DROP onto a cell names one as outright as a press does, and spends the notch
the same way; a release that named no cell spends nothing, and the notch beside
it is the strip's as any other would be. `drag` says which it was rather than
the caller reading the active workspace back afterwards, since a drop names a
workspace WITHOUT leaving for it — the number in view is the same before and
after, so there is nothing there to see. An error from `drag` is answered as a
naming too: a report whose buttons did not replay cleanly is no report to spend
a gesture of td's own on.

Two things refuse the notch outright. A drag still in flight: that gesture is
aimed at a cell and answers with a block, which switching underneath would
move. And anything MODAL, the gate the press already passes through — a sheet
is answered by the swallowed scroll above, but a portal dialog holding no grab
is not, and the wheel must not be the one gesture that reaches past a dialog
the click beside it cannot.

A drop on a cell moves the DRAGGED window rather than the focused one. A press
on a band focuses it, so the two name the same window today; they are separate
questions all the same, and a drop that moved whatever happened to be focused
would be a different gesture the moment that stops being true. The workspace
the window is already on promises nothing, for the same reason its own tile
does: there is no move to make, so no block goes up and the release is a
cancelled drag. Only the CELLS answer — the status line beside them names no
workspace, so a release there cancels rather than falling through to whichever
number was drawn last, or to the window the bar is covering.

A drop on the strip is NOT refused under fullscreen, where a drop on a tile
is, and the asymmetry is deliberate rather than an oversight. `drop_onto`
refuses because a fullscreen window has no tile to land beside and pulling it
into an arrangement is incoherent; sending it to another workspace is perfectly
coherent, and is exactly what `Super+Shift+N` already does to one. The gesture
is reachable only mid-drag — a band press, then `Super+f`, then a release on a
cell — since a fullscreen window's band is zero-height and cannot be pressed,
and Alt-drag refuses it outright. The window arrives on the other workspace
having given up fullscreen, which is what the keyboard does too.

The block for a workspace drop is the one thing drawn OVER the bar. Every other
block goes under it, deliberately: a block that hid the bar would be a worse
lie than the one it answers. This block IS the bar, so drawn in that order it
would be painted away by the very strip it is promising.

The NETWORK field is the leftmost reading. Each second the sampler opens
`/run/td-netd/status`, which td-netd publishes by atomic rename. The first
64 bytes cover the connected interface name, its IPv4 address and the
following netmask marker. A retryable renewal failure keeps the connected
prefix while the lease is valid. For a connected lease the sampler reads only this
prefix and the named interface's sysfs `operstate`. This works for Ethernet
and Wi-Fi even with other interfaces present. A down or lower-layer-down
link shows `DOWN` immediately, including while the previous lease is still
published. Other driver states besides `up` leave the state unknown.

If the connected record is absent, malformed or names an interface with
unreadable state, the sampler falls back to the kernel. It skips loopback,
sorts the interface names and prefers one beginning with `e`. With a single
non-loopback interface it reads `/proc/net/fib_trie` for a unique local
non-loopback IPv4 address. The routing table does not identify the owning
interface, so multiple interfaces or multiple distinct addresses leave
the address unknown. A known address reads `NET eth0 10.0.2.15`. On an up
link, a table with no such address gives `NET eth0 UP`, and an unknown
address gives `NET eth0 UP ?`.

There is no WIRELESS field. The kernel drives one wireless device, the
ThinkPad T14s's, and td-netd owns its association; while the radio holds
the lease the NETWORK field names its interface like any other, and
`td-netd status` names the network. A signal or network-name field would
read td-netd's status rather than a second nl80211 client, and is
deferred. Temperature is out until a target has a thermal zone, since a
field that can only read `?` is worse than an absent stanza.

The fields are otherwise ordered as the i3status config they are modelled on
has them, which puts the clock last. The line begins after the workspaces, and
after a pending launch's cell when one is shown, and is clipped to what they
leave, so a line long enough to reach one loses its own end rather than being
drawn over the cell that says where the operator is. The CLOCK is therefore
what clips first on a narrow output — the field the bar most exists for. The
network field made that a live concern rather than a theoretical one: without
it the line is 752 pixels, with `NET eth0 10.0.2.15` it is 992, and a longer
name and address (`NET enp0s3 192.168.100.42`) reaches 1076. 1024x768 is an
ordinary virtio-gpu mode, so this now clips on a target td plausibly runs on,
where the previous claim that no such output exists was true and is not any
more. The workspaces moved that line further: one costs 20 pixels and the
strip shows as many as are in use, so the long case reaches 1096 with one
workspace and 1256 with nine. It is a real cost of following the model rather
than an oversight, and nothing is lost but pixels — `draw_text_clipped` clips.
The fix, when it matters, is dropping whole FIELDS rather than clipping a
glyph, which is also what would keep the clock while the workspaces grow.

The UPDATE field leads the line while a system update has something to
say, and is absent otherwise. It is the one field about the machine's
next boot rather than its present state, and leftmost because the line
gives way from the right. The words are fixed here, and T is the time
since the job started, as `41:07` or `1:02:03`:

- `UPDATE QUEUED T`, and `FETCHING`, `DOWNLOADING`, `VERIFYING`,
  `BUILDING` or `INSTALLING` in the same place, each followed by
  `, WILL REBOOT` when the job restarts the machine by itself, then
  `UPDATE INSTALLED, REBOOTING`;
- `UPDATE READY: REBOOT` while an installed update awaits its first boot,
  also when the restart its job asked for failed,
  with `(NEXT: BUILDING T)` after it while another job runs,
  `(NEXT: STATUS UNKNOWN)` or `(ROLLBACK FAILED: TD-ADMIN LOGS)`, and
  `(NEXT FAILED: TD-ADMIN LOGS)` after one that failed;
- `UPDATE FAILED: TD-ADMIN LOGS`, until the next job or the next boot. A
  cancelled job shows nothing;
- `ROLLING BACK T`, `ROLLED BACK, REBOOTING`,
  `ROLLBACK FAILED: TD-ADMIN LOGS` and `REBOOT FAILED: TD-ADMIN LOGS`;
- `UPDATE STATUS UNKNOWN: TD-ADMIN STATUS` once a job this process saw
  running has a record that is no longer whole, or that has not changed
  for a minute, four of its beats. The minute is the compositor's own
  clock, which a suspend does not advance.

It shows no share done and no expected end, since nothing that writes the
records knows either. The bar offers no way to act on any of it.

They come from the two records in `/run/td-update-status`
(`td-update/ADMIN.md`, "The bar's records"), which the sampler opens each
second as it does td-netd's, with `O_NOFOLLOW` and `O_NONBLOCK`, and from
the link `/run/td-volume/td/boot/current`, read only while `ready` exists.
A record is taken whole or not at all: 65 bytes, known words, and nothing
of its text shown. One that is not says nothing unless a job was seen
running. READY holds only while `current` names the recorded deployment,
so a rollback or a newer installation takes it down in the same second.
The compositor opens no socket for this, waits on no service, and reads
outside the runtime lock, so a silent or dead service delays neither a
frame nor input. With no update it adds two refused opens to the tick and
no wakeup.

Beside an UPDATE field the line is not clipped but gives up whole fields,
as few as make it fit what the output leaves after the workspaces and a
pending launch: UP first, then FREE, TEMP, LOAD, MEM and NET, then the
words that follow the update's state (`, WILL REBOOT`, `: TD-ADMIN LOGS`
or the parenthesis), then BAT. The state, the volume and the clock stay,
and are clipped only on an output too narrow for those three. The room is
measured at each tick, so a workspace or a launch that appears between
two clips the end of the clock for at most a second.

The clock reads the optional persistent `/etc/timezone` setting when
its worker starts and checks its bounded bytes on each status tick, before
taking the runtime lock. Changed bytes reload the validated zone immediately. Absence selects UTC.
A selected IANA name resolves beneath the deployment's `/etc/zoneinfo`;
the root may be a store symlink, but each descendant must be a directory
or a regular leaf. Setting and zone reads are bounded to 65 bytes and
64 KiB. Names have two or three components, each starting with an ASCII
uppercase letter and containing only ASCII alphanumerics, `_`, `+`, `-`,
with at most 64 bytes overall and one optional trailing newline. These
are the installer catalog's name rules. The immutable deployment owns
the zone tree; this is not a filesystem confinement boundary for an
adversary replacing trusted root-owned paths.

The Rust reader is td-civil's `tzif.rs`, compiled in as the `timezone`
module with td-calendar supplying Gregorian arithmetic. Mail and News read
`/etc/localtime` through td-civil-std and pass its bytes to td-civil. The tzdata recipe check uses the same parser. It
implements the deployment's leap-free TZif v2/v3 files under
[RFC 9636](https://www.rfc-editor.org/rfc/rfc9636.html). It skips the
32-bit block, bounds the 64-bit arrays before allocating, checks ordered
transitions, type indices, offset range -89999 through 93599, designation
terminators with at most 64 bytes per designation and standard/UT
indicators, and requires a complete footer.
The footer must agree with the last transition. The tzdata recipe uses
fat output: glibc 2.41 zic's slim Canadian files can disagree with their
final footer, so this reader refuses them. Version 1, version 4,
leap-second records in the selected block, and oversized data refuse.
POSIX month/week/weekday, Julian and ordinal rules include southern and
negative DST, all-year DST, fractional offsets and v3 signed transition
hours. Recurrence is evaluated beyond the recorded transitions instead
of freezing the last offset. Missing future information and the `-00`
placeholder remain unknown. Parsed rules are retained until the setting changes;
there is no environment `TZ` lookup, subprocess, or process-global
timezone mutation. A refused replacement displays an unavailable clock.

The date is proleptic Gregorian and supports a local date before the
Unix epoch, such as the previous evening west of Greenwich. The
clock still samples nonnegative Unix seconds; an unavailable, pre-epoch,
or unrepresentable system sample displays `CLOCK ?`. Invalid settings
or data also display `CLOCK ?`, with one startup diagnostic, while other
status fields continue. Each compositor process also reports its clock
once, as one write beginning a line of its own on standard output:
`td-compositor: clock zone NAME`, `none` when no setting selected UTC, or
`unavailable` when the setting or its data refused. A session's zone is
then observable by name and not only as the offset the bar draws. The
suffix is the actual offset, `UTC` or `UTC+HH:MM` / `UTC-HH:MM`, adding
seconds for historical sub-minute offsets. It does not use an ambiguous timezone abbreviation. Existing
strip clipping still applies to the longer field.

The target recipe runs the clock, timezone and bar tests. Fixtures cover
calendar walks through leap and non-leap centuries, exact DST boundaries,
future recurrence, cross-year rules, malformed binary/text input, trusted
root symlinks, refused descendant aliases and the setting's session
snapshot. The tzdata recipe check runs this same parser over every
installer choice and verifies thirteen winter/summer offset pairs in 2100.

Nothing else in the compositor wakes without input, so the bar is the one
thing in the process with a timer: a thread samples every second and hands
the runtime a line. The runtime repaints only when the TEXT changed — which
for the shipped line is EVERY tick, since the clock shows seconds. What that
tick costs is worth stating rather than waving at: a repaint re-renders the
whole shadow frame and compares it against what the device holds, so it is
about two passes over the framebuffer a second (~16 MB at 1080p), and only
the DEVICE write is confined to the bar's own band. `RESEND_INTERVAL` counts
paints, so one tick in 240 writes the whole frame — every four minutes here,
where before the bar it was however long the session went without input. The
lever, if that idle cost ever matters, is the clock's resolution rather than
the tick: at minute resolution the equality check starts refusing 59 of every
60 repaints. Nothing exempts a blanked VT or a closed lid — the sampler knows
nothing about either and loops regardless — so this is paid whenever the
process runs.

A failed paint puts the previous line back, or the scene would hold text the
screen never showed and the next identical sample would decide nothing had
changed. That restore is also what makes the retry unconditional, so a
failure is reported ONCE and again only when a DIFFERENT one arrives or one
returns after a good paint — an output broken for good would otherwise write
a line a second forever, burying whatever else the session had to say. A
paint failure there is reported and not fatal: the bar is the least
important thing on the screen and must not take the session down with it.
Reporting is bounded twice over — deduplicated, and capped at four named
failures between good paints — because a fault that ALTERNATES defeats
deduplication on its own and is a line a second again.

Wireless and a live timezone setter remain outside the bar. Ethernet is
already represented by the network field.

The td-vmm desktop fixture has an AT keyboard and a virtio tablet. The USB-enabled kernel also exposes USB HID input through evdev.
The compositor enumerates all available evdev nodes at startup; this is
not a PS/2/virtio device allowlist. The compositor
supports EV_KEY, EV_REL, EV_ABS, and EV_SYN. It has a fixed US key map. Every
binding in this list but Print is ONE chord on `Super`:

- the arrow keys focus left, right, up, and down;
- adding Shift to a focus binding MOVES the focused tile in that direction,
  re-parenting it rather than trading places (see below). The sheet spells
  that row `MOVE A TILE / SPLIT OUT`, because leaving is what an operator
  cannot otherwise find: moved ACROSS the grain a tile leaves its container
  and makes the perpendicular one, which is the only way out of a column that
  keeps the window on the workspace, and was not derivable from `MOVE A
  TILE`. Not `NEW COLUMN`, which is only half true — out of a column the tile
  becomes one, and out of a ROW it becomes a full-width row;
- `Super+1` through `Super+9` switch workspaces, and adding Shift moves the
  focused tile to that workspace;
- `Super+v` STACKS the container the focused window sits in and `Super+h`
  TABS it — the two presentations a group can take — while `Super+s` groups
  an ungrouped container or ungroups a grouped one, and `Super+f` toggles
  fullscreen. The three presentations are also buttons at the right end of
  every title band wide enough to hold them, which is the pointer's route to
  the same commands and needs no chord to arrive;
- `Super+t` starts a terminal, which is the one registry entry anybody opens
  repeatedly;
- `Super+q` asks the focused window to close, with the protocol's
  `xdg_toplevel.close` (section 3, after the title rules). It is a
  request, never a kill: a client that ignores it keeps its window;
- `Super+?` shows this table on screen. `?` is Shift+`/` here and Shift is
  not required, since the sheet is what someone reaches for when they do NOT
  know the bindings and demanding an exact chord to see them would be the
  wrong way round. Any NON-MODIFIER key dismisses it: there is nothing to
  type into and nothing to select, so such a key can only mean "seen it".
  Modifiers are deliberately excluded, which is what lets someone let go of
  the keyboard to read and then press a whole chord that is swallowed whole
  — dismissing on the modifier would eat it and leave the chord's key to
  act alone, so reading the table would start a terminal;
- `Super+Enter` — or `Super+KPEnter`, since the open overlay activates on
  either — opens the launcher, from which everything else is reachable, as
  does a click on the button at the bar's left end. `Control+n` and
  `Control+p`, or Down and Up, move its selection; Enter activates it;
  Escape and `Control+g` close it. ASCII letters, digits, space, and hyphen
  filter its registry, and Backspace edits that filter. A left press on a
  row activates that row, and one off the card closes it;
- `Super+l` locks the session, in the paired profile alone and only
  while the login state is enrolled or unavailable ("Session lock and
  login-key entry", item 5). It is always consumed there, so no client
  sees it, and the sheet lists it only there; the direct profile leaves
  it the client's;
- Super+A with no other modifiers opens the desktop question prompt
  on installed sessions ("Desktop questions" below).
- Print (evdev's `KEY_SYSRQ`, or `KEY_PRINT` where a keyboard sends it
  apart), with or without modifiers and never a client's, takes a
  screenshot and puts up its card ("Screenshots" below): `C` or either
  Enter copies, `S` saves where the session can, and Escape,
  `Control+g` or Print again cancels. Every other key is swallowed
  rather than dismissing the card, since the capture goes with it.

Shift is read only where the list says so: `Super+Shift+f` is fullscreen and
`Ctrl+Super+t` is a terminal, since the letter chords and the launcher one
look at Super alone. That is deliberate — a chord the operator got a spare
modifier onto should do what it says rather than nothing — and it matches
how the workspace and arrow bindings already treated Control and Alt. An
overlay outranks all of it: while one is up it owns every non-modifier key,
so `Super+t` behind it neither starts a second terminal nor types `t` into
the query; the open-with card is the exception, taking only the keys a
client would have had ("Open with"). The paired profile's `Super+l` alone
is read before any overlay's capture, so a lock is never swallowed by one;
locking closes them all, the screenshot card among them. The launcher
outranks the sheet in turn, so the two can never both be up:
`Scene::set_help`
REFUSES to raise the sheet while the launcher is visible. That refusal
is the invariant, not the fact that `/` is no character the launcher
accepts — the dispatch already cannot ask for it, so
before the refusal existed the property held only because nothing happened
to call it, and any new caller would have broken it silently. The sheet is
checked FIRST on dismissal, though, so a sheet is always dismissable
whatever else believes itself up.

The sheet is PAINTED text beside bindings that live in the dispatch, and
nothing the compiler sees connects the two: they are unrelated string
literals. So a test drives every row's real chord through `KeyBindings` and
derives BOTH columns from what came back — the keys from the codes it
pressed, the action from the effect it produced — and it counts the rows, so
one added without a probe fails rather than going unchecked. A binding that
changes without this table changing is therefore a failing test rather than
a screen that lies, which is the only guarantee available for painted text.
Seven rows no chord can drive — `HOVER`, `CLICK`, `DRAG A TITLE`, `DRAG TO
THE BAR`, `CLICK THE BAR`, `SCROLL THE BAR` and `CLICK THE BAR MENU` — are
pinned by name and by an EFFECT that same table turns into words, so a mouse
row cannot invent words of its own. The limit of THAT is worth stating beside
the keymap one: a keyboard row derives its effect from the dispatch that just
ran, and a mouse row has none to derive from, so a row and its probe changed
together would agree about something untrue. What each gesture actually does
is proved where it happens, in the runtime's hover, click, and band-drag
tests. The drag row is on the sheet for the reason the move chord's wording
changed: the mouse's way out of a container is a title dragged against the
side of another tile, and a sheet naming neither left an operator with a
column of windows and no way to find either. The drag-to-the-bar row is there
for a sharper version of the same argument: a drop zone is invisible in a way a
chord is not, since there is no key to press by accident and discover it, and
the spare workspace it aims at exists only to be dropped on. The limit of
that check is worth stating: it links the table to the DISPATCH, not to the
keymap, so the glyph names (`?`, `V`, `T`) are literals — remapping a key in
`keys.rs` would make the sheet lie with the suite green. The card is
sized FROM the table too, so adding a row cannot push the last one past the
bottom edge, and every pixel is clipped to it on an output too small to
hold it. Its rows are 20 pixels apart. The paired card fits all twenty-three rows
on an 800x600 output at a height of 518 pixels.

### Desktop questions

The destination td-agent broker owns durable goals, profile data,
wake decisions and recovery (td-agent/DESIGN.md §2). A task has no
special seat authority. Continue to withhold observations and actions
during lock, secure attention and unavailable sessions. No task needs
a persistent compositor-side scheduler.

The td-agent broker keeps the model conversation, tool schemas,
application commands, saved preferences and follow-up decisions.
The runtime's desktop_prompt module connects the physical and viewer
seats to td-agent-prompt. This allocation-free library owns prompt
transitions, drafts, turn records and layout, the grammar of the
agent's desktop actions, and the rules for cutting and joining speech
captions. It receives bounded text, waveform levels, one block of
samples at a time and opaque targets, and emits input decisions, parsed
actions and drawing operations. It has no access to the framebuffer,
the microphone, sockets or window registry. The compositor owns those
resources, validates the destination and seat, executes the effects and
clips the overlay.
The runtime's desktop_tools module serves both seats. It builds
observations, checks live targets and delivers requests. Keep the
per-seat deadline, step ceiling, single-use serials and checks for
repeated input with the surfaces they protect.

Agent-picture opcode 20 checks the same live serial and conditions
as layout access and additionally requires a foreground prompt.
The broker checks this before handling desktop task commands so a
leased background turn cannot schedule another through that tool.

Agent-picture opcode 19 gives the destination broker a bounded
snapshot of visible titles and eligible public text for local watch
comparison. The target byte indexes td-agent-prompt's WATCH_TARGETS,
shared with the broker and its worker. Reject unknown tags. Apply the
group filter before collecting titles and descriptions. Terminal-only
watches skip windows without eligible text. Withhold the sample when the seat is
unavailable or a prompt or popup intervenes. No pixel data is sent.

The installed application list includes launcher labels and workspace
locations of mapped windows, without titles or content. MOVE sends a
freshly listed window to another workspace through the normal layout
operation. TERMINAL starts one additional home terminal after a list.
A second such request must observe an increased terminal count.

An agent-picture request with opcode 18 uses the same session,
question and history as a desktop resume. It requires an empty prompt
slot, includes a fresh window list and holds a nonblocking connection
for the turn. The status tick releases that prompt when the turn ends
or its broker disconnects. A closed connection invalidates pending
tools. This never permits a second simultaneous prompt.

Super+A opens a keyboard prompt with the screenshot card's modal input,
lock and secure attention lifetime. It takes up to 2048 printable US ASCII
bytes, Backspace edits and Escape closes. Enter submits nonblank input without a screenshot or window details.
Only the model's get_screen call captures the public scene described below, at the current desktop geometry up to
4096 × 2160 pixels in area. The prompt and any previous answer are
excluded. The card marks remote desktops. At most one question is
outstanding. Its pixels expire after 90 seconds or leave on first collection.
The prompt stays open after a reply. Show the submitted text alongside
the answer or failure until the next edit. Start the next input empty.
Distinguish a prompt waiting for collection from work in progress.
Report an unclaimed timeout separately unless the task itself expired.
Tab or the opening shortcut pauses input capture and shrinks the prompt
to a status badge. The same shortcut resumes. Pausing cancels pending work. Ctrl+C copies the answer into the host's text selection.
Escape ends the session and clears the three exchanges in memory.
The td-agent conversation survives. A viewer attaching clears a paused local session.

Super+A starts a microphone clip on opening an empty local prompt.
Label a remote destination and center the TD-AGENT heading. Show the
recent two seconds of microphone peaks, eight bars per 200 ms block,
and flag very quiet input. Direct audio is the default. Refresh the waveform every 200 ms
while recording, on the status sampler's thread.
After a reply, Enter with no typed text starts a new recording on the
physical seat. In a viewer use Super+A again on the viewer machine.
Ctrl+M while recording or holding a clip changes between direct audio
and speech to text. Keep that choice for this compositor session.
Reject a clip with no sample reaching magnitude 64 before submission.
Typing cancels it and switches to text. Escape, a pointer
press, Backspace or pausing discards it. The worker stops at
60 seconds and holds the clip for Enter for up to another minute.
Closing cancels the worker. Stream 200 ms blocks to the physical seat.
Send new speech for captions after a short pause or about one second
of initial speech and 1.8 seconds thereafter. Keep at most one request
active, accumulate new blocks while it runs and limit each recording to
75 caption requests (at least four blocks per nonfinal segment). Append each confirmed segment and replace only
its unfinished suffix during streaming. A request expires in ten seconds. A provider failure stops
further caption requests for the clip. Use the normal wake,
claim and liveness protocol. An empty 2048-byte question precedes only
the length and PCM. Show live updates on the recording card. Dropping
the recording or submitting revokes the caption serial. Check the result on status ticks.
The worker uses the separate
compositor connection in applications/audio.md, “Desktop voice prompts”.
In speech-to-text mode, submit the complete clip for one more caption
with its own serial and a 45 second deadline. Only a successful final
transcript that fits a typed question can start a task. Recheck the
destination. Send text through the usual local or viewer path.
In direct mode the model receives the original audio at each step. A spoken
question uses the displayed caption in saved history, falling back to
`[Voice request]` if absent. The rolling three-turn context holds the same label.

Ctrl+H toggles hands-free submission on the physical seat inside the
prompt. Start disabled. The physical seat's td-agent uses microphone
levels to decide when to interrupt, submit and restart (td-agent/DESIGN.md,
“Desktop questions”). Preserve the answer text.
Give the local agent a speech serial on collection with a 2048-byte
all-255 marker and 512 padded answer bytes. Opcode 15 reports completion
with the serial and one success byte. Revoke playback on speech, typing,
toggle off, dismiss or expiry. The agent checks via opcode 4.
A remote viewer receives the mode with bit 7 set and returns one
512-byte padded successful answer over that same connection. Check
the destination again before speaking or starting the next recording.

When the focused tile identifies as td-desktop, require a viewer
connection registered through agent-picture opcode 10. If unavailable,
show a notice with no editor. Escape, Tab or Super+A closes it so the
next prompt can check the destination afresh. Match the connection's kernel
peer to the human Wayland client by process ID and pinned proc directory
inode. Check the same focus, surface generation and app ID at delivery.
Write one mode byte (1 for audio, 2 for text, 3 for audio with a
caption), a big-endian u32 byte length and that many bytes to the viewer.
Mode 3 prepends the 2048 zero-padded caption bytes to the PCM. It registers again for the
next prompt. The app ID is a claim. A human process can present its own viewer
and receive requests directed there. The remote seat accepts
the bounded request on its ordinary desktop connection and never opens a
microphone (REMOTE-DESKTOP.md).

WATCH N starts one text-only follow-up on the selected td-term. Pause
the prompt so other work can continue. Keep the surface generation
and a digest of the description sent to td-agent. The broker detects
working indicators and decides when to request the summary. Check the
current description against that digest before accepting the decision.
Reopening stops a pending watch.
A summary has no further actions. The paused badge shows readiness.

TERM N reads the visible text of a listed td-term. It and READ N
on a terminal remember the tile and digest of its nonblank text for
the next step only. KEYS N takes text followed by `|type` or `|enter`.
Require an idle desktop, the same eligible tile and unchanged text.
Reject repeated input on the same surface and text within a task.
Require the frame's `Terminal view N` header and visible row content
for input. The view number changes when td-term observes a new
foreground group or queues intervening input. Event 1 on the search
object carries a serial and a string starting with byte 1, the decimal
view number and a colon. Follow this with up to 240 printable ASCII
bytes and an optional final carriage return. Require at least one byte
after the colon.
The marker makes older clients refuse the input. The terminal checks
its foreground job before queuing input. A receipt reports queueing.

Ctrl+T after a successful answer ends hands-free mode and opens a
separate editable copy of the displayed bytes. Cancel a pending voice
restart or stop playback and discard the new recording if listening
already restarted. Once submission begins, wait for its result.
Left, Right,
Backspace, Delete and printable input edit that copy within 512 bytes.
Enter does nothing in review. Ctrl+T discards the edits and returns
to the unchanged question and answer. Pausing with the opening
shortcut also discards the draft.

In review, Tab cycles the outline among visible mapped tiles with
the client-supplied app ID `td-term`. That label cannot establish
what is running. The operator checks the highlighted tile. Ctrl+C
checks the selected surface generation, rectangle, visibility, app
ID and focus eligibility again. A popup over the workspace, a
protected interaction or a draft too large to display blocks the
handoff. A missing or changed target needs a fresh selection.
On success the compositor focuses the tile, copies the nonblank
draft to the ordinary shared text clipboard and pauses. Future
focused clients can read that selection. The operator controls
paste and submission. Draft text stays out of client key events
and question history. The viewer uses the same controls and drains
the handoff chord before sending fresh keys to the terminal.

Enter starts a desktop task. Before a requested observation the
compositor keeps window identities locally for named app plans.
It sends only the round and current step result in the header.
Observation also works on a workspace without any eligible targets.
The compositor numbers up to eight
visible, mapped, focusable tiles at least 64 by 48 pixels that identify
as `td-mail`, `td-news`, `td-web`, `firefox`, `org.mozilla.firefox` or `td-term`.
Terminals come last and are excluded from ordinary gestures. It keeps
each surface generation, rectangle and app ID with the request.
These IDs are client claims. They cannot authenticate a window.
The model can choose a wrong target even on an unchanged desktop.

The window context for this mode begins with `Navigation choices`
on its own line, one line per choice (one-based number, app ID,
x, y, width and height), a `Round N/limit` line and a `Result STATUS BYTES`
line. Exactly BYTES bytes of untrusted result text precede any window
data. STATUS is ok for observation, done for dispatch, moved, changed,
unchanged or unknown for target verification, skipped for failed
dispatch, replied or timeout for queries, updated or unverified for
native replies and summary for a terminal watch. Updated means the
same tile advertised another revision. It does not confirm the
requested effect. The broker assembles the running task context.
Without an observation omit choices and window data. Only a completed
successful tool call for a live request can act. Accept
`FOCUS N`, `UP N`, `DOWN N`, `POINT N X Y` or `CLICK N X Y` with N a
single listed digit, a key gesture below or an application request.
Discard any other reply. Consume the request before dispatch so
duplicate or late completions cannot repeat it. Streamed updates,
errors and ordinary answers never trigger actions. Action replies
stay out of the clipboard and model history. Keep the final status
in the td-agent window.

An action alone ends the task. A `MORE ` prefix on an action
requests another decision after successful dispatch, including
any wait for windows to map. When td-agent requests continuation,
recheck the seat and expected workspace and submit progress without pixels.
Only LOOK or CROP supplies fresh pixels. This delay allows a redraw,
without guaranteeing the application has finished. Each step gets
a new single-use submission. The broker detects repeated actions and
decides when to finish. Independently refuse replayed input to the
same live target in the same state. Enforce the negotiated maximum
on every LOOK or MORE, including inspections and broker-local tools.
Only a final action or answer can use the last round. Default to
48 rounds and 1200 seconds including waits. For intermediate window actions, indicate whether
the surface updated and report the observed change
by comparing local digests. WAIT N uses this path without sending
input. A stale target can be inspected again after a skipped step.
An intermediate pointer move places the cursor. The local modal
prompt takes pointer focus back immediately, whereas the remote
seat can retain hover. Do not rely on observing a tooltip.

Dispatch directly on both seats. Recheck the workspace, tile and
input state. A stale target, popup or busy seat blocks dispatch.
Backspace or a mouse button press in the prompt cancels pending
action work and keeps the request for editing.
Pausing cancels action requests. Escape ends the session.
Focus uses normal compositor focus. Paging also queues one Page Up
or Page Down press and release together to the focused client,
without changing held input or going through physical shortcuts.
After paging the overlay compares samples of the rendered client area against
the submission, retaining only a digest in memory. The result
describes pixel changes, which can include unrelated redraws and
can miss changes between samples. It triggers no model request.

For native actions relay the eligible description's first line when it
advertises `Actions REVISION NAMES`. Include the window number in the
list and retain the revision alongside the tile. APP N REVISION NAME
and a space followed by up to 240 printable ASCII bytes and a trailing
vertical bar request one action. The revision is positive decimal
without a sign or leading zeros. A refused queue insertion leaves
the action available for a new request. Recheck the seat, listed revision,
live tile and current advertisement. Strip the final delimiter and send
event 2 on td_visible_text_v1 with the serial and the revision, name
and argument as one string. Use the search reply path. Both local and
viewer seats use the same checks. The app owns the operation and
checks its live state (td-ui/DESIGN.md, “Widget window”).

`CHORD N chord` and `TYPE N text` are browser gestures. Recheck the tile
digest including the first description line before focusing. Allow
Return, C-l, C-t, C-r, M-Left and M-Right. Allow C-PageDown and
C-PageUp on Firefox and C-Tab and C-S-Tab on td-web. Firefox also
allows C-f, C-g, C-S-g and Escape for in-page Find. TYPE
accepts one line of up to 240 printable US ASCII bytes in either browser.
Queue the complete gesture as one delivery with paired keys and
temporary modifier changes. Delivery can race a client view change
and does not establish that the application processed the gesture.

For pointing and clicking, X and Y are unsigned decimal pixel positions
of at most five digits each, measured right and down from the screenshot's
top left. Both must be inside the numbered client rectangle. The usual
input-region and layer hit test must resolve to the tile or one of its
mapped subsurfaces on the same client. Resolve local coordinates
under the same runtime lock as validation and input delivery.
At submission keep an in-memory SHA-256 digest per tile covering
its pixels and its ordered layers, including surface generations,
geometry, cropping and input regions. Recompute it for the target
from a fresh public render before dispatch, even between viewer
frames. Reject a mismatch. This cannot detect changes that revert
between samples or a change in what an identical control does.

Both pointer actions move the seat pointer. For `CLICK` also focus
the window and queue one left press and release together in a single
pointer frame. Commit pointer and focus changes only after the target
queue accepts delivery. This path handles no shell gesture, held button, drag or
repeat. A final pointer action pauses the prompt.

APPS lists installed launcher names with app IDs. SWITCH selects
workspace 1 through 9. TILE takes a destination and a grid of current
window numbers, with commas between columns and plus signs within a
column. Revalidate each identity and geometry and reserve the tree
before moving any window. Require all current tiles or an empty
destination. The broker requests a fresh list after a saved layout
operation. The model applies the preferences through ordinary actions.

Application requests are `OPEN A`, `SPLIT A B` or
`SPLIT A B C`, with distinct names from `firefox`, `mail`,
`news`, `term` and installed registry names prefixed by @. A single window gets focus. A split puts A on the left,
B on the right and optional C below B in the right column.
The shared td-agent-prompt planner parses these requests, tracks
missing apps, selects the next launch and chooses focus or split
placement. The compositor supplies revalidated tile handles, the
spare workspace and live launch state. It owns the deadline and
executes each effect. It requires a single visible, unparented tile for
each running app. It refuses ambiguous IDs, windows on another
workspace, fullscreen and mapped child dialogs. The Firefox IDs
above count as the same app. No title becomes a launch argument.

For a terminal use the fixed home-terminal authority request. For
other missing windows, check every missing name against the launcher
table and installed set. Start only those apps through the
launcher's supervised start path. The status tick advances the list
after each window maps. The whole wait lasts
up to 90 seconds. Failure or cancellation stops further starts.
Already requested units can still open. During this wait, new
windows can resize earlier tiles but cannot replace their identities.

When all windows are present, recheck the tiles, input state and
destination and apply focus or placement immediately. The status
tick completes a pending layout even if the viewer has yet to draw
the new windows.
When unrelated tiles share the workspace, move the requested windows
to the lowest empty workspace and switch to it. Refuse the split
if no such workspace is available. Otherwise replace the requested
tiles in place. Both columns and the right column's rows divide
their space equally. The left window takes focus.

If a question is canceled and replaced before its fixed launch checks
in, the same launch handles the replacement. Opening a protected client
dismisses either prompt, giving up local input capture on the next event.
Only an installed session publishes `agent-picture` beside `desktop`, with
the same primary-human peer check. Processes with that account's full
authority can collect a submitted picture or supply an answer, including
an action for a live request. Each connection sends one
opcode byte.
All integers are big endian. After a fixed Agent launch, 1 consumes a
ten-second launch indication and returns one byte (0 ordinary window,
1 wake broker, 2 canceled). A simultaneous ordinary launch can consume
the indication. Opcode 9 collects a live submission once or gets EOF.
The response starts with a u64 request number and 2048 zero-padded
question bytes. For an all-zero question the only remaining fields
are a u32 clip length and mono PCM for captions. For desktop questions,
send seventeen 32-byte comparison keys. The first covers the workspace
and eligible surface identities and placements before any crop. The
next eight cover their numbered tiles and available pixel digests,
terminal text digests or view revisions. The last eight identify the
corresponding surface generations independently of placement or displayed
content. Match native input by this identity and its advertised revision.
Missing slots are zero. Use existing observations only.
These broker-local keys confer no authority. Follow with
three prior question and answer pairs of 2048 and 512 zero-padded bytes
each in chronological order, unused pairs first, a u32 byte length
and up to 20480 bytes of UTF-8 window context, a u32 clip length (zero
for text), the mono PCM bytes, then u32 width and height and packed
RGB. Width and height are both zero before a requested capture.
Opcode 11 takes the number and a 512-byte zero-padded tool command.
`MORE CONTINUE` spends one round for a tool the broker ran locally.
Consume the old choices and return a fresh prompt without pixels or
window details. The broker retains the tool result.
Keep that socket for a deferred result. Opcode 16 connects a separate
channel for one local hands-free session. Return EOF unless a channel
is needed. Acknowledge with byte 1, or 2 if a provider submission is
also pending. Both channels are nonblocking after setup. Send one
event at a time with an ASCII tag and u16 length. Allow 4800 bytes for
300 waveform blocks and 4096 bytes for terminal text.
Expect one ASCII decision byte within five seconds. W requests a new
sample. Drop the channel on cancellation, disconnect or invalid reply.

* For D (action) or R (awaiting redraw), send elapsed milliseconds
  as u32. C continues without window data. L requests a fresh
  window list. Neither decision includes pixels. The broker chooses
  between them as described in td-agent/DESIGN.md under “Desktop
  questions”. For Q (query complete or expired), send no data.
  After a native action reply, report N for a new revision of the same
  tile or X for a lost target, both empty.
  While awaiting an updated view, P carries u32 milliseconds since
  the reply. L continues with window numbers. Report an unverified
  receipt if the target was lost or the broker stopped waiting for
  a new revision. Refuse a duplicate native action on the same
  surface generation and revision during a task, including after
  the window list changes.
* T carries the watched terminal's eligible UTF-8 text or zero bytes
  if absent. S requests the text-only summary.
* V (recording) and H (held clip) carry the current clip's waveform
  as blocks of eight u16 magnitudes. I interrupts playback and S
  submits. R may restart a held clip. A (successful answer) has no
  payload. P requests playback and another recording. Check the
  current physical seat and viewer binding before applying a decision.
  Drain and ignore any outstanding decision from a previous turn.

LOOK requests one screen for the next round. Prefix inspection
commands with MORE to request a result. LIST requests numbered
windows without pixels. READ N returns a description and CROP N a
single rectangle with its desktop origin. Check the listed tile's
generation and placement again. VIEWS takes two to four distinct
digits from 1 to 8 without separators. Recheck each listed tile as
for READ and return only visible text, at most 3600 bytes divided
equally across the requested numbers. Strip recognized action and view
headers and quote each excerpt on one line. Mark unavailable or truncated
excerpts. VIEWS grants no terminal or browser input.
Restrict gestures after a crop to
its target. SEARCH N query sends up to 128 printable bytes to the
selected native app's td_visible_text_v1 object on the seat queue.
Event 0 carries the submission serial (high then low u32) and query
string. Request 1 returns the serial and up to 4096 UTF-8 bytes.
Only accept a response from the expected client for a live query,
on the same tile. Wait at most eight seconds. Keep bounded results
as untrusted task context. All observations count against the round
limit. Firefox and td-web support NEWTAB, NEXTTAB, PREVTAB, RELOAD
and FORWARD through the same checked key path as ADDRESS. For td-web
NEXTTAB and PREVTAB use Ctrl+Tab and Ctrl+Shift+Tab. The installed
launcher name remains `@web`. URLs travel as visible keystrokes.

A td-web READ with a `Web view N` header grants one immediate
`WEB W command|` on that same listed tile W and view number N. As for
native actions, strip the final `|` to preserve trailing spaces. Remove
the header from the untrusted result. Recheck the eligible description,
seat and workspace before dispatch. Deliver the U+E000 marker, N,
a space and up to 100 printable ASCII command bytes via event 0 above.
An ordinary SEARCH cannot send the marker. td-web validates the command,
including link and tab numbers, and answers with the existing serial.
A browser response reports dispatch or refusal. Read the page again to
verify navigation. The view number is client supplied like the app ID.

Opcode 14 rechecks the active workspace, task budget and idle seat
before a saved layout operation. Opcode 4 with that number checks
that the collected request is still active before dispatch, returning
one byte, 1 or 0. Opcode 3 takes the number and 512 zero-padded answer
bytes. Opcode 6 carries a failure in that format and leaves the model
history unchanged. Only a matching live prompt accepts a reply. Processing the model
request belongs to td-agent (its DESIGN.md, "Desktop questions").
Opcode 23 delivers a completed caption with its serial and 2048
zero-padded bytes. Opcode 24 previews the same field and returns the
liveness byte. Accept both only for a live caption request.
Opcode 25 asks the person whether the agent may run a command as them.
It takes the number, 20480 zero-padded command bytes and 512 bytes of why
they are asked, and answers one byte: 1 to run it, 0 refused, 2 when the
command is not printable ASCII and newlines or cannot be shown whole, 3
for a background goal, which has nobody at the prompt. A closed socket
answers no. One command waits at a time: a second request is closed
before anything else about it is looked at.

Show the whole command, each line marked, below the reason, which a model
wrote part of. A row has up to 120 characters of it, about as many as
still read easily. What does not fit goes on further pages, each with
the reason, the keys and "Page 2 of 3": Space or Right turns to the next
and Left back. The compositor keeps the text and the page and decides
what was seen; the agent hears only the answer. Every page's paint gets a
number before it is made. A key turns a page only when its evdev time is
after that paint was on glass, so the last page comes up only after every
other was shown. Only `Y` on the seat that holds the prompt runs the
command, and only once the last page has been up, with an evdev time at
least 700 ms after the page that is up was on glass. A key pressed
earlier and read later does not count. `Y` before the last page says
that there is more. `N` refuses on any page. Enter and other text do
nothing. The keys that cancel the task drop the command with it on any
page, as do a pause, the lock and the attention screen. Another display
size lays the pages out anew, from the first and with none seen.
Recheck the task, the seat and the size at the key.

A viewer's keys do not say what it showed when they were pressed, and
its frames and keys are separate streams. So a viewer is asked only
about a command of one page, and `Y` counts 700 ms after the card was
set; one that needs more pages is answered 2.

The card waits as long as its task lives, and the round's end moves to
the task's. No shorter time is needed: nothing is spent and nothing else
of the task goes on while it waits, and a person still reading would
lose what they read. The task's own time, which the person sets, ends
it, and then the task with it. The compositor runs nothing: any process
that can open this socket already has the person's authority, so the card
keeps the agent to the person's answer and grants a caller nothing.
Opcode 26 asks for time while the agent judges or runs a command. It
takes the number and big-endian u32 seconds, moves the round's end to
that far from now, never earlier than it was nor past the task's, and
answers the seconds the task has left as a big-endian u32, 0 for a round
that has ended.
Opcode 7 takes the same fields as a reply. It previews text
without committing history, acting or enabling copy. It returns the same liveness
byte as opcode 4. Closing the session rejects later previews.

Opcodes 17 and 13 take a 32-byte lowercase hexadecimal conversation ID.
With 17 the broker proposes a fresh ID followed by the round limit
(u8, 2–96) and task timeout (big-endian u16 seconds, 30–3600).
Apply limits before the first collection, measured from submission.
The broker waits on the socket for the
current task's final answer or status. Reply immediately with 1 to
accept a subscriber or 0 to decline. On acceptance immediately send
the first submission serial (big-endian u64) and the established or
proposed ID so td-agent can match activity to the turn. Keep one subscriber for all
rounds. Signal each subsequent ready round with one ASCII N on that
socket. A lost subscriber interrupts the turn. The broker collects each
subscribed round with opcode 21 and the first serial, using the opcode
9 reply format. Refuse a stale serial or an unsubscribed request for a
subscribed round. Opcode 9 still collects speech, captions and requests
without a subscription. On completion write a flags byte (bit 0 creates a log, bit 1
marks a successful answer), the established or proposed ID, a 2048-byte question
and a 512-byte answer, both zero-padded. Drop the socket on
discard or Escape. Pausing an active task with Tab sends an interrupted
status if subscribed. Captions alone have no subscriber.

For a foreground /history or /resume submission, reply to opcode 17
with 2 and the 2048-byte command instead of subscribing. Never collect
it as a model prompt. Wait up to 30 seconds for a success byte (1 for
success, 0 for failure). Read a 32-byte conversation ID, three prior
pairs in opcode 9 format and a 512-byte status, all padded with zeros.
An all-zero ID leaves the current conversation intact. Apply the reply
only to the same live submission after checking the seat and fields.
The broker owns selection and log access. This exchange writes no turn.
Mark reserved commands with local viewer mode 4. The viewer forwards
them as text only to hosts speaking desktop protocol 8 or later.
Version 7 continues to support the hands-free return path.

Opcode 13 resumes a saved conversation from the full td-agent window.
Any process with the primary human's authority can submit a desktop
task this way. After the ID send a 2048-byte question and three prior
pairs in opcode 9 format. An all-zero question opens the prompt with
history, without recording or submitting. Return 1 on success, 0 on refusal.
Check the ordinary seat and avoid replacing a different prompt or
pending input. The local input adapter notices an open card before
routing the next event. On the remote seat use F7's input handoff
including any held Enter. A refused send restores the previous card.
Each turn begins without a picture.

The viewer uses F7 and a separate prompt on the remote seat. A local
prompt and viewer attachment exclude each other. The viewer prompt
uses the ordinary remote desktop admission rules, including while a
physical lock has been presented. Its text and keys stay on that seat
and releasing the seat drops it. Both paths withhold pictures during
secure attention, protected-client use and resume holds.

### Sound Recorder

On an installed desktop, decimal opcode 22 on the human session's
`agent-picture` socket asks for a local voice memo. Match the caller
to the focused human Wayland process by PID and pinned proc directory
as for viewer voice. Any such process can ask. The card identifies the
destination by client number and a bounded copy of the window's
self-reported title. Keep the focused surface and its generation pinned.
Recheck focus, mapping and seat restrictions on every card action and
status tick, including before release, and cancel on a mismatch.
Only accept requests once the status sampler has ticked.
Keep the display awake while the card is open. Refuse when the display
is asleep, waking or awaiting Display Off, while another overlay or
desktop prompt is present, during resume holds, on a private screen,
with a protected client or with a viewer attached. Exclude a viewer
while the card is open.

The local seat has 30 seconds to press Super+R on the card. Only then
start a five-minute recording through td-audio. Display elapsed time
and peak level every 200 ms, distinguishing silence, quiet input and
clipping. With room below the meter show the last two seconds as
eight peak bars per block. Keep this waveform on the local card.
Enter requests the final audio and gives the requester the clip.
Allow five seconds for the worker to finish after a stop request. At the time limit
hold it for Enter for one minute. Escape discards it, as do a lock,
secure attention, a protected client or a disconnect before release.
The clip has no caption or agent destination. The reply is the big-endian
u32 byte count and the little-endian mono PCM in applications/audio.md.
A first byte of 1 indicates capture failure. EOF before a complete
reply gives the client no usable memo.

### Screenshots

Print captures the PUBLIC scene as it stands at the press: the tiles, the
bar and the status line, rendered by `Scene::render_screenshot`, which is
the ordinary render without the cursor and without any compositor overlay
(the launcher, the sheet, the screenshot card itself). It is never the
attention screen or the lock surface, whose pixels only `render_display`
draws, and the press opens nothing behind another overlay, on a private
screen, or while a resume withholds input. A drag in progress ends first,
so its drop hint is not in the picture, and the bar shows its status line
rather than an earlier screenshot's notice. The capture is BGRX at the
scanout size, held by the card that the press puts up and dropped by
whatever closes it: a key, a lock, or secure attention. The card is
modal, as the sheet is: the launcher and the sheet refuse to rise over
it and it refuses to rise over them, presses are withheld from clients
while it is up, and hover is withdrawn.

The card's keys hand the capture to a worker thread of its own, one job
queued behind the one running; a press past that is told
`SCREENSHOT BUSY: TRY AGAIN` on the bar and the card stays up with the
same capture, rather than a job being queued without bound. A key that
chose a copy or a save is the person's decision about public pixels, so
a queued job completes even if the session locks before it is done. The
input layer settles the card's capture from every answer, a failed
closing paint included, so a card that is down never swallows keys.
The worker encodes PNG with td-png's encoder (td-png/DESIGN.md,
"The encoder"), mounted with td-inflate's DEFLATE encoder and the engine's
CRC and not the decoder, so neither the encode nor a file write holds
the runtime lock or the input reader. Its outcome replaces the bar's
status line for four seconds, ended by the sampler's next tick past
them: `SCREENSHOT COPIED`, `SCREENSHOT SAVED: ~/NAME`, or
`SCREENSHOT FAILED:` and why. Only that tick ends it, so a session whose
bar sampler failed to start keeps its last notice up.

COPY makes the picture the seat's selection, a compositor-owned source
offered as `image/png` alone (the one-seat clipboard above). It follows
the physical key that chose it, not a client's focus, so it is taken
with no client focused too and offered to the next client that is. It
replaces only the selection that stood at the key, or an earlier
screenshot's: a client that copied or cleared something while the
picture encoded keeps what it chose, and the notice says the copy
failed, while two copies in a row leave the second. A VM export of it
is refused as not text. A compositor-owned source is refused outright
when the clipboard writer did not start, since no paste could read it. Pastes share that writer's
two-transfer queue and five-second bound with the VM bridge's text, so a
reader that takes a multi-megabyte picture slower than that gets a cut
transfer.

SAVE writes `screenshot_YYYY-MM-DD-HHMMSS.png`, the bar's local time, in
the home folder, created new and readable by its owner alone (mode 0600,
since a screenshot shows whatever was on the screen); a name taken in the
same second gains `-1` to `-9`, and a write that fails removes its partial
file. Only the direct profile saves, and only where `HOME` names an
existing absolute directory: there the compositor runs as the person
whose folder it is. The paired compositor runs at its reserved account,
which owns no such folder and may not write the human's, so its card
offers copy alone. A save there needs a human-side writer the authority
starts, a separate increment.

Everything in that table is taken FROM the focused client, and this list
takes more than the one it replaces: the four arrows, Enter, and
`t`/`v`/`h`/`q` where `b/f/p/n`, `x` and the digits were taken before.
Anything else under Super still reaches the client, which is what
td-term's own untranslated-chord rule below turns on.

A prefix buys keys at the cost of a press, and this table is nowhere near
running out of them: the movement bindings were `Super+b/f/p/n` and the
layout ones `Super+x` followed by `1`/`2`/`3`, both from Emacs, so the
operations done most often cost two presses each. The arrows say the same
thing as `b/f/p/n` without a mnemonic to learn, and `v`/`h`/`f` name their
own axis. If the table ever does outgrow one modifier the answer is a
second modifier rather than a prefix, since a chord is one motion and a
prefix is a mode with a state nothing on screen reports.

Left and right modifier keys are tracked independently. A compositor chord
consumes both the press and release of its command key. Its modifier
transitions still reach the focused client, as do ordinary keys and their
releases. Arbitrary keymaps, touch, calibration, gestures, and real GPUs
are later increments.

A pointer device reports one of two different things, and the compositor
accepts both. A RELATIVE device (EV_REL) reports a distance to add to
wherever the cursor already is; an ABSOLUTE one (EV_ABS) reports a PLACE in
its own units, which is what a tablet, a touchscreen and td-vmm's
virtio pointer report. Only the second can be trusted to arrive at an
edge. A relative pointer inside a VM is integrating deltas the host stops
sending the moment the host's own cursor leaves the guest window, so the
guest cursor and the host cursor drift apart and the last column of the
output becomes somewhere the operator cannot point — the compositor has no
way to tell that from a mouse simply not being pushed further. Nothing in
the guest fixes that, because the missing motion never happened; an absolute
device does not have the problem to fix, since each report says where rather
than how far. The td-vmm desktop attaches an absolute pointer over the
same virtio PCI transport as the disk. The compositor also accepts
relative input on machines with a mouse.

That a device is ATTACHED is not the same as a device ANSWERING, and only
the second is worth a check. So the compositor prints `TD-POINTER-ABSOLUTE`
with the node and the span for each device that returned one, and the
headless boot oracle latches that line. Headless there is no host cursor and
so no motion at all; what the boot proves is enumeration and the answer,
which is exactly the half no unit test can hold up. The gate machine has no
absolute device, so a compositor that never asked — or that asked and
dropped the answer — passes every test in `input.rs` and still reaches an
image whose pointer cannot cross the screen. The span rides along because it
is what the mapping divides by, and a WRONG one is invisible everywhere
else: `declared` refuses only a span of zero, so `0..1` is admitted and maps
every report to one of two positions. Nothing parses the numbers — the
oracle latches the substring — so they are there to be read by a person
looking at a console, which is the only thing that can tell a plausible
range from the device's real one. A touchpad (below) prints
`TD-POINTER-TOUCHPAD` instead, adding its resolution. No td-vmm device is one,
so the oracle neither expects nor sees it.

WHERE it is printed is the load-bearing part, and it is not beside the
`EVIOCGABS`. The line comes off the argument the reader is about to build
its `DeviceState` from, because the property is not that an answer was
ASKED FOR but that it is USED. Printed at the ask, an answer dropped
between the two — the reader handed `None` — would leave the marker and
the whole unit gate green while every report on that device was read as
relative motion of zero, which is the same dead pointer by a different
route.

Only the HEADLESS invocation is covered that way. The interactive runner
attaches the same device and nothing tests its argv, which is where an
operator would meet the failure — and is also why it is left: that runner
has a person in front of it, and a tablet missing from it presents as the
cursor not reaching the right edge, which is the complaint this whole
mechanism came from.

And "covered" means by the deployment boot proof rather than by the
branch gate, which is a weaker guarantee than the rest of this document
describes. `system-x86-64` owns no gated check, so the oracle that latches
this marker runs only in a full image build; `td-builder ready` goes green
over a commit that broke the pointer entirely. Every claim above about
what the marker catches is therefore a claim about `native-boot-system`, and
whoever changes this path should run it rather than trusting the gate.

Absolute axes are declared per device rather than per report, so each node is
asked when it is opened — and only then, bar the recoveries below — for where
ABS_X and ABS_Y are and what they
report over; a device that refuses is relative, which is the ordinary case and
not an error. A report is then mapped in two steps that keep evdev's units out
of the scene: `input.rs` turns a raw value into a `Fraction` of that declared
range, and the scene turns a fraction into a column or a row of the output.
The fraction is an exact rational — the device's own offset over the device's
own span, neither reduced nor rescaled — because the device is not the only
thing quantising, and each quantisation costs a pixel.

A producer that floors `column * 32767 / width` reports column 799
of an 800-wide screen as 32726. Flooring again in the compositor can
lose a pixel. The scene keeps the raw fraction, rounds once and clamps
to the screen. The interactive viewer rounds to the nearest tablet
coordinate. The boot harness rounds `column * 32768 / width` up for
the 1280-pixel output. `every_host_column_survives_pointer_scaling`
checks all three conventions, including the rightmost column.

A value OUTSIDE the declared range is the edge it went past rather than an
error: drivers do report past their own bounds, and the operator pointing off
the end of the tablet means the end of the screen. Where a device reports
both kinds in one frame the PLACE wins, since a delta is a correction to a
position the device has just restated.

A report reaches the scene with BOTH coordinates even though the kernel omits
an axis whose value has not changed. The missing one is answered from where
THAT DEVICE last was, held by its own reader — and before its first report,
from the `value` field of the same `EVIOCGABS` that gave the range, which is
the axis's position at the moment it was asked. Leaving the cursor's own
coordinate in place would look right until anything else moved it: a mouse
between two stylus reports would leave the axis the stylus did not mention
wherever the MOUSE put it, which is nowhere the stylus is.

The same argument decides a frame that names NO axis. An absolute device's
frame is a place unless the only thing in it is a distance, so a BUTTON alone
is placed too — a click that did not move is the ordinary case rather than a
corner one, since the kernel drops both axes as unchanged when a tablet is
tapped twice in one spot. Read as a zero delta it would click wherever the
shared cursor happened to be. That makes the rule broader than "a position
beats a delta": a button beats one as well, so a hybrid device sending a
button and a delta together in one frame has its delta dropped. Nothing on
this hardware profile is such a device, and the alternative — clicking at a
place the delta has not been applied to — is worse than losing the motion.
A dropped batch (`SYN_DROPPED`) and a button
overflow both abandon the half-built frame and every button believed held,
and both KEEP that position rather than reverting to the one the kernel gave
at open — it is not frame state. Both then RECOVER by the same path, which
is worth stating because only one of them is the kernel's doing: an overflow
discards this crate's own half-built frame, `EV_ABS` values and all, and
goes on discarding to the next `SYN_REPORT` exactly as a drop does, so the
held position is stale in the same way and for the same reason.

Keeping it is not enough on its own, though, and the recovery boundary is
where the difference shows. The kernel compares an axis against the value IT
last emitted, not the one that arrived, so an axis that moved while reports
were being discarded is never re-sent: the held coordinate would be wrong
until that axis happened to move again, and a click in between would land at
the wrong place indefinitely. Only the device still knows, so the
resynchronising `SYN_REPORT` re-reads both axes and the freshly declared
`value` replaces the held position AND is published as a frame of its own.
Publishing is the half that is easy to leave out and useless to omit: from the
recovery onward the kernel sends only changes, so a device that moved during
the gap and then stopped would leave the cursor wherever it was until it
happened to move again. The reader cannot ask a device itself — it takes an
`impl Read` so its tests can drive it from a byte slice — so it is handed a
resync it can call, which production closes over a second handle to the same
node and a test answers from a fixture. That handle is a `dup` rather than a
second `open`: two opens of an evdev node are two CLIENTS, each with a buffer
the kernel fills, and the one nothing drains is what produces dropped batches
in the first place. A resync that fails leaves the held position standing,
which is the best remaining answer rather than a jump back to open.

What that answer CANNOT be is a position at the boundary, and it is recorded
because it looks like an oversight and is not. `EVIOCGABS` reports where the
device is NOW, while the reader is replaying records read earlier — up to a
batch of them — and the kernel may hold more still. So a device that moved
between the resynchronising `SYN_REPORT` and the ioctl answers with the later
place, and a frame replayed from that batch carrying only a BUTTON is put
there rather than where it was pressed. Reading one record at a time would
not close it: the kernel's queue is ahead of the reader whatever the batch
size, and the events reconciling the two are exactly the ones not yet
delivered. Nor is discarding the rest of the batch a fix — those records are
valid, and throwing a click away outright is worse than landing it a little
late. The error is bounded by how far the device moved in one batch and ends
at the next report for that axis, where the alternative — not publishing —
is stale without bound and is the failure this recovery exists for. It is
also self-limiting in the case that matters: a button-only frame is a device
holding still, and a device holding still is one the snapshot agrees with.

What this does NOT do: it does not calibrate (the declared range is taken as
true), does not map to one output among several (there is one), does not
change the WIRE — clients still receive surface-local coordinates from the
cursor's position, and `wl_pointer` has no absolute motion to receive — and
does not move the cursor for a device that has produced no events at all.
Anything a TABLET does produce places it, though, and from a position no
report carried: the first frame, even one carrying nothing but a button, and
the recovery frame after a dropped batch. Both are the seeded position above,
and both are a jump by design rather than an exception to this.

A laptop TOUCHPAD declares ABS_X and ABS_Y too, and reports an absolute
finger position with no `EV_REL` at all; read as a tablet, the cursor would
teleport to wherever a finger lands rather than being dragged by it. So
`input.rs` asks what kind of device declared the axes, and asks sysfs rather
than a new ioctl: `/sys/class/input/eventN/device/properties` carries the
`INPUT_PROP_*` bitmap and `.../capabilities/key` the key bitmap, both
world-readable files found by the node's own basename, as `framebuffer.rs`
finds `/sys/class/graphics`. The compositor runs in the root mount
namespace under `td-login exec-service-as`, so sysfs is in reach, and only a
device whose axes declared a span is asked. A node is a touchpad exactly
when its properties include `INPUT_PROP_POINTER` and exclude
`INPUT_PROP_DIRECT`, and its keys include `BTN_TOOL_FINGER` and exclude
`BTN_TOOL_PEN`, udev's `finger_but_no_pen`.

That is what Linux 7.3.11's touchpad drivers set and what td-vmm's tablet omits. Synaptics, elantech, byd and synaptics_usb set POINTER and the finger
tool outright. `input_mt_init_slots` with `INPUT_MT_POINTER` sets both, and
alps (its multitouch protocols), focaltech, bcm5974, the Magic Trackpad
(hid-magicmouse) and hid-multitouch on a `HID_DG_TOUCHPAD` application ask
for it. cypress_ps2, appletouch and sentelic advertise the finger tool
without POINTER, so they stay tablets. `virtio_input` copies a device's
property bits from its config space; td-vmm's tablet advertises left and right
buttons without a finger tool or pointer property. A touchscreen is DIRECT and a pen tablet has a pen, so both stay tablets.
Every failure — a missing or unreadable file, text that is not a bitmap, an
attribute longer than a page — keeps the tablet reading, which is the
behaviour before this existed, and none refuses the device.

A touchpad's frame is always a DISTANCE. One finger is in contact when
`BTN_TOUCH` and `BTN_TOOL_FINGER` are both held and no `BTN_TOOL_DOUBLETAP`
through `BTN_TOOL_QUINTTAP` is, and only then does the travel between two
consecutive reports of that contact move the pointer. The first report of a
contact only anchors. A lift, a hover (the finger tool without `BTN_TOUCH`)
or a second finger clears the anchor, so a new touch never jumps and the
pointer does not leap when the emulated position changes finger.

With `BTN_TOUCH` and only `BTN_TOOL_DOUBLETAP` held, two fingers turn
the wheel instead. Each 3 mm of travel (48 scaled pixels) gives one
notch, upward for travel toward the keyboard and rightward for travel
to the right. The first axis to reach a notch takes the gesture until
the contact changes. If both cross together the larger distance wins,
vertical on a tie. Partial travel carries between reports on that axis.
This emulates a discrete wheel (§3), including over the bar. It uses
no kinetic scrolling. A contact key transition or an
`ABS_MT_TRACKING_ID` change clears both anchors, the direction and all
remaining travel, even for fingers replaced inside a single report.

Each axis is anchored only on a value a report has NAMED since open or the
last discard. The kernel omits an axis it believes unchanged, so an omitted
axis is the last named value and adds no travel; one never named since then
adds none and anchors nothing until a report names it. Neither the
`EVIOCGABS` `value` at open nor a snapshot at recovery is used, since it can
be newer than reports still queued, and anchoring on it would turn that
difference into a jump.

Travel is scaled by `input_absinfo.resolution`, units per millimetre from
the same `EVIOCGABS` answer, at 16 px/mm: each axis's own where both state
one, the one stated for both where only one does, assuming square units.
A driver that states neither has its X span taken as 1024 px for both
axes, on the same assumption. Integer arithmetic carries each axis's
sub-pixel remainder, so slow motion is not rounded away. There is no
acceleration curve, so the one constant serves both reach and precision: a
60-70 mm pad crosses about 1000 px per stroke, and one pixel is a sixteenth
of a millimetre.

One finger tapping for 30 to 180 ms gives a left click on lift. Both
axes must be known at landing. Throughout the tap, the sum of the
absolute X and Y distances from there must stay below 16 whole scaled
pixels (about 1 mm). The first contact report alone can start a tap.
Additional fingers, a replacement tracking ID, physical button changes
or a held button on the pad, relative motion and wheel steps cancel it.
When no seat button is held at lift, the ordinary button path takes the
press and release in the same frame, including its overlay and grab rules.

A touchpad report timestamped from the last received non-modifier
keyboard press or repeat up to 250 ms later suppresses that contact’s
pointing, scrolling and taps until lift. Reports timestamped before
the key are outside this window, including after a wall clock step in
an unpaired session. This uses evdev timestamps across the seat and
stores no typed character. Physical buttons still work.

An `ABS_MT_TOOL_TYPE` palm report also suppresses the contact. Slots
0 through 127 retain their tool type across tracking IDs until it
changes or the stream is discarded. At each report an active palm
slot suppresses contact even if the palm was named only while
hovering or in an earlier contact. Unmarked palms cannot be detected
by shape.

A clickpad's press arrives as `BTN_LEFT` and is
forwarded with its frame. `BTN_TOUCH` and the `BTN_TOOL_*` keys lie outside
both `BTN_MOUSE..=BTN_TASK` and the XKB key range, so no client sees them.
A discard — `SYN_DROPPED`, a button overflow, or the attention cutoff's
quarantine — forgets the contact keys and every named axis value, as it
forgets held buttons. The kernel re-sends no unchanged key, so a belief
kept across the gap could be wrong in either direction: a lost
`BTN_TOOL_DOUBLETAP` release would leave the pad dead, and a lost
`BTN_TOOL_FINGER` release would let two fingers or a hover move the
pointer. Motion resumes after the next real contact transition; the cost
is that a finger kept down across a drop, or already resting on the pad when
the compositor opens it (the kernel sends a new reader no key state), moves
nothing until it is lifted and set down again. The recovery then publishes
NO place for a touchpad and asks the device nothing. A touchpad prints
`TD-POINTER-TOUCHPAD` with its span and resolution in place of the absolute
marker.

Deferred: edge scrolling, pointer acceleration and per-slot
coordinate tracking. A device that changes
the emulated finger without sending a tool or tracking ID transition
can still report a jump. The td-vmm fixture has no touchpad. The
tests in `input.rs` use synthetic touchpad reports.

The rest of the class is still a stated limitation. Any other node whose
ABS_X and ABS_Y both declare a span is admitted as a tablet. A gamepad's
left stick is ABS_X/ABS_Y, so moving it would take the cursor over, and it
sets no property, so the classification above cannot tell it from td-vmm's
virtio tablet, which sets none either. An accelerometer node declares
those axes too and would fly the cursor around with the tilt of the
machine; most set `INPUT_PROP_ACCELEROMETER`, which nothing reads yet. The
stock td-vmm fixture has only a keyboard and a virtio tablet. The USB-enabled kernel can expose additional HID
devices; startup enumeration does not distinguish their intended use.

Compositor commands act only on key presses. Evdev autorepeat records are
ignored for both compositor and client delivery. A held `Super+v` therefore
splits once rather than once per repeat interval. Ordinary keys omit XKB's
`repeat=no` property and libxkbcommon 1.11 treats symbol keys as repeatable
by default. Clients combine that per-key property with
`wl_keyboard.repeat_info`.

Scanout sits behind `output.rs`'s `OutputBackend`, implemented by fbdev's
`Framebuffer` and by the KMS swap chain in `drm.rs`. The trait is `output`,
`supported_formats`, `begin_frame(damage)`, `present`, `frame_presented` and
`recover_stalled_frame`, with provided methods:
`dimensions`, a view of `output()`, `paint`, which renders a scene into
the target and submits it, and `paint_clipped`, which redraws only damage
into the retained target and submits it. That split is
`applications/hardware-rendering.md`'s output-backend row, and it exists
so the fbdev assumptions the renderer had absorbed become one backend's
answers rather than the shape of the code.

**`paint` is defined as SUBMIT, and that is the load-bearing part.** It
returns a `Submission`: `Presented` means the pixels are on glass, `Queued`
means submitted and not yet visible. fbdev always answers `Presented` because
its `write` returns when the bytes are the device's and there is no later
event to wait for; the KMS backend answers `Queued` and completes at the page
flip. `Queued` was named before any backend produced it, and that was the
point: a caller written against a `paint` that returned `()` would have encoded
"the frame is visible" as an assumption no type could correct, and widening
the contract afterwards means auditing every caller instead of none.
The compositor therefore keeps the answer rather than discarding it, and
the debt a repaint clears is "the scene has been submitted", which is a
claim it can make. `Display` (`display.rs`) holds that answer with the
rest of what the display owes the scene: the owed paint and its damage,
the frame in flight, a driver reset and display sleep. A paint the
backend refuses is its own type, `PaintRefused`, which `?` does not turn
into another error. The paint stays owed, and only a caller whose own
answer is that paint reports it as its failure. A new repaint request
invalidates the prior answer before either compound-commit deferral or
backend I/O; explicitly deferred repaint does the same. A pending or
failed request therefore leaves no answer, and only that request's
successful backend answer can fill it again. This is submission
bookkeeping, not request-bound consent. Headless observers and public
capture require `Presented`. The status sampler uses the last successful
submission to recognize a retained frame. What reached the
screen is counted in paint EPOCHS: each successful paint is numbered, and
the newest known to be on glass is recorded (at once for `Presented`, at the
completion or the watchdog's recovery for `Queued`). Presentation evidence
names the epoch it needs, which is the first paint that renders the scene as
it stands, and waits for it. An earlier frame cannot stand in for a later
one, and trusted prompt identity and cancellation are still checked by the
consumer.

`Damage` travels the other way. `Unknown` means the caller does not know what
changed and a backend may discover it — fbdev compares its own shadow copy —
while `Whole` means what the device holds cannot be trusted, and `Region`
that the frame changed only inside the rectangles it names. A tiling command requests
`Whole` to repair the device. Fbdev has one shadow of the written pixels,
and KMS has a shadow for each scanout buffer. Damage is cleared only
on a successful paint, so a failed one still owes the whole output —
`a_failed_paint_keeps_the_whole_output_owed_for_the_next_one` is what holds
that, and it fails if the clear is hoisted above the paint.

An idle status tick renders only the top 24 rows into the retained software
frame, including the part of a drawn pointer that overlaps them; a pointer
on the KMS cursor plane is in no frame. Both backends
present that frame through their usual shadow comparison. Each KMS buffer
can therefore catch up even if its last contents predate the current window.
Initial, deferred, failed and whole-output paints require the full scene,
as do compositor overlays, drag hints and private screens.

A paint owed only by wl_shm refills, in-place dmabuf swaps and landed
dmabuf copies redraws only their damage. A swap adds no damage until
the copy lands. Each update maps its buffer damage
through every layer its surface is drawn as onto the output
(`Scene::damage_on_output`) and adds it to the owed clip. Every
other request for a paint — `repaint`, `defer_repaint`, an ordinary
settle, a status change, a launch cell changing (even inside the paint
that ends it) — drops the clip, meaning the retained frame
may differ anywhere; a failed paint and a refill read that failed part
way do the same, and a successful paint leaves it empty. A clipped
paint, like a status one, cannot begin a pointer-free run. The paint
relies on `begin_frame` handing back the frame the last successful paint
rendered, which both backends' single composed frame does. Taking a paint
already owed (`flush_paint` at a flip's completion, the watchdog) asks
for nothing new; a wake from sleep paints whole, since it is what may
begin a pointer-free run. When
the clip holds a region, the damage is `Unknown` and the scene allows
it — no overlay, private screen, drag hint, portal dialog or viewport —
`OutputBackend::paint_clipped` renders each rectangle into the retained
frame (`Scene::render_clipped`). A rectangle is first grown until it
holds whole every title band, border strip, the bar and the drawn
pointer it touches, which are then drawn whole; the background and
client layers are cut to it, in the full render's order. The result
equals a full render byte for byte, which randomized tests check over
scenes of tiles, stacked and tabbed runs, fullscreen windows, crops,
subsurfaces above and below, menus, the bar and software cursors.

Completions are DELIVERED to the runtime, not polled from a repaint. An
earlier trait carried a `poll_events` that nothing called, because a draft had
drained it at the end of every repaint and three reviewers independently
showed that response wrong. The KMS landing replaced it with
`frame_presented(frame)`, which the runtime calls when a completion arrives,
and `recover_stalled_frame(frame)`, which it calls when one does not. The
reasons the poll was wrong are the constraints the delivery path meets:

- a page flip arrives on the card descriptor asynchronously, so draining only
  from a repaint means an idle screen never observes one. The client waits for
  a frame callback, which waits for a completion, which waits for a repaint,
  which waits for the client. MET: a thread of its own blocks on a duplicate
  of the card descriptor and delivers each completion under the runtime lock,
  the way each input device's reader does.
- a completion drained after submitting frame N could not be distinguished
  from N-1's, because neither `Submission` nor `OutputEvent` carried a frame
  identity, and marking the just-queued frame as on glass was wrong. MET:
  both carry a `FrameId`, the `u64` a frame's commit round-trips through
  the kernel rather than a correlation kept beside it.
- presentation-dependent evidence must move with it. Application readiness and
  cursor evidence are published today after a successful submit, which is
  correct while submit means presented; under a backend that answers `Queued`
  they would announce a frame that is not yet on screen, and they have to be
  retained until the completion arrives. MET:
  - Readiness and cursor evidence are retained with the epoch that shows them.
    They are published once that epoch is on glass, judged against
    `completed()`, the bytes known to be on glass. The frame last composed is
    no longer on the trait at all. Cursor evidence for a pointer on the KMS
    cursor plane waits for the commit that carries it to complete instead,
    since no frame does.
  - The trusted prompt waits for its own paint, below.
  - One boundary remains submission-timed, deliberately. Hiding the
    secure-attention overlay returns its input cutoff when the ordinary
    screen is submitted, not when it is shown, so input in that window
    reaches clients while the overlay is still on glass. Only closing is
    affected, which the user just asked for. Opening suspends client
    keyboard delivery at once, whatever the paint does. fbdev's cutoff
    likewise precedes the scanout that shows the change.

Naming those is what `applications/hardware-rendering.md` asks for.
Guessing at the response is what it calls painting into the corner.

`supported_formats` answers in `Fourcc`, a NEWTYPE and not an alias for
`u32`. That matters because `wl_shm`'s two enumerants are `u32` as well, and
an alias would let the compiler accept one wherever the other belongs — the
exact mix-up the separate namespace exists to prevent. Those two say what a
client may hand td to copy; a fourcc says what hardware may scan out. fbdev
advertises `XR24` alone, since `open` refuses anything but 32 bits per pixel.
None of these is advertised to a CLIENT for being here: a client is told
only what CPU composition reads (`dmabuf::FORMATS`, "A dmabuf is
imported"). What a backend can put on glass and what td will accept from
a client are separate questions, and this answers only the first.

**One output, upright, at scale 1.** A backend answers `dimensions()`, the
size it scans out and a frame is allocated at, and layout, input, rendering
and the bound on a client's buffer all count in those pixels. `wl_output`
tells a client the same size with a normal transform, scale 1 and the name
`TD-1`. td does not read a connector's rotation property or physical size:
the renderer neither turns nor scales, so reporting either would tell a
client of something td does not do. A rotation or a scale arrives with the
renderer that applies it.

`Runtime` holds its backend as a `Box<dyn OutputBackend + Send>`. Its
constructor takes any backend. No production code outside `main.rs` and
`headless.rs`, which open the device and the headless file, constructs or
holds a `Framebuffer`. Every read of the output's
size goes through `dimensions()`. The three
things that used to be inherent to fbdev are now the trait's, or no
backend's:

- **The row pitch** is `target_stride()`: the pitch the next `begin_frame`
  target will carry. It is a property of the frame target, not of the
  output (a dumb buffer's pitch is the kernel's to choose), and
  `FrameTarget` already carried it. Its callers are the startup diagnostic
  and the trusted prompt, which pre-renders at the exact target geometry.
- **The readbacks** are backend-independent functions in `output.rs`. The
  public capture and the application observer's pixel attribution each
  re-render into a scratch frame that `Runtime` owns, and compare the
  result with what a backend exposes. That is `composed()`, the frame last
  rendered, for attribution, and `completed()`, the bytes the device is
  known to hold, for capture. `completed()` is `None` whenever that is not
  established. A view's geometry is checked before anything is sliced by
  it, and the capture compares and emits only each row's visible bytes, so
  a backend's row padding may hold anything. fbdev answers from its shadow copy, and only while the copy
  is trusted, which is what keeps a failed write from being captured as
  public. A KMS backend answers from its CPU-mapped dumb buffers, and gets
  both readbacks without reimplementing them.
- **The `#[cfg(test)]` fault hooks** stay fbdev's own. A test reaches them
  by downcasting through a test-only `as_any_mut`, so they are not part of
  the production trait.

The KMS swap chain is the second implementation, selected by `run --card
PATH`. `--framebuffer PATH` beside it is a fallback taken only when the card
path does not exist; a card that exists and fails to open or modeset is an
error. `Runtime` drives either through the trait alone; the only difference
it sees is that one answers `Queued`.

The framebuffer is single-buffered from userspace's perspective. The renderer
allocates its frame storage once and composes a full frame after scene changes.
It then writes only the rows that changed, keeping a second allocation holding
what the device is believed to contain. An unchanged scene writes nothing at
all. Rows rather than rectangles: a band is one `seek`+`write` pair, where
per-row column spans would be one pair each and the syscalls would cost more
than the bytes they saved. The shadow copy is marked untrustworthy for the
duration of every write and trusted again only once that write has returned, so
a failed or partial write resends the whole image rather than leaving the device
holding bytes no shadow describes.

The compositor is not the only writer of that device. Under the fbdev backend
it deliberately does not take the VT, and the boot profile keeps fbcon there on
purpose so a recovery console stays reachable; owning the `/dev/fb0` node
through td-seatd does not stop a writer inside the kernel. The built-in
`console=tty0` (td-install/ENCRYPTION.md "Keyboard console") makes the
kernel print its own messages on the VT too, not only what is written
to it; under fbdev they are one more foreign write
the bound below heals, and under KMS they land, as fbcon's other damage
does, in a buffer nothing scans out. Every paint used to rewrite the
whole image and so healed foreign pixels for free, where a shadow copy
that is never distrusted would keep them until a scene change happened
to touch those exact rows. Two things bound that: one paint in every 240
is an unconditional full write, and a tiling command distrusts the shadow
outright, so the repair is both automatic and reachable by a user who
can see the artifact. That bound is counted in
paints, not seconds -- but since the status bar, its interval is effectively
BOTH, and the difference matters to what is written above. The clock changes
the line every second, so paints now have an unconditional 1 Hz floor that no
batching lowers: the bar's own rows are overwritten within one second and the
whole screen within four minutes, on an idle machine nobody is touching. What
that costs is a recovery console's output. Before the bar, an idle compositor
wrote nothing and a message fbcon had printed persisted indefinitely; now the
rows the bar owns are gone at once and the rest within the interval. That is
the price of a clock on a device with a second writer, and it is stated here
rather than left to be discovered on the console it affects. There is still no
page flip, vblank, acceleration, DMA-BUF, or tear-free claim.

Pointer motion is a scene change, and a moving pointer is the highest-rate
source of them. A reader drains up to 64 evdev records per read and takes one
paint for the batch rather than one per `SYN_REPORT`: every record still enters
the seat in order, so a client that keeps reading sees the whole motion path
("Keyboard and pointer deliveries", below, says what one that does not sees),
but the framebuffer
only ever shows the newest state. This is the throttle, and it is
self-regulating — it costs a lone report nothing, because a read returns as soon
as one record is available, and it coalesces exactly as hard as the compositor
is behind. Motion therefore owes a paint instead of taking one, and any repaint
before the flush settles that debt; the flush also runs after device teardown,
so a batch that ended in an error still leaves the truth on screen. The debt is
pessimistic across the paint exactly as the shadow copy is across its write —
a paint that failed leaves the screen owed, never settled — so the owing flag
means "the output may not match the scene" whatever raised it, and a failure
cannot be swallowed by having already cleared it. Together
with damage tracking, a one-pixel pointer step at 1920x1080 writes 14 rows
instead of an 8 MiB image. Both were prerequisites for real GPU hardware, and
neither is a substitute for it: acceleration would make a redundant full-screen
frame cheaper without making it unnecessary.

The SCREEN is the only thing that debt covers, which is why settling a change
runs every step whatever the one before it did and reports the failures
together. Nothing owes the clients their configures: a settle that gave up at
a failed paint lost them outright, and every client would go on drawing at the
size it was last told, which the compositor clips into a rectangle of the wrong
shape — a window visibly the wrong size with nothing in the log and no further
event coming to correct it. Publishing cannot itself fail, so running it after
a failure costs nothing and risks nothing. The same reasoning orders an
overlay's cancelled drag BEFORE the paint that may fail, and promotes a drop
the release has already taken out of the drag's hands: a block left standing
with nothing able to commit or clear it is the same loss seen from the scene's
side.
The shared logical-seat boundary spans a key decision through its runtime
adapter delivery, so evdev inputs remain ordered behind that lock. Partial
pointer records in the direct profile return before acquiring either lock;
the trusted profile includes accumulation and cutoff filtering in the lock.
Each adapter operation
reacquires the scene runtime lock, so a Wayland commit may interleave between
command, launcher, key, modifier, and pointer operations from one report. This
keeps process launch outside the scene lock without changing evdev ordering;
the application card's start request is the one nonblocking queue send made
under it.
An input parse or runtime-delivery error closes that device's reader after
releasing its seat contribution.

**A refused paint is owed, not anyone's error.** The scene is current when
the paint is asked for and `Runtime::repaint` keeps the debt, so a display
that refuses a frame ends no input reader, client connection or authority
worker, and rolls back no overlay. The log says when refusals start and when
a paint is taken again, not each one. The next request retries it, and with a
KMS backend the watchdog does each second; under fbdev the bar's next line
does. Frame callbacks and evidence wait for the paint that lands. Only a
caller that must know its paint was taken asks `try_repaint` and fails closed:
the generation's first paint, public capture, input automation's settle, a
presented prompt, the PIN field, the suspend receipt, and opening or closing
the trusted screen. The reader survives those last two. A trusted screen that
could not be shown selects nothing in that lifetime and keeps capture until
Escape drains it; one that could not be closed stays up, with capture, and
the next key or pointer report asks again.

Launch and reap failures are contained inside the process adapter and leave
the reader active so the launcher can be closed or retried.

### Open with

The open-with card is how the person chooses the application that opens
a document an application asked the portal to open
(td-pdf/DESIGN.md §8.5, "Open with"). The portal asks for it with
`td_portal_manager_v1.choose_handler` and can do no more: the compositor
draws the card, and only input it delivered to the card answers it. The
card (`open_with.rs`) shows nothing the portal wrote but the file name,
which must be the handoff's alphabet `[A-Za-z0-9._+-]`, 1 to 128 bytes;
the request names one to four distinct application names and a caller
that is one or none, and anything outside those bounds is a protocol
error on the manager, so a compromised portal's text never reaches the
screen. Its rows are the compositor's own handler set, `pdf` and
`firefox` in that order, as named by the request, that have a launcher
table row and that root's installed set says are installed (request
`23`), each by its launcher label; the caller is shown by its launcher
label, or `A PROGRAM` for none or one the table does not name. The
request waits up to three seconds for root's set when it is not yet
known. The card proves no caller to the person, and its pick is not
elevation: it chooses which declared application starts, as a press on
the launcher card does.

A row is picked by its number key or a left press on it; Escape, the
Cancel row or a press off the card cancels. No row is selected when it
maps, Enter picks nothing, and the card takes no input until half a
second has passed with none, each key or button press before then
starting the half second again, so a person typing into another window
as it maps picks nothing. Every key press a client would have received
and every button press while it is up is the card's, ignored ones
included: no client receives one, and a release reaches a client only
for a press it was given before the card rose. The compositor's chords
stay its own behind the card, `Super+l` and the attention chord among
them; a digit under Super picks nothing. The card is modal as the
screenshot card is, and the one overlay that never rises over another:
it is refused while the launcher, the sheet, the screenshot card, the
attention screen or the lock surface is up, and any of them opening
takes it down, which the bar's next one-second tick answers as
cancelled. The control report's `open-with` line says whether the card is
up, its rows and whether the half second has passed ("The report"), so
an oracle presses only when a key would pick.

A pick takes the card down and sends `0d` for the handler, whether or
not a window claiming its app id is mapped, since any client may claim
one; the bar shows the launch as it shows a card's, and a pick of a
handler the card's own launch is already starting joins that start. The
portal is answered on the request's choice object: `chosen(name)` once
root accepts the start or joins one in flight (`84`, `ff 01`), read
only from an answer root gave for that handler, `refused` when root
refuses it, the worker cannot take it, or no answer comes in 15
seconds, and `cancelled` for a cancel, a card taken down by another
overlay, or one left up for 60 seconds. The worker keeps only root's last
answer, read on the one-second tick, so another application's start
answered in the same second as the handler's ends the request `refused`
at 15 seconds though the handler starts: it fails closed, never a
`chosen` that root did not give. A request is `refused` at once
while another lives, within the gap after the last such card, behind another
overlay or a private screen, without the paired authority, or when it
names no handler; one whose rows come to none is refused once root's
installed set says so, within three seconds. A second request on a
portal connection whose first is unanswered is refused on its own
object. The compositor keeps its own gap between cards, whatever the
portal does: two seconds after a pick, doubling with each card in a row
closed without one, withdrawn ones included, to at most 60. Destroying
the choice object withdraws its request, as the portal's connection
ending does: a card still up comes down unanswered, and a start already
sent goes on. An answer is sent only to the choice object it is for,
once.

### Opening a session from a link

A link `td-mux://HOST/SESSION` opens a terminal at that session on another
machine, and `td-mux://HOST` one that is logged in there
(`td-mux/DESIGN.md`, "A link to a session"). Any program, and so any page, can
hold such a link, so none opens without the person: the portal asks with
`td_portal_manager_v1.open_session(new_id choice, link, caller)`, and the
compositor puts the question on the card of "Open with". Whatever this section
does not say is as it is there: what the card may rise over, the half second
without input, whose input answers, its 60 seconds, the choice object and its
withdrawal.

The card names the session, the machine and the caller. `1` or a press on its
one row opens the session, and that row also says that any other terminal in
it leaves it. Escape, the Cancel row or a press off the card cancels, and Enter
does nothing. The link is held to the grammar of `td-mux-core/src/link.rs`,
which the compositor compiles by path; any other text is a protocol error on
the manager, so what the card shows is letters, digits, dots, dashes and
underscores. Both names are shown whole: the card is as wide as the longest
host, and on an output too small for all of it, under 624 by 220 pixels, the
request is `refused`; so is one whose card is up when a desktop viewer makes
the output smaller than that. The card does not say whether the person's ssh
configuration has the machine, which the compositor does not read.

A yes sends `36` and the link (td-authd/DESIGN.md) and answers `chosen` with
the word `session` once that is queued for root, `refused` if it cannot be.
How the connection goes is told in its terminal and to nobody else, so the
caller does not learn whether the person has such a machine. No answer is
remembered: every link asks again.

One card is up at a time, of either kind. The growing gap after a card closed
without a yes is kept for each kind apart, so a page whose links are
cancelled again and again delays only links and not "Open with".

### Chrome text

The chrome's text (title bands, the status bar, the launcher and the key
sheet) is one row of Unifont's 8x16 cells, drawn by `text.rs`. At startup
the compositor reads td-ui's pinned outline face (td-ui/DESIGN.md, "Outline
faces and the glyph atlas") and fits it to that cell with `Face::fit`, so
the face moves no layout, hit test or band height. A character the face
lacks draws as its Unifont cell. Edge pixels blend from the ground the
caller filled toward the ink, as td-ui's raster blends, never from a read of
the frame. Characters are not case-folded: a title shows as its client
wrote it.

The compositor mounts the shared keyboard profile from `td-keyboard/keymap.rs`,
the process status reader from td-ui, the report predicate from td-vt and
the filter, wire codec and bitmap font from td-widgets. It also mounts
td-font's `sfnt` and `style`, td-coverage's
`coverage`, `atlas`, `face` and `std_math` (as `math`), td-ui's
`face_file` and td-widgets' `font_search` by path. The target recipe stages
them flat like any module. They use only `std`, td-alloc, `core` and td-std's `vec`,
`collections`, `string` and `sync`, carry no `unsafe` and name only each other,
this crate's `allocation` (its mount of td-alloc) and `math`. The bitmap
and outline faces use td-font's `style::stand_in` for a missing symbol.
A change to these modules selects the compositor's checks. The recipe's session-tests build also compiles
text.rs's tests, so it stages td-font's test font encoder,
`tests/fonts/mod.rs`, at `tests/fonts.rs`.

td-recipe-eval mounts the same modules, with td-widgets' `font` and
`font_data`, so `native-boot-live` draws the status bar's expected clock as
`text.rs` draws it, from the image's own face, and matches the installed
session's display pixel for pixel. Its tests pin the cell, text row,
colours, glyph path and blend against `bar.rs` and `text.rs`, and the
evaluator's build fingerprints every mounted file.

Under terminal authority only the image's immutable
`/etc/fonts/jetbrains-mono-nerd` is read, so no file a user can write
reaches the parser in the process that owns the trusted path. A direct
compositor searches the host's font places as td-ui's programs do.
`TD_UI_FACE=bitmap` keeps Unifont and reads nothing; a missing or refused
face says so once on standard error and the chrome draws Unifont. The face
reaches a scene only through `Runtime::set_text` at startup, so the headless
personality, in-process scenes and this crate's pixel oracles draw Unifont.

A character is covered into the atlas on its first use. A title is client
text, so a client cycling its title through more scalars than the atlas holds
makes later paints cover the visible cells again. That work is bounded by the
cells visible in a frame, and the face covered is the pinned one, never a
client's.

The trusted attention display and the demo client keep their compiled-in
glyphs: the attention notice and the demo's state lines draw the 5x7 table
in `ui.rs`, and the attention request's raster draws Unifont. Nothing the
compositor reads at runtime is drawn on the trusted path.

## 3. Wayland surface

The server accepts local Unix-stream clients at
`/run/td-compositor/1000/wayland-0` and the trusted portal at
`/run/td-compositor/1000/td-portal-wayland-0`. Both socket endpoints are
resolved once, use the stock session admission policy below the compositor
runtime, and bind before the ordinary readiness marker is emitted.
Distinctness is checked over every endpoint the compositor takes, not just
these two: the pair above, application readiness, and the control socket of
section 15 are compared each against each, so no two of the four may name one
path. It is one walk rather than a comparison per pair because four endpoints
are six pairs, and the pair nobody remembers to add is two services sharing a
socket. The private endpoint is bound first, then the public endpoint and
private accept loop become live before that marker. Public clients have 30
slots and private portal clients have two reserved slots, retaining the
previous 32-client total while preventing public load from starving the
portal. `td-jail` exposes only the first socket to applications. After
authentication, private sockets have 30-second read and write inactivity
timeouts, so idle or backpressured peers release the two reserved slots. An
active unconfined uid-1000 peer can keep a slot live; the private path and
application jail remain the isolation boundary.

Every listener of the compositor, these two, the protected one, control,
readiness, application exit, remote desktop and the agent's picture,
accepts through
`socket::serve_connections`. A failed accept or a connection the system has
no thread for is logged at most once a minute, and the listener waits 100 ms
and goes on, without a limit: a full descriptor table or a kernel short of
memory passes, and a listener that ended would cost the session its windows
or leave its socket dead until the next start.

The first protocol surface is:

- wl_display and wl_registry
- wl_compositor, wl_surface, and wl_region
- wl_subcompositor and wl_subsurface
- wl_shm, wl_shm_pool, and wl_buffer
- wl_output
- wl_seat, wl_keyboard, and wl_pointer
- wl_data_device_manager, wl_data_device, wl_data_source, and wl_data_offer
- zxdg_exporter_v2, zxdg_exported_v2, zxdg_importer_v2, and zxdg_imported_v2
- xdg_wm_base, xdg_surface, xdg_toplevel, xdg_positioner, and xdg_popup
- zxdg_decoration_manager_v1 and zxdg_toplevel_decoration_v1
- zwp_linux_dmabuf_v1, zwp_linux_buffer_params_v1 and
  zwp_linux_dmabuf_feedback_v1, while the compositor names a render node
- wl_callback completion and wl_buffer release

Those ten globals are what the public registry always advertises, and
the set is a TEST rather than a sentence here: the name, order, and version of
each are pinned by
`the_registry_advertises_exactly_the_globals_td_serves`.
A document cannot notice when the code moves under it, and this list has been
read as a state claim by work outside this crate. One more is conditional:
`zwp_linux_dmabuf_v1` v4 follows them, and binds, only while the compositor
names a render node ("A dmabuf is imported", below): the driven card's,
or vgem's in a test boot. With none — a card with no render node such as
simpledrm, fbdev with no card, the headless compositor — it is neither
advertised nor bindable and clients use `wl_shm`.
`dmabuf_is_advertised_only_with_a_render_node` pins both halves.

Installed public connections with desktop questions enabled also
advertise td_visible_text_v1 v1. Protected connections never advertise
or bind it. Request 0 takes the client's xdg
wl_surface and a UTF-8 string of up to 4096 bytes. Only the latest
description on the connection waits for that surface's next commit.
It travels with the attached buffer through coalescing. A new tile
buffer without a description clears the old one. The compositor holds
the text alongside the surface while it lives, including outside a
question session. Only Enter takes window context for td-agent, in
the same scene as the screenshot. It lists visible tiles, focused
first, including geometry, application ID and title. Only uncropped,
unclipped single-layer SHM tiles contribute extra text. A dmabuf can
still show an earlier frame while its copy is pending. A visible popup
suppresses all detailed text. All client-supplied fields are untrusted.
No client can query another
client's description.

The private listener serves the ten globals and conditional dmabuf,
followed by the private-only
`td_portal_manager_v1` v3, which binds at that version only: the portal ships
with the compositor. Before a private connection consumes either of its
reserved slots, the accept loop reads one exact 12-byte `SO_PEERCRED` result
and accepts only uid 991, the portal's. The path remains the primary jail
boundary; this credential check is defence in depth against a peer outside
the portal's identity. Guessing the manager's global name on the public
connection is refused. Uid 991 is the portal's fixed service identity and is
cross-checked by the target td-vmm channel proof.

The manager carries dialog parent association and dismissal, and the
open-with request: `choose_handler(new_id choice, names, caller, file)`,
or for a session `open_session(new_id choice, link, caller)`,
makes a choice object whose events, `chosen(name)`, `cancelled` and
`refused`, answer it once and whose `destroy` withdraws it ("Open with" and
"Opening a session from a link"
above). `get_dialog(wl_surface, parent_handle, flags)` requires an existing
xdg-toplevel surface, a handle no longer than 128 bytes, and flags zero. A live
mapped xdg-foreign handle installs the same effective cross-client parent
relationship described below and answers `dialog_state(parented)`. An empty,
unknown, or unmapped handle clears the effective relationship and answers
`standalone`; a cycle is a typed protocol error. `dismiss_dialog(wl_surface)`
removes only a relationship still sourced from this manager and answers
`dismissed`, so it cannot erase a later local or ordinary xdg-foreign
replacement. Export destruction, including exporting-client departure,
removes manager relationships derived from that exact handle and queues
`standalone` for the exact live manager generation. Per-dialog revisions
suppress a queued revocation after a newer association or dismissal, and
manager destruction removes its relationships.
The client retains at most one revision per client-owned surface object and
retires it with that object, beneath the 16,384-object ceiling. Delivery is
bounded and performs no socket I/O under the Runtime lock. If unmapping drops
a portal relationship instead of reparenting it to a mapped ancestor, the
same revision receives `standalone`.

Association also admits the toplevel to a portal-owned scene layer, including
when the handle resolves standalone. A mapped dialog leaves the tiling tree
but keeps its parent's workspace, or its prior workspace when standalone. The
home transfer reads the parent's retained workspace even when that parent is
itself floating; it does not transiently insert the dialog into tiling or
disturb an unrelated fullscreen leaf, focus, or lone-window presentation. The
newest mapped dialog on the active workspace is centred below the bar in a
fixed three-quarter-width by three-quarter-usable-height frame, has no tiling
buttons, and is the sole activated dialog. Older mapped dialogs remain
configured but hidden and reveal newest-first. Application toplevels and their
popups render below the dialog; only its own popup tree renders above it. That
dialog or its grabbing popup owns keyboard focus. Pointer hit testing reaches
only that tree and withdraws hover outside it. An application implicit grab
that predates the dialog retains its already-owed motion and releases, while
new presses and wheel gestures are filtered. Dismissal, manager destruction,
surface destruction, and client departure clear the manager's modal ownership
and return a live toplevel to the tiling tree without erasing a later local or
ordinary xdg-foreign parent. Screenshots, notifications, and inhibitors remain
outside this manager version.

An application-compatibility measurement on 2026-08-25 fixes the priority
of the next globals without changing that current-state list. GTK 4.22.1's
`gtk4-demo`, run against Weston through a registry-listener filter, completed
its XDG configure and attached a shm buffer with `wl_subcompositor` hidden. It
refused the display before creating a surface when
`wl_data_device_manager` alone was hidden. The data-device manager was
therefore a first-window blocker for that GTK, while the subcompositor was a
usability requirement rather than a first-toplevel requirement. Both are in
td's ten-global registry. The stronger current claim is the system-image
Firefox proof recorded in `APPLICATIONS.md`; this measurement remains the
compatibility evidence that set their order.

The same measurement closes the no-GPU presentation question. GTK 4.22.1's
forced Cairo configuration attached shm with and without the subcompositor.
More importantly, a Wayland-EGL smoke client compiled by exact Freedesktop SDK
25.08 and executed against the exact pinned Freedesktop Platform 25.08
reported llvmpipe and created, attached, and committed a `wl_shm` buffer when
the reference compositor advertised neither dmabuf nor `wl_drm`. Exact pinned
Firefox 154.0 also acknowledged its XDG configure and attached two shm buffers
on that no-dmabuf display. These are development-host compatibility results,
not tests of td's wire implementation; `applications/wayland-gap.md`
records the exact commits, limitations, and runtime-major repeat rule.

**Decorations are the compositor's.** td answers every
`zxdg_toplevel_decoration_v1` with `server_side` and never `client_side`: a
tile already carries a title band this compositor draws, so a client drawing
its own would be a second title inside the geometry the layout gave it, and the
band a drag reaches for would not be the one the operator sees. `set_mode` is a
PREFERENCE the protocol allows the compositor to disagree with, so it is read —
a value outside the enum is refused rather than rounded to the answer td was
going to give anyway — and then answered the same way `unset_mode` is. Every
ask is answered, including one for the mode already in force: `configure` is
the only way a client learns the mode, so silence on a repeat request is a
client waiting on an event that never comes.

Advertising this is what makes a cooperating toolkit stop drawing its own
titlebar, which is most of the `set_window_geometry` problem: a client with no
CSD has no shadow margins for td to tile as dead borders. What a client that
draws them anyway gets is the geometry clauses below.

**One divergence, and it is deliberate.** The protocol's `destroy` means "switch
back to a mode without any server-side decorations at the next commit", and td
does not: the title band is drawn for every tile whether or not a decoration
object exists. The band is LAYOUT rather than decoration — it sits outside the
client's geometry, the client is placed under it, and it is the handle a drag
takes hold of — so there is nothing for td to withdraw, and withdrawing it would
leave a tile that cannot be dragged and a gap where its neighbours expect a
band. A client that destroys the object and resumes drawing its own titlebar
therefore gets the double title this interface exists to prevent, and td cannot
stop it. Closing that properly means making the band optional per window, which
is a layout question and not this one. In practice a toolkit creates the
decoration with the window and destroys it with the window, so the path is
reachable rather than ordinary.

Two things follow from the mode being carried by a configure. `set_mode` and
`unset_mode` are answered with the decoration event AND an `xdg_surface`
configure, because the client applies the mode on that configure and
acknowledges ITS serial — the decoration event alone leaves a mapped window
waiting and still drawing its own titlebar. The layout has not moved, so that
configure is asked for rather than arising: the tracker's deduplication, which
is what keeps a still window still, is exactly what would swallow it. CREATION
is answered the same way, and by the same code. It is tempting to argue it need
not be — the mapping commit's initial configure would follow it — but that is
an argument about the ordinary sequence rather than about every legal one: a
client may commit empty, acknowledge that configure, and only then ask for a
decoration, which `unconfigured_buffer` permits because it has attached no
buffer. Its first frame would be drawn against a mode it never received an
ack-able serial for.

The interface's three errors are all client mistakes and each is raised with
its own code rather than as a disconnect carrying nothing: a second decoration
for one toplevel is `already_constructed`, a toplevel destroyed while its
decoration still lives is `orphaned`, and asking for a decoration for a window
that already has pixels is `unconfigured_buffer`. That last is checked in both
senses the protocol means it — a buffer ATTACHED and not yet committed, which
is still the server's pending state, and one COMMITTED, which has left it and
is the scene's — because the ordinary way to reach it is a client that mapped
its window and asked afterwards. The refusals are raised BEFORE the decoration
is created, so a client that got it wrong is not left holding an id the
compositor never made; `orphaned` likewise leaves the toplevel standing, since
it is the object the diagnostic names.

Each error names the DECORATION object, which is not the object whose request
raised it in any of the three cases — two come from the manager and one from the
toplevel's destroy. Wayland scopes an error code to the interface of the object
it is reported against, so the alternative is not merely untidy: the manager
defines no errors at all, and `orphaned` is 2, which on an `xdg_toplevel` is
`invalid_size`. A client would be told its window was the wrong size. The
decoration is a safe object to name even where td refused to create one, because
the client allocated that id and holds a proxy of the right interface for it.

The protocol's other half of `unconfigured_buffer` — "any attempt to attach a
buffer before the first configure" — has no check behind it, and that is worth
stating as the limit it is rather than as a guarantee. Answering inside
`get_toplevel_decoration` means td never leaves a window in which a client that
is READING could see no configure yet; it does not stop one that pipelines the
request and an `attach` into a single write, having read neither. No reference
compositor catches that either, and the cost of not catching it is a frame
drawn against a mode the client had not yet been told.

**A window geometry is what td tiles, not the buffer.**
`xdg_surface.set_window_geometry` names the part of a surface that is the window
a person sees; the rest is the invisible margin a client-side-decorated toolkit
draws its shadow into. td used to parse that rectangle and discard it, which
tiled the margin as a dead border and put every click that far off its target.
It is now the CROP: a tile shows the geometry's own rectangle, starting at the
geometry's origin, and a pointer over that tile arrives in the client's own
coordinates with the origin added back. The protocol says a compositor may clip
rendering to the geometry, and a tiling one must — a margin drawn outside the
tile would be over a neighbour's window. Nothing about the LAYOUT changes: a
tile's size is the layout's, the configure td sends already means the geometry
size, and a buffer larger than that is exactly the case this reads.

ONE rectangle answers both questions, and deliberately: the crop the renderer
takes as a source offset is the crop the hit test adds to a pointer, from one
function over one clipping arithmetic. Two of them a pixel apart is a click
landing beside what it was aimed at with the ink saying otherwise, which stays
invisible until a client changes its margins.

It is double-buffered state, as the protocol requires — the request records a
rectangle and the wl_surface's own commit applies it, since a geometry applied
on arrival would crop a window to bounds measured for a buffer not yet
attached. Everything a commit carries is then applied TOGETHER, under one lock
and settling once: a commit is atomic in the protocol, and the pixels, the
input region and the crop answer the same question between them — which pixels
of this surface the pointer is over. In halves, the input thread could take the
lock in the middle and route a click through the new buffer under the previous
crop, and the frame painted in that window would show it that way too. The one
shape applied on its own is a commit that takes the buffer AWAY, where it can
be: a surface with no pixels is drawn nowhere and aimed at by nothing, so the
unmap and the crop cannot be told apart from outside. What each half owes
differs and is kept: pixels and a crop change what is DRAWN, an input region
only where the pointer lands, and a crop on a surface with no pixels changes
neither — which is the ordinary opening sequence, a geometry set on the empty
commit before the first frame.

A geometry before the role object is REFUSED, with `not_constructed`: the
protocol says a role must be assigned before any other request is made to the
xdg_surface, so a rectangle arriving earlier is a client mistake rather than
state to hold for a role nobody has asked for. The role is checked before the
arguments are judged, since a client that has not asked for a window yet is
better told that than told about its arguments.

Its lifetime is the xdg_surface OBJECT's: a toplevel
destroyed and re-created on the same xdg_surface keeps it, which is a client
reusing the window it already measured, and destroying the xdg_surface gives
the whole surface back. An unmap keeps it too, for the title's reason — a
client re-mapping does not re-send a geometry it sent once at startup.

The rectangle is resolved against the pixels a client committed rather than
trusted, because it may name coordinates outside the surface and the protocol
allows that. The effective crop is therefore the intersection. Three
divergences follow, recorded here rather than found in a diff later. The
intersection is taken where it is USED rather than frozen by
the commit that applied it, where the protocol says the effective geometry is
not recalculated until the next `set_window_geometry`: a geometry outlives the
buffer it was measured against, so a later, smaller buffer would otherwise
leave a crop reaching outside the pixels that exist. And a geometry naming NO
part of the surface leaves the whole surface standing rather than cropping to
nothing — the protocol makes an effective geometry with a non-positive side an
`invalid_size` error, but that same shrinking buffer reaches the case with no
client mistake at all, and a window cropped to nothing is a black tile with
nothing on screen saying why.

The third divergence is now reachable through `wl_subcompositor`: td clamps
and defaults that crop against the root surface, not the bounding rectangle of
the root plus its mapped subsurfaces. Subsurface pixels are still drawn at
their signed surface-local positions and are not clipped to each intermediate
parent. The whole compound is clipped to the compositor-owned client rectangle
of its tiled or popup root, for paint and input alike, so a signed child cannot
cover a title band or another tile. An unset or oversized xdg window geometry
does not grow to include children beyond that rectangle. GTK's ordinary
toplevel path supplies an explicit root-surface geometry; closing the general
case requires a signed compound-bounds calculation shared by tiling,
popup-parent coordinates, and the crop rather than another special case in the
renderer.

What IS refused is the request: a width or height that is not positive raises
`invalid_size`, the code the protocol names for it, in place of the generic
`implementation` every other refusal on this interface carries. Nothing is
recorded before the refusal, so a client is never left holding a geometry the
compositor also thinks is pending.

**Subsurfaces form one compound window.** `wl_subcompositor` version 1 turns a
roleless surface, or one whose earlier subsurface object was destroyed, into a
child of another surface. The role KIND remains permanent: destroying the
`wl_subsurface` immediately unmaps it and forgets its position and z-order,
but only a new `wl_subsurface` may make that wl_surface play a role again. A
commit while the role object is absent remains legal and replaces the current
buffer and input state without mapping it. That copied current buffer keeps
its room in the picture budget ("Picture budgets"). A new `wl_subsurface`
moves, rather than copies, it back into the active scene, where it remains
invisible until the new association is applied by its parent's commit. A
destroyed child wl_surface leaves its role object inert; a destroyed parent
unmaps every direct child and breaks the parent edge before that object id can
be reused.

Association, signed position, and the bottom-to-top stack are pending state of
the PARENT. A new child is pending above the parent and every sibling;
`set_position` replaces its pending coordinates, and `place_above` or
`place_below` edits the pending stack in request order after proving the named
surface is that parent or a sibling. One parent commit copies all three into
the scene. A NULL buffer hides the child's branch recursively without losing
that active edge. Children are not clipped to each intermediate parent's
bounds, but the entire compound is clipped to its root's compositor-owned
client rectangle. The clip adjusts both destination and source coordinates,
so paint and surface-local pointer coordinates agree at negative edges and no
child can paint or receive input over compositor chrome or another tile.

A child starts synchronized. Its buffer, input region, and frame callbacks are
cached until one of the ends below arrives, most often its parent's state
applying; a synchronized ancestor makes every descendant effectively
synchronized, even after a descendant asks for desynchronized mode. `set_sync`
and `set_desync` themselves take effect immediately, and leaving the last
effective synchronized mode applies any cache at once. A second child commit
that CARRIES a buffer replaces the cached one and releases it, a null attach
included, since that carries a detach; a commit carrying no buffer leaves the
cache where it is, and its frame callbacks are appended to the cache rather
than replacing it. This paragraph is the ONE place the ends of a cached hold
are enumerated — a parent commit, a replacing child commit, `set_desync`, or
teardown; `give_back_buffer` points here rather than restating them, because
restating them is how the list went stale twice. Application walks through
clean intermediate children, because a grandchild's cache and pending
placement still belong to the root commit; state authored after a child's own
cached commit remains the child's next uncommitted state. The applying parent
and every synchronized descendant mutate under one runtime lock and incur one
paint/focus/layout settlement, so neither input nor the framebuffer can
observe a half-applied compound frame. Buffer releases, configures, and popup
dismissals generated along that path are queued until after the runtime lock
is released, and frame callbacks are answered after it too (paced, below); a
client that stops reading therefore cannot freeze the compositor through this
atomicity boundary. Parent
destruction uses the same transaction for every direct child and the root.
Every teardown releases a cached buffer and retires cached frame callback ids;
an orphan becomes desynchronized and inert rather than retaining callbacks for
a parent boundary that can no longer arrive.

Rendering and hit testing walk the same bounded 32-level tree and the same
active stack. Children below the parent draw first, children above it draw
last, nested children keep that order recursively, and the topmost accepting
input region receives pointer coordinates in its own surface-local space. The
layout, title band, focus, popup ancestry, and window-management identity stay
with the compound root. The picture budgets and the object ceiling cover
mapped and hidden children. Each synchronized surface retains at most one
pending buffer and input-region state; no more than 128 synchronized surfaces
may hold an unapplied commit, and no more than 256 frame callbacks may be
pending across live, cached, and held-for-their-paint state. Cached input-region snapshots
participate in the same aggregate operation quota as live and pending surface
regions.

**The core data device is the one-seat clipboard.**
`wl_data_device_manager` version 3 is advertised and versions 1 through 3 may
bind it. Each manager creates version-matched sources and devices for
`td-seat0`. A source advertises at most 64 distinct MIME strings, no one string
is longer than 256 bytes, and all live source strings of one client retain at
most 16 KiB. The compositor checks offers against those limits using
borrowed text. A fresh source owns its list exclusively. Only a new type
needs a string and possibly more list space. If either reservation fails,
the list stays intact and the compositor sends a stack-built
`wl_display.error` with `no_memory` under the write deadline, then closes
that client.

A source becomes used when passed to `set_selection` or
`start_drag`, and cannot then serve the other request; setting drag actions
twice, using unknown action bits, turning a drag-marked source into a
selection, passing a used source to `start_drag`, and passing a drag-used
source to `set_selection` raise the interface errors the core protocol assigns
them. Core assigns no used-state error to `offer`, so a
bounded late offer is accepted and ignored rather than retained where no
already-announced target could learn it.

A source already passed to `set_selection` may be passed to it again, and the
repeat changes nothing. Core says reuse MAY raise `used_source`, and GTK 3, as
Firefox's Flathub runtime ships it, offers `SAVE_TARGETS` on the source it has
just set and sets it again with the same serial; refusing that disconnected
Firefox at every copy. The source is then either still the selection, its
late offer ignored as above, or it was sent `cancelled` when it was replaced,
cleared or refused as a background request (another client's or the
compositor's replacement queues that event on the source client's bounded seat
queue), so the repeat
neither reinstates it nor sends anything.

The runtime holds one selection for the logical seat. Only the Wayland client that
currently owns keyboard focus may replace or clear it through the public
data-device interface. The explicit VM bridge authority below and Print's
copy ("Screenshots") are separate: each makes the compositor itself the
source. The request's serial is
read but is not checked against an input-event ledger, because td does not keep
one; current keyboard ownership is the narrower authority it can enforce. A
background request is ignored after consuming the source, as a compositor may
ignore a stale serial, so the same source cannot be retried through another
request. Its source receives `cancelled`, making that refusal observable.
Replacing or explicitly clearing a selection sends `cancelled` to the old live
source. Destroying that source, or losing its client, clears the selection
without sending an event to an object that has gone.

Selection visibility follows CLIENT keyboard focus rather than surface focus.
Before a different client receives `wl_keyboard.enter`, every data device it
owns receives a fresh `wl_data_offer`, all MIME events, and then
`selection`; an empty clipboard is an explicit NULL selection. Leaving that
client invalidates its offers. Moving focus between two surfaces of the same
client sends the ordinary keyboard leave/enter pair but neither invalidates nor
re-advertises the selection. Registration and focus delivery share a monotonic
revision, so a data device created across a queued focus change receives the
initial snapshot or the queued update exactly once.

A focused client's `set_selection` publishes the cancellation of its replaced
local source and the new selection directly on that client's dispatch path.
Those events therefore precede replies to later requests already buffered on
the same connection, including `wl_display.sync`. A replaced source owned by a
different client still receives its cancellation through that source client's
bounded seat queue.

Data offers use Wayland's server-created id range, never the client's range.
One client may retain at most 64 of them; a 65th selection update disconnects
that client before partially advancing any device. A new selection or focus
loss makes the preceding offer stale, but the object remains until its client
destroys it. Server-created ids are never acknowledged with
`wl_display.delete_id`, which is only for client-created ids. Selection offers
accept `accept` as feedback, transfer only a MIME type they advertised, and
reject the DnD-only `finish` and `set_actions` requests with the data-offer
errors defined for those cases. Within those bounds the data device is
MIME-neutral: it offers every type a source advertised, in its order, filters
and interprets none, and never reads the transferred bytes, so a picture
crosses as text does.

`wl_data_offer.receive` adopts exactly one descriptor as the endpoint the
source writes, preserving its original open-file description, offset and
status flags. It rechecks both the current source identity and destination
keyboard focus under the runtime lock, closing the interval before a queued
focus event reaches the destination's seat worker. A transfer that loses that
race, or reaches a full or stopped source queue, is closed so the destination
observes EOF rather than a protocol error. The endpoint otherwise travels on
that source client's seat queue, which refuses a transfer once 64 deliveries
wait, and is sent with one
`wl_data_source.send`; teardown and stale object-id generation checks also
close it. Selection, cancellation and focus-loss queue overflow is isolated to
the stalled clipboard client and never fails the shared input reader or a
different client's copy request. Source generations prevent a destroyed and
reused client id from receiving an old send or cancellation.

Seat-thread selection delivery takes a client-local delivery gate before the
data-object lock and retains both across only that client's outbound write, so
release/destroy cannot cross an object's introducing event. Registration waits
for that gate BEFORE taking the runtime lock, then takes runtime and data-object
state together to close the focus race. A stalled clipboard client can
therefore block its own second registration but cannot make a global runtime
lock wait behind its socket. No data event holds a runtime or input lock.

Drag-and-drop remains deferred. `start_drag` validates that its origin is a
surface, its optional icon is roleless, and its optional source has not been
used. A version-3 source must first set its actions; it is then consumed and
immediately receives the general version-3 `cancelled` event. Versions 1 and 2
are consumed quietly because their `cancelled` event is restricted to source
replacement. A NULL-source internal drag is accepted as a no-op. No icon role,
pointer grab, enter/motion/drop event, or transfer is created because no drag
begins. Ignoring the NULL-source operation and consuming an older source
without performing a drag are explicit selection-only divergences. The request
serial and implicit grab are not validated on this deferred path. Primary
selection is likewise a separate protocol and remains unadvertised.

**xdg-foreign resolves a bounded cross-client toplevel relationship.** td
advertises `zxdg_exporter_v2` and `zxdg_importer_v2` at interface version 1.
At each `export_toplevel` or `set_parent_of` request the named surface must
have a currently constructed `xdg_toplevel` object; either manager/object
raises its `invalid_surface` error for anything else. The exported reference
then follows the `wl_surface` and exported object's lifetime, including across
an unmap or role-object reconstruction. Exporting reads 128 bits from
`/dev/urandom` and publishes the 32-character hexadecimal value as the handle.
Failure to obtain randomness refuses that export rather than issuing a
predictable bearer capability.

The runtime registry maps that opaque handle to the exporting `SurfaceKey`.
The handle is a capability and NOT a client identity: the compositor resolves
the relationship, while the portal must decide which requesting sandbox may
present a handle. One surface may have multiple exports and one export may
have multiple imports. `xdg_toplevel.set_parent` and
`zxdg_imported_v2.set_parent_of` write one effective parent map, so whichever
request arrives later replaces the earlier local or foreign relationship.
Self-parenting and descendant cycles raise the requesting interface's
parent/surface error. An inert imported object ignores later requests,
including an invalid child id, after its `destroyed` event.

td remains a tiling compositor: a mapped auxiliary toplevel is placed directly
after its mapped parent in the same layout run and is moved onto the parent's
workspace if necessary. In a split presentation this is the positioning
policy and the tiles do not overlap. In a stacked or tabbed presentation the
highest mapped child retains focus, which keeps it above its ancestors;
raising the child therefore raises the family rather than obscuring its
parent. Mapping or reparenting a child exits the workspace's fullscreen state,
as ordinary toplevel mapping already does, so the focused child cannot remain
hidden behind a fullscreen parent. A later layout operation may rearrange the
family within that workspace, but it may not strand its two sides on different
workspaces. A floating portal parent supplies its retained workspace even
though it is absent from the tiling root, so an ordinary child maps or moves
onto that workspace rather than falling back to whichever workspace is active.
Repair walks the cycle-free relationship forest ancestor first so a
multi-generation chain follows its ancestor independently of object-id order
with each relationship visited once. This relationship does not turn the
child into an `xdg_popup` or itself impose modal input. The private portal
manager's separate ownership record is what promotes one of its related or
standalone toplevels into the modal dialog layer described above.

The xdg-shell unmap rules are shared too. Naming an unmapped parent is the same
as naming NULL. When a toplevel unmaps, its own parent is discarded and each
child inherits that parent, or becomes parentless if there was none. Remapping
does not restore either edge. Destroying and reconstructing the role object
therefore preserves an export but not the old stacking attributes.

An unknown handle, or an input longer than 128 bytes, creates the requested
`zxdg_imported_v2` and immediately sends its `destroyed` event without
retaining the string. A live import is generation-tagged. Destroying the
import removes only its relationships; destroying its exported object, its
wl_surface, or its client removes the export, every relationship derived from
it, and sends `destroyed` to every live import. The generation is checked on
the importing client's delivery thread, so a queued revocation cannot reach a
destroyed and reused object id.

Foreign object and relationship counts need no independent unbounded
allocator: every export and import consumes one of the client's 16,384 objects,
there are at most 256 clients, generated handles have fixed size, and rejected
handles are not retained. One revocation batches all invalidated generations
per importing client into one item on its bounded seat queue and
removes all affected relationships in one bounded map pass. Thus the number of
imports behind one export neither creates one queue entry apiece nor repeatedly
rescans the relationship map. A full queue drops its sender and eventually
disconnects only that stalled importer; revoking an export performs no peer
socket write and holds no client-local registration lock, so it cannot park an
exporter or the global runtime behind another client's socket. The importing
delivery thread holds its local generation map across the batch of `destroyed`
events, ordered the same way as `delete_id`; local destroy takes that map before
Runtime, so the ordering does not create a Runtime-to-stalled-I/O cycle.

**An attach's offset is the cursor's to move.** `wl_surface.attach` carries an
x and a y placing the new buffer's corner relative to the one it replaces. At
the wl_surface version td advertises they ARE the surface offset —
`wl_surface.offset` replaces them only from version 5 — so a client with
contents to move has no other way to say so. td used to parse both and drop
them.

They now reach the CURSOR, the one role where the protocol makes them a visible
move: `wl_pointer.set_cursor` says a hotspot is DECREMENTED by an offset
applied to the pointer surface. A cursor has no anchor but its hotspot — td
draws the image at `pointer - hotspot` — so decrementing is what slides the
image the way the offset points, and the pointer, which has not moved, ends up
that much NEARER the image's own top-left corner. A TILE ignores the offset,
which is the
answer rather than an omission — the layout fixes where a window is and the
geometry above names which part of its buffer fills that place, so shifting the
contents on top would move a window inside its own tile and leave a gap at the
edge it moved from.

The offset travels with the contents rather than in a call of its own, for the
reason the crop does: one commit is one paint. In halves, the frame between
them draws the new image under the old hotspot — a cursor that jumps and
settles, which is what double-buffering exists to prevent. A null attach
carries one like any other and it is kept: nothing is drawn while the surface
has no pixels, and the image that arrives next lands where the offset left the
hotspot.

What an offset cannot reach is a surface nobody is pointing with. A hotspot is
the POINTER's state rather than the surface's — it arrives with `set_cursor`,
which a client sends on every enter — so there is nothing to move until a
client names that surface, and the request naming it supplies one. That is the
limit rather than an approximation of it.

The hotspot is held WIDER than the `int` a client names one with, because it is
an ACCUMULATOR rather than a value any single request sets: `set_cursor` gives
it a starting point and every attach after that decrements it, so three
attaches a client can send in one breath take it outside the `int` range and
bring it back. Clamped at those ends the excursion loses a pixel on the way
home and the cursor returns beside where the client put it, with nothing on
screen saying why. At `i64` the arithmetic is exact over anything a client can
send in a session; the subtraction still saturates, because nothing may panic,
but that bound is billions of attaches away rather than three.

Only wl_shm ARGB8888 and XRGB8888 buffers are accepted. Pool, offset, size,
stride, and pixel-count arithmetic are checked before allocation or I/O. A
commit copies the declared pixels out of the pool with safe `FileExt`
positioned reads, so client mutation after commit cannot race the renderer.
The compositor never maps client memory. ARGB8888 follows Wayland's
premultiplied-alpha rule.

**A commit is a transaction.** The client's dispatch thread DECIDES a
`wl_surface.commit` and `commit.rs` APPLIES it. Deciding is every check
the commit can fail — the retired role, the configure gate — and whether td
will show the buffer at all: its dimensions, and a dmabuf's lease; together
with the client-side state the commit moves:
the configure tracker a null attach resets, the pending geometry it
spends, the popup configure it sends, the frame callbacks it reserves for
delete_id. What it does to the scene is recorded as `CommitStep`s, in
storage the client reuses from commit to commit: the committed surface's
steps, then each subsurface parent's configuration followed by the
synchronized children it applies, depth first, decided whole before any
of it applies. `commit::apply` takes the runtime and not the client. It
reads the buffer (`copy_buffer`, below), changes the scene, and hands back
what the client is owed as `CommitEffect`s, in the order the application
produced them: a buffer to give back, the menus a take-down cascaded over,
the surface's own popup dismissed, frame callbacks. On the dispatch thread
those are taken in the same call, so the
wire order is the application order:
`a_compound_commit_gives_back_and_answers_in_application_order` pins it
for a parent, child and grandchild. What can still fail while applying is
a read of the client's pool or an effect the client
cannot take (a send, a configure tracker at its ceiling), and each ends
the client.

**A commit can wait, and then the runtime applies it.** A decided
transaction goes to `Runtime::submit_commit`. A dmabuf step's fence is the
sync file `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` exports from the buffer when the
commit is decided — a synchronized child's when the child commits, so its
parent's commit, which applies the cache, waits on what the buffer carried
then. A role-less surface's commit waits too, though nothing shows it: a
new `wl_subsurface` shows what its commits applied (below).
A sync file already signalled when the commit is submitted holds nothing.

A client's transactions apply in commit order, one queue per client. One
whose dmabuf carries an unsignalled fence is held (`HeldCommit`), and
every later transaction of the same client waits behind it, on whatever
surface — so one slow fence delays the same client's other surfaces and
popups, never another client's. The first held is awaited and never
replaced. Every later one merges into the one queued behind it
(`commit::merge`), as Wayland's pending state merges, per surface: the
latest state wins — buffer, input region, geometry, placement, a parent's
child positions and stack — a buffer it replaces is given back unshown (a
leased dmabuf through its lease), a later buffer is read against the frame
before both (whole after a queued null attach), and frame callbacks
accumulate; a popup's dismissal stays in the queue to be told. Configure
acknowledgements, serials and the client-side state a commit moves were
taken when each commit was decided, in order. So a client holds at most
two transactions whatever it commits, each with at most one step per
surface and configuration per parent (beside popup dismissals): the queue
is bounded by the surfaces the client commits to while it waits, which
is at most two fence bounds, and no client is disconnected for
committing faster than its fences. The client's dispatch thread goes
back to reading; it is never the thread that applies a held commit,
because a client that sends nothing never reaches it.

A role-less surface's contents follow the order its commits apply in. The
runtime holds them, beside the scene and drawn by nothing
(`Runtime::set_roleless`): they change when a commit applies, whether or not
its client sends anything more, so no surface has two pictures, and what the
older one held goes back with that commit. A new
`wl_subsurface` moves what its applied commits left into the scene,
and marks the surface (`Runtime::give_subsurface_role`, cleared when the
surface is retired or destroyed): a role-less commit of it still waiting
in the client's queue was the client's latest contents for it, so when
its turn comes it applies to the subsurface — its buffer stored, or a
null attach detaching — rather than to a copy nobody would show, with
the input region the role-less commit carried. A later subsurface step
that merges into such a queued buffer keeps it: a state-only one
becomes that buffer read whole, and a later buffer is read whole, since
its damage was drawn against a buffer nobody read. Since the parent's
commit that maps the new association comes after it in the same queue,
the subsurface first appears with the client's latest role-less
contents, after their fence signalled. A role-less dmabuf whose fence
passes its bound leaves the previous copy, and counts in the client's
run of expiries like any other; neither its expiry nor its plain landing
on a subsurface ends a run, while the buffer a later subsurface step
merged into does, being a subsurface buffer then. The landing applies
the input region its role-less commit carried, so a region-only commit
made after it waits for the subsurface's next commit that carries a
buffer or a region. A surface that
becomes a cursor instead is retired, so a role-less commit still queued
applies as a stale step, its buffer given back and its charge cleared,
and the cursor shows the copy the applied commits left; the xdg role's
refusal of a surface with a committed buffer counts a role-less buffer
still queued.

The fence waiter (`fence.rs`) is one thread. It takes the poll set from
the runtime under its lock — every held commit's outstanding sync file,
and the earliest bound among them — polls them with no lock held beside a
wake pipe the runtime writes when it holds a commit, and delivers under
the lock (`Runtime::poll_fences`), as the page-flip reader delivers
completions. For each client the runtime applies the awaited commit once
it waits on nothing, inside one compound settle, then asks the same of
the one queued behind it. What a runtime-applied commit owes goes where
it can be delivered: buffers to give back and frame callbacks to the
client's configure worker (the lease release queue, and the paced
callbacks due with the paint that shows the commit), menus a take-down
cascaded over to the seat thread, recorded and told as a press's
dismissal is, and the dispatch thread's own state — those menus' charges
refunded — as mail it takes before its next
request (`Runtime::take_client_mail`). A headless observer's commit number
advances when a held commit applies, not when it is submitted. A held
step whose surface moved since it was decided applies as a stale one, and
a stale step's fence holds nothing.

**The fence bound is policy.** When a held commit's fences have not all
signalled within `FENCE_BOUND` (3 s) — counted again from each commit that
merges a fence into it — the commit applies anyway, without each buffer
whose fence is still out: that surface keeps what it showed, its state and
callbacks apply, the buffer goes back through its lease, and the next
buffer committed there is read whole, since its damage was drawn against
the frame that never applied. Nothing the dispatch thread decided is
rolled back — so the client's per-surface copy charge stays what the
dmabuf commit set it to while the surface keeps a previous copy, whose room
the scene's ledger still counts. The queued commit's
bound runs while it waits behind the awaited one. The client is counted;
`MAX_FENCE_EXPIRIES` (3) in a row — any dmabuf commit that applies on a
shown surface, at once or after waiting, ends the run —
and the runtime asks the client's configure worker to shut its socket, as
other budget violations end a client. A held commit that fails to apply (a
pool shrunk under its copy) ends the client the same way.
A departed client's held commits and mail go with its registration. Frame
callbacks inside held commits count against the client's 256 pending.

Each step names its surface by key AND generation. The runtime stamps a
generation from one counter when a `wl_surface` is created
(`Runtime::register_surface`) and stamps a new one
(`Runtime::retire_surface`) whenever the role that put the surface in the
scene goes, or td takes it down outside a commit: a destroyed
`wl_subsurface`, a child orphaned by its parent's destruction, a toplevel
or popup object destroyed, a menu taken down for a grab with nothing to
hang from or by the operator's press, and every menu a take-down cascades
over. A destroyed `wl_surface` drops its entry (`Runtime::forget_surface`),
and a client's registration drops the rest, so the table holds one entry
per live surface. A step whose surface moved since it was decided, or
whose client is gone, applies nothing to the scene and still gives its
buffer back and hands its frame callbacks on; a subsurface configuration
skips a parent that moved and leaves out of its positions and its stack
each child that did. What deciding did on the client's side stands for a
skipped step — its charge among it. While a transaction is decided and
applied under one hold of the runtime lock nothing can move between the
two, and the check is what keeps a transaction applied later honest.

A tile, popup or subsurface whose new buffer has the geometry and format
of the snapshot the scene already shows is read into that snapshot's
bytes in place (`Runtime::refill_surface`, `Surface::refill_target`), so
a client's steady stream of same-sized frames reuses one allocation; the
commit then carries `Contents::Refilled` instead of a new surface. The
read runs under the runtime lock, as every render does, so no paint sees
a read in progress. A read that fails part way (a client shrinking its
pool under the commit) leaves the snapshot torn between that client's
own old and new rows, its geometry intact, and fails the commit, which
ends the client; a paint before the client is removed may show the
tear. A first map, a new
size or format, a detached surface, a dismissed popup, the cursor and a
role-less or retired surface's contents take a fresh copy (`copy_new`).
The charge and the buffer's release are the same either way.

A refill reads only what the commit damaged. `wl_surface.damage` and,
from wl_surface version 4 (the version of the wl_compositor that made
the surface), `damage_buffer` add rectangles to the surface's pending
`DamageRegion`; with scale 1 and no transform the two coordinate
spaces coincide. A region keeps up to `MAX_DAMAGE_RECTS` (16)
rectangles, never one another holds, and collapses to their bounding
box past that, so it costs a fixed size whatever a client sends. A
synchronized subsurface's cached commit unions its damage with every
commit it replaced, since the snapshot still holds the frame before all
of them; a cached detach, or a cached buffer that named no damage,
makes the buffer finally applied read whole. At the commit the region
is clipped to the buffer. A commit that named no damage, or whose
rectangles add up to the buffer's area or more, is read whole, and
damage without a buffer is dropped with the commit. A fresh copy always
reads the whole buffer. `read_buffer` reads each rectangle with one
positioned read per row, or with one read when its rows are contiguous
both in the pool and in the snapshot (full width, with the stride a
row). A client that under-reports its damage leaves stale pixels in its
own window only, which is what the protocol permits a compositor to do.

What that copy becomes is a BUFFER rather than a pixel array. `buffer.rs`
holds a `SurfaceBuffer` with two variants: `ShmSnapshot` — the copied bytes,
their geometry, and the format the client declared — and `DmabufBuffer`, the
`Dmabuf { planes, fourcc, modifier, fences }` of
`applications/hardware-rendering.md`: a client's GPU buffer held by its plane
descriptors, never mapped. Its fence belongs to the commit that waits on it
rather than to the buffer, which a client may commit again. Only
`zwp_linux_buffer_params_v1`'s import constructs one ("A dmabuf is
imported", below).

`DmabufBuffer::new` checks what the accessors rely on, as `ShmSnapshot::new`
does, and refuses with a `Copy` `DmabufRefusal` that allocates nothing: a
non-zero size; the fourcc `XRGB8888` or `ARGB8888`, the two `pixel_is_opaque`
is total over; the `LINEAR` modifier, the one layout CPU composition can
read; exactly one plane, in the first of the protocol's four slots; and a
stride no narrower than a row, with every row inside the dmabuf's size as the
importer measured it. That roster widens only with a path that composites
more, because advertising a format and failing to composite it is never
acceptable.

What the enum buys, stated exactly, because the loose version of this claim
is worth more than it is true. Every accessor answers by an exhaustive match,
so adding a variant is a compile error inside `buffer.rs` at each accessor
that must answer for it. It does NOT make every consumer revisit its
assumptions: consumers see the answer, not the kind. The reach is therefore
"the answers must be written", not "the callers must agree" — with one
exception, the accounting at the end of this section, where a new kind owes
an answer to each CEILING as well. The error chain still STARTS inside
`buffer.rs`; what the accounting adds is that answering it there is not the
end, because the answer changes a type the ceilings construct.

A dmabuf answers in its own namespace. Its width and height are the image's;
its `format` is the fourcc, for diagnostics; `pixel_is_opaque` and `opacity`
read the fourcc, so `XRGB8888` is opaque and `ARGB8888` blends unless its
alpha is `u8::MAX`; its linear bytes are the last copy the copy helper made
of it, once one has landed (below), and it has nothing to refill, even for
a copy whose `wl_shm` number happens to equal the fourcc.

Three questions are asked of the buffer rather than computed from its
fields. Linear CPU bytes, which a dmabuf has only once a copy has landed,
return an `Option`, and four production readers ask. Three take the empty
path for a dmabuf whose first copy has not landed. `draw_surface` draws a
placeholder in the band colour (`TITLE_UNFOCUSED`) over the surface's
visible rectangle, never whatever the frame already held
(`applications/hardware-rendering.md`, "Unreadable clients"). The
application content scan says nothing AND drops any count it stored for
the buffer that was replaced, since a retained count would be read as
current; it is asked again of the snapshot when a copy lands, as a
copy's commit asks it. `drawn_cursor_image`
reports no cursor, because published evidence must describe what was
drawn; a dmabuf cursor is declined before that in any case. The fourth,
`surface_rgb_at`, is not reached for a buffer without bytes: its only
caller is the diagnostic sampling below the content scan's own check, so
a buffer that got that far is already known readable. Its own `?` is
defensive against a caller that does not exist yet.


Opacity is the second question. `pixel_is_opaque` answers per kind instead of
each caller comparing a raw format number against a `wl_shm` enumerant, which
a DRM fourcc would satisfy or fail by accident. `ShmSnapshot::new` and
`DmabufBuffer::new` each admit only the two formats that rule is total over
in their namespace, so the predicate never meets a value it cannot answer
for. `opacity` answers the same question once per buffer, every pixel
or those whose alpha is `u8::MAX`. The renderer copies opaque buffers
four pixels at a time without inspecting alpha. For alpha buffers it
tests each group independently, so a translucent pixel costs per-pixel
work only in its own group. A short final group uses the per-pixel
path. Each opaque pixel lands with its fourth byte cleared. A test
holds the two answers together, and randomized tests
hold the renderer's row paths byte-equal to the per-pixel ones over
crops, clips, strides and alphas. Because a tile layer drawn from an
`Opaque` buffer overwrites every byte it draws, the renderer skips
the background under up to sixteen such layers per paint. A render
must therefore be independent of what the frame held before, which
a test checks over two frames of noise. Cost is the third, and it
has a part of its own below.

`wl_surface.set_opaque_region` is honoured. The region is double-buffered
surface state like the input region: copied at the request, cached by a
synchronized child, merged behind a held commit, and carried by the
commit step itself rather than by a role's action, so an expired fence
still applies it. The scene keeps each surface's region for as long as
the `wl_surface` lives, whatever role it plays, and measures every
buffer it stores against it (`InputRegion::covers`, at the surface
origin). A buffer the region covers answers `Opacity::Opaque` and
`pixel_is_opaque` for every alpha, as an `XRGB8888` one does: an opaque
region is the client's promise, and Wayland leaves the artifacts of a
false one to its client. A region that covers only part of the buffer
changes nothing, which is `applications/hardware-rendering.md`'s rule
that a buffer is opaque when its format has no alpha or its region
covers it. `covers` is exact, or answers "not covered" once deciding
would take more than 64 pieces of undecided area; a refused answer only
blends what could have been copied, and a buffer whose format has no
alpha is not measured at all. The region's operations count against the
client's region quota with its input regions, as the dispatch thread
holds them: the region the scene still applies while newer ones wait in
the client's held commits is outside that count, at most two regions a
surface beyond it.

`ShmSnapshot::new` re-checks that the bytes are exactly `width * 4 * height`,
that neither dimension is zero, and that the format is one of the two. All
three are invariants something else already relies on rather than
descriptions of the data. `Scene::render` walks `chunks_exact(width * 4)` and
takes `height` of them, so a disagreeing length draws a short or sheared
image with nothing to say why. `chunks_exact(0)` panics, so a zero dimension
is a panicking shape rather than an empty picture. And `pixel_is_opaque` is
total only over the two admitted formats, so a third would BLEND where the
old renderer drew opaque — a changed appearance with no error anywhere.
`server.rs::copy_buffer`, and the `copy_new` it falls back to (which the
cursor and role-less surfaces call directly), remain the single
buffer-ingestion point; both read client memory through `read_buffer`. It is
not the only place a `Surface` is constructed — the `selftest` subcommand
builds a one-pixel one — and that is the point of moving the checks into the
constructor: they hold at every construction site rather than at a privileged
one.

**What buffers cost, per kind.** Nothing counts a surface's bytes.
`Surface::charge` answers a `BufferCharge`, which every BUFFER ledger but the
picture budgets' (`ledger.rs`, one kind to a counter) holds: the per-client
cursor allowance, and the client's own ledger, `mapped_charges`, which feeds
the evidence and bounds nothing.
The application-readiness evidence is fed FROM a charge rather than
denominated in one: `observe_copied` takes a `BufferCharge` and splits it
into two independent high-waters, because the largest total a client ever
held and the most buffers it ever held are separate facts and a pair taken
together would report neither. `host_bytes` counts what td holds in its
own memory, copies and the CPU composition of dmabufs alike; `copies`
leaves a dmabuf out, composition and all, so it never reads as a copied
buffer. Ledgers
over things that are not buffers stay in bytes and should: the `wl_shm`
pools' declared total in the evidence, the deferred-event byte ledger,
the fbdev device's own size at open, and a demo client sizing its own
buffer all count one resource with no kind.

A charge carries TWO quantities per kind, which is
`applications/hardware-rendering.md`'s fourth row read literally — per
buffer type and per outstanding lifetime: `shm_bytes` and `shm_held` for
copies, `dmabuf_bytes` and `dmabuf_held` for dmabufs, and beside them
`composition_bytes`, what CPU composition of a dmabuf keeps in td's
memory — its snapshot — which is no holding of
its own. `host_bytes` is how much of td's own address space is held,
copies and composition together, which a dmabuf's allocation adds
nothing to; `device_bytes` is how much client device memory td holds, each
dmabuf's whole allocation counted once per held buffer; `copies` is how
many copies are held (tests also ask `held`, the count across both kinds).
A count is not derivable from the bytes: a thousand one-pixel cursors and
one window can weigh the same and are not the same problem.

Host and device bytes are never added: a dmabuf's allocation occupies no
compositor memory and some quantity of device memory, which on the target
APUs is ordinary RAM ("Device memory" in
`applications/hardware-rendering.md`). So each has a budget of its own
("Picture budgets", below), the second charged by the leases, each held buffer
once: a per-surface total would count a dmabuf shown on two surfaces twice.
The one ceiling left is the
per-client cursor allowance, a `BufferCeiling` naming its limit per resource,
which `BufferCharge::fits` compares without `..`, so a new kind or a new
resource breaks the site until its author says what it allows. It allows no
device bytes: a cursor is drawn from linear bytes when it is committed, and a
dmabuf has none until a copy lands, so a dmabuf cursor is declined as an
oversized one is, given back at once from a commit, and td's cross stands.

One path to a charge per kind, used from both sides of a copy.
`BufferCharge::shm` is what `server.rs`'s `Buffer::declared_charge` returns
for the reservation a commit takes BEFORE copying — a client's buffer must be
refusable without first allocating what would be refused — and the same
constructor is what `Surface::charge` returns for the copy that resulted.
That single-sources the HOLDING. The byte counts agree for a separate reason
worth knowing: `ShmSnapshot::new` refuses a buffer whose length is not
exactly the geometry the reservation was computed from, so the copy cannot
weigh anything else. The ledgers count what is held now, and what a redraw
replaces is not counted beside it, so redrawing a surface at its current size
is not a second
holding.

A dmabuf's charge has one path too, `BufferCharge::dmabuf`, from the size
the importer measured, which `DmabufBuffer::charge` answers, and one
ledger: the lease that holds it, not the surface that shows it. Its CPU
composition has one, `BufferCharge::composition` of the packed
image, `width * 4 * height`, the snapshot, which
`DmabufBuffer::composition_charge` answers: the client's per-surface
charge takes it when the commit is decided, and the picture budget when its
room is given. It is charged whether or
not a copy has landed, so a landing never grows a ledger, and a dmabuf
whose composition has no room waits for it. The memory a copy is written to
on its way to the snapshot is counted apart ("Copy destinations", below).

**Picture budgets.** No ordinary client is disconnected for what its windows
cost: a client that asks for more than there is keeps running, and a window
td has no room for is shown plain.

There are two budgets, each the same number of bytes and each for all clients
together: td's own memory for pictures (`host_bytes`: copies, and the
composition of dmabufs) and client GPU buffers td keeps alive
(`device_bytes`). Each is an eighth of the machine's memory
(`limits::PICTURE_SHARE` of `MemTotal`), at least 128 MiB and at most 2 GiB,
read once at start and logged. Beside them td holds the output's own frames,
at most 64 MiB of td GPU images and 64 MiB of helper output:

| Machine | Each budget | Both |
| --- | --- | --- |
| check guest, 2048 MiB | about 245 MiB | about 490 MiB |
| 4 GB | about 480 MiB | about 960 MiB |
| 16 GB and more | 2 GiB | 4 GiB |

- **One place counts** (`ledger.rs`), and answers for both budgets whether
  something fits. A picture carries its room with it (`Room`), in the scene or
  beside it while the surface has no role, and the bytes are counted until it
  drops; no picture is made and no copy lands without one. While one replaces
  another both are there and counted, for as long as the runtime's lock is
  held for that commit. A copy
  being written carries its own. A client GPU buffer is one lease, whoever
  shows it ("A dmabuf is leased", below).
- **The sharing rule** (`Ledger::fits`) is the same for both, each counted by
  itself. 32 clients that hold any of a budget each have a floor of their own
  in it, 1/256 of the budget, set aside whether there are as many or not, and
  one more has its floor while it is free: about
  1.9 MiB on a 4 GB machine, 8 MiB, near a full window at 1920x1080, from
  16 GB. The other seven eighths are shared: beyond its floor a client may add
  to what it holds while it leaves free at least as much as it then holds. One
  client alone has half of that; when n clients have taken all they may, the
  next still has its 1 in 2^(n+1) of it, and always its floor. Something
  small, at most 1/64 of the budget, a menu or a dialog, may pass the
  client's half while a quarter of the shared part stays free. No client can
  take the whole, and none is refused for its size alone.
- **What is held stays held.** The rule is asked only for growth. A surface
  redrawn at the size it has, or smaller, always has its room, whatever others
  took since. One that grows without room keeps the room it had, so it is
  shown again as soon as it is back at that size.
- **Redraws.** A GPU redraw needs a second buffer while the first is still on
  the glass. One no larger than the buffer its surface shows stands in that
  one's room, `MAX_REDRAWS` (3) at most: one awaiting its fence, one queued
  behind it, and one replaced. It is not counted for others, so no client's
  redraws refuse another anything. All of a client's together, with those
  held only until copied (below), are at most a quarter of the budget
  (120 MiB on a 4 GB machine), or one; past that a redraw asks for room. A
  buffer that a second surface shows stays in the room it has. What clients
  hold beside their rooms is memory they allocated themselves, which td keeps
  from being freed, never td's own.
- **Copy destinations.** The memfd or GPU image a dmabuf's copy is written to
  is no part of its picture. Between copies one is kept for each surface, a
  cache, while the budget has room beside the pictures and the copies in
  flight, at most `MAX_KEPT_DESTINATIONS` (64) in all; to make room, for a
  copy or before a new picture is made (`Runtime::picture_room`), td lets go of
  that client's idle ones first, then of the others'. When none is left to let
  go, one copy at a time is made past the budget, the reserve, in the order the
  clients asked for it, so a picture that has its room can always be redrawn.
  The reserve is at most one surface of twice the output on each side, 37 MB at
  1920x1200 and 133 MB at 3840x2160. While it is busy
  another client's copy waits for it, at most the copy bound (1 s), and it is
  free again however its copy ended. A copy td itself failed to make is asked
  again at the watchdog's pace, since a still window never commits, if it is
  the surface's first or its buffer is held only until copied.
- **No picture room** (`Unshown::Pictures`). The surface holds the client's
  buffer unread, leased, and waits. A dmabuf waits as itself, a copied buffer
  as a plain window that holds it (`WaitingShm`). A newer commit takes the
  same place in the order and gives the older buffer back. Every paint first
  gives the surfaces on the output that wait what room there is
  (`Runtime::give_room`): the focused window and its menus first, then in the
  order they began to wait, a surface that does not fit letting a smaller one
  behind it try. On the output is what a paint draws, the portal's dialog and
  a remote view's whole desktop included, and one walk of it finds them all
  (`Scene::waiting_on_screen`). Room that goes back without a paint asks for
  one if a waiting surface fits (`Runtime::serve_waiting`). A surface that is
  not on the output waits until it is. Nothing is given under a lock or
  attention screen. Hidden windows keep their pictures. A cursor's image is
  no picture, so a surface that becomes the cursor is read then and waits no
  more.
- **No GPU room.** A buffer for a surface in the scene is still leased, only
  until it is copied, within the client's quarter: once its surface shows the
  copy the buffer goes back (`Surface::let_go_copied`). So a window its
  program never draws again is shown all the same. Past the quarter, or for a
  surface with no role, which nobody copies, the buffer goes straight back
  (`Unshown::GpuBuffers`), or with the lease another surface has it under,
  and the client is never left without one. A subsurface that loses its role
  before the copy lets the buffer go too. The
  surface then keeps the picture it has if that is of the buffer's size, and
  reads the next buffer whole; else it is plain, until its next frame.
- **Too large** (`Unshown::Oversized`): more than twice the output on a side.
  The buffer is not read, no fence of it is waited for, and it goes straight
  back; the surface is plain.

A plain window is td's own fill in the window's place, with its title band
saying why before its title; the client still gets its input, configures and
frame callbacks. A popup or a subsurface has no band and is only plain. Each
surface is named in the log once per cause, with its client's app ids, its
size, and what that client and all clients hold of the budget, in at most
`MAX_UNSHOWN_LINES` (32) lines a client. One that has no
role yet shows nothing, so a buffer refused for it is not logged.

What can still end a client is a protocol error, a hostile fence or copy
(below), a pool it shrank under a read, and a bound no window reaches:
objects, queued events, and descriptors.

**Descriptors.** Each shm pool, params plane and dmabuf keeps one descriptor
of the client's open in td for as long as anything refers to it
(`limits::ClientDescriptors`). All clients together have the process's soft
limit of open files less 256 that td keeps for itself: clients' sockets, input
and card nodes, logs, workers' pipes, and what is in flight, copy
destinations, sync files and descriptors a client has sent but not yet used.
Those last can be 64 a client, so the 256 are sized for ordinary use, not for
every client sending its most at once. The limit is read at start from
`/proc/self/limits` and logged; it is the kernel's default, 1024, as nothing
in td raises it, so all clients share 768. Each of 32 clients, connected or
not, always has 8 of them, a small window's buffers; a larger floor would leave
one program alone fewer. Of the other 512 a client may have more, up to 256 in
all, while as many stay free as it then holds of them. A client refused one is
ended, its app ids in the log. While more than 32 are connected, each past
that number, whichever leave, takes 12 of the 512, a floor of 8 and 4 for its
connection: 74 clients when none holds more than its floor, and up to 256 (254
public) where the limit of open files is higher. The portal's two floors are
always its own. One there are too few for is refused before it has a thread
or a descriptor but its socket, and the bar says that too many programs are
open. A pool's declared
size costs td nothing and is
not limited beyond the arithmetic checks on sizes and offsets every buffer
passes.

**A dmabuf is imported.** This is `applications/hardware-rendering.md`'s
"Accepting GPU buffers", protocol and import (`dmabuf.rs`, `server.rs`).

- **The render node named.** The compositor names one render node and
  never opens it. At start (`main.rs`, `dmabuf_feedback`) it takes the
  render minor listed beside the card the KMS backend drives — td-seatd's
  selected card — under that card's device in sysfs
  (`/sys/dev/char/226:<card minor>/device/drm/renderD*`, read from its
  `dev` file), whatever its minor; the card must be a character device. A
  card with no render node (simpledrm), a device listing more than one, a
  directory longer than `MAX_DRM_ENTRIES` (256), a framebuffer compositor
  with no card and the headless compositor name none, and
  `zwp_linux_dmabuf_v1` is then not advertised. The primary node is never
  named. Startup logs the node it names, or that it names none.
- **The test mode.** A boot whose kernel command line carries both
  `td.autotest=1` and `td.vgem-dmabuf=1`, read once from `/proc/cmdline`
  at start (at most 8192 bytes; a longer or unreadable line is a normal
  boot's), names vgem's render node instead: the one render minor in
  `/sys/class/drm` whose device, or that device's driver, is named `vgem`,
  and none without one or with two. Either word alone is a normal boot,
  which names the card's node as above. The compositor reads nothing else
  of the line for this, and names vgem's node without ever opening it.
  Only the dmabuf boot check (`native-boot-dmabuf`,
  `applications/hardware-rendering.md`, "Testing") appends the word, and
  its plan is refused without the autotest token. td-seatd never selects
  or grants vgem's nodes, which stay `root:root` 0600, so the one opener
  is root: the check's guest probe, `td-dmabuf-probe`, which opens vgem's
  card node as root and drops to the human's identity before it connects
  (`td-dmabuf-probe/DESIGN.md`).
- **What is advertised.** Version 4. Feedback, default and per surface
  alike (a surface's scanout tranche comes with planes), is sent whole when
  the feedback object is made: `format_table`; `main_device`, the render
  node's `dev_t` as eight native bytes; one tranche of
  `tranche_target_device` (the same node), `tranche_formats` (every table
  index), `tranche_flags` 0 and `tranche_done`; then `done`. The table
  lists `XRGB8888` and `ARGB8888`, each with `LINEAR`, in 16-byte entries
  (format, padding, modifier). It is one memfd made at start, sealed
  against shrinking, growing, writing and further seals
  (`sys::sealed_table`), reopened read-only, and that one read-only
  descriptor is sent to every feedback object; a client maps it
  privately, as the protocol requires. A version-3 client is told the
  same pairs as `modifier` events at bind; a client below 3 is told none,
  since a bare `format` event promises a layout of the driver's choosing
  that td cannot read.
- **The import.** `zwp_linux_buffer_params_v1.add` adopts its descriptor
  before it checks anything, so every refusal closes it. A params object
  holds at most one plane: an index other than 0 is `plane_idx` (every
  advertised format has one plane), a second plane 0 is `plane_set`, and
  any request but `destroy` after `create` or `create_immed` is
  `already_used`. `create` and `create_immed` check before a buffer exists:
  a plane (`incomplete`); positive dimensions (`invalid_dimensions`); the
  format and modifier against the table (`invalid_format`; so a version-1
  or -2 client offering `DRM_FORMAT_MOD_INVALID`, an implicit layout, is
  refused with it); then what a client cannot predict — no flags,
  dimensions within `MAX_UI_DIMENSION`, a stride no narrower than a row (a
  layout td cannot read), a descriptor that is a dma-buf
  (`sys::is_dma_buf`: its filesystem is the dma-buf pseudo filesystem, so
  a memfd, which a client could truncate under its reader, or a regular
  file is not), and a size `lseek(SEEK_END)` measures; then the plane's
  offset and rows against that size (`out_of_bounds`, through
  `DmabufBuffer::new`). A refusal of the second kind is `failed` for
  `create` and `invalid_wl_buffer`, which ends the client, for
  `create_immed`. Nothing is mapped. `create`'s buffer takes a
  server-created id, from the range data offers share, and `created` names
  it; its `destroy` sends no `delete_id`, as the core sends none for a
  server's id. `create_immed`'s takes the client's id and no event.
- **Server ids.** One counter per client allocates every server-created
  id, data offers' and `create`'s buffers', from `0xff000000` upwards, and
  each is introduced on the wire under the same client-local data lock as
  it is allocated (`create_server_buffer`, `send_data_selection`), so ids
  arrive in the order libwayland-client requires. They are never reused:
  a client that makes about 16.7 million server objects in one connection
  exhausts the counter and is disconnected, and libwayland-client's own
  map refuses a server id past about 15.7 million first. A known bound,
  far beyond any client's life.
- **Bounds.** Params and feedback objects and dmabuf buffers count under
  the client's 16,384 objects, and each params object or buffer holds one
  descriptor of the client's count ("Descriptors"). What an attached
  dmabuf costs is its lease's (below).

**A dmabuf is leased.** This is `applications/hardware-rendering.md`'s
leases row. A commit step that will place a client's dmabuf on a tile,
popup or subsurface takes a lease on it while the commit is decided
(`Runtime::lease_dmabuf`): one per client buffer, keyed by the buffer's
serial, charged its device bytes once however many surfaces show it, and
held only until it is copied, or not taken, when the GPU buffer budget has no
room for it ("Picture budgets").
The
lease hands out a `LeaseToken`, and every holder keeps a clone: the step
until it applies, then the surface that shows the buffer
(`SurfaceBuffer::Dmabuf` holds it beside the buffer), including a
role-less surface's, which the runtime holds. Nothing else holds one — a
pending attach or a synchronized child's cache is the client's state, not
td's holding, and is given back like a copy's buffer when a commit
replaces or discards it — and a copy in flight (below), which holds a
clone until the copy helper's copy of the buffer is done. The surface's
own per-client charge for a dmabuf is its composition, so replacing a copy
with a dmabuf of another size changes the client's host charge by the
difference.

A lease ends in two steps. When no token is left — every surface that
showed the buffer was replaced, unmapped or destroyed, no step holds it,
and no copy of it is in flight — the lease records the paint that first
renders the scene without it (`current_epoch`); once that paint is on
glass no frame in flight still shows the buffer, the lease's charge is
returned and the buffer goes to the client's configure worker to give
back. The runtime looks for both after every compound commit, every other
cursor commit, every paint that lands and every copy that finishes, and
nothing outside the runtime holds a surface's contents, so a buffer whose
last holder went is noticed by the settle that let it go. A buffer
committed again before its lease ended is held
again on the same lease and nothing is given back for the holding that
ended; one committed again after its lease ended but before the worker
took the release has that release withdrawn. A release the worker has
already taken is sent even if the buffer was committed again meanwhile,
which can tell a client a buffer is free while td shows it; the client
can only tear its own window by drawing into it, as it can by drawing
into a committed buffer at any time. A departed client's leases go with
its registration, owing nothing. The worker's release addresses the buffer
by its object id only while that id still names the buffer's serial: the
client's `wl_buffer` registrations are shared with it, the dispatch thread
drops an entry before it retires the id, and the worker holds the outbound
lock across the lookup and the send, as `dismiss_from_seat` does for a
popup. `a_lease_ends_when_the_paint_without_its_buffer_is_on_glass` pins the
two steps on a queued backend, and the withdrawn release.

A buffer, of either kind, that a commit is done with while a lease holds it for
another surface goes back with that lease and once, not at the commit
(`commit::give_back`): a surface that waits for room has yet to read it. One
replaced in a synchronized child's cache, which no lease ever held, is given
back at once there. The protocol leaves release undefined for a buffer
attached to several surfaces.

**Private dmabuf snapshots.** The compositor never maps a client's
dmabuf. The copy helper (`td-dmabuf-copy/DESIGN.md`) writes into a
private spare GPU image or a memfd the compositor owns. Both renderers
consume only a completed private snapshot (`copier.rs`).

- **Queueing.** Where a dmabuf enters the scene — a tile, popup or
  subsurface step (`Runtime::dmabuf_contents`), a role-less commit landing
  on a subsurface given meanwhile, and a role-less copy restored by a new
  `wl_subsurface` — a copy of it is queued with the step's damage. A
  surface has at most one copy in flight and one pending: a later commit
  joins the pending one, its damage unioned with it, and the worker copies
  whatever dmabuf the surface shows when it takes the job, so the newest
  buffer is the one copied. Damage wholly outside the buffer queues
  nothing, unless the buffer is held only until it is copied: it is then
  copied whole if nothing else is pending.
- **What a copy reads.** Its damage, clipped to the buffer, against the
  snapshot the surface already holds. It reads the whole buffer when the
  commit named no damage or damage as large as the buffer, when an
  expired fence owes a whole read (`Runtime::take_read_whole`), when the
  surface had no snapshot of the same geometry to carry over, and after a
  failed copy.
- **What is shown meanwhile.** A dmabuf replacing a surface of the same
  geometry takes over its pixels and shows them until its own copy lands, so a
  client whose copy is outstanding or failed shows its last copied
  snapshot. With none, the renderer draws the placeholder above.
  With a landed snapshot and unchanged dmabuf dimensions, format and
  allocation size, the scene keeps the snapshot and replaces the buffer
  and lease in place. The commit settles as an empty refill, preserving
  its paint epoch and any other damage. The worker's landing owes the
  pixel damage. Other replacements move a matching snapshot or duplicate
  a shared memory surface's bytes once and settle through the usual store.
- **A copy in flight** for the dmabuf a new one replaces lands in the new
  one, since the new buffer's damage was drawn against that frame; once a
  copy's buffer or a detach has come between, the surface's stream starts
  over (a new ticket) and a landing from the old one is dropped, as is a
  landing on a surface of another geometry.
- **The worker.** One thread per client with dmabuf surfaces, started
  when its first copy is queued (`Runtime::set_copy_workers` holds the
  starter), takes a job under the runtime lock, copies with no lock held,
  and delivers under the lock (`Runtime::finish_copy`). It installs the
  completed spare or reads the copied rows by position from the memfd
  into a CPU snapshot. When falling back from a GPU image, restore
  the pixels outside the largest incoming rectangle with bulk reads
  and publish the replacement only after the last memfd read succeeds.
  A whole fallback replaces the image without reading it.
  The damage is repainted and the
  application readiness scan is asked of the new pixels, as a copy's
  commit asks it. It serves the client's surfaces in turn, the next after
  the last one served; a surface it cannot serve (its memfd refused, its
  pending damage empty) gives up its pending copy and the next surface is
  served in the same turn. It takes nothing while the client's disconnect
  is asked for and not yet taken by the configure worker; a commit
  decided after the worker took it, before the socket closes, may be
  copied once more, which costs one copy of a client about to go. It ends
  when the client's registration goes, with its wake.
- **The helper.** `ProcessCopier` spawns `td-dmabuf-copy` from the
  compositor's own directory (`std::env::current_exe`) when its first
  copy is asked for, as the compositor's own account, with a cleared
  environment, standard input one end of a socket pair, standard output
  `/dev/null` and standard error the compositor's. A request goes in two
  sends, each carrying one descriptor — the client plane or completed
  private repair source, then the
  destination (memfd or exported spare) — and `COPY_BOUND` (1 s) is
  one deadline for the whole job:
  each send and the read of the one-byte reply wait at most what is left
  of it, and an interrupted read does not start it again. An answer past
  it, the helper ending, or a refusal kills and reaps the helper, which
  the client's next copy spawns again. Starting the helper goes through a
  `Launcher`, which host tests stand a peer of their own in for. A
  compositor that cannot locate its own executable logs it and leaves
  dmabuf surfaces their placeholder.
- **GPU snapshots.** At startup only the paired service with live compute
  and real card feedback may name the advertised render path to a helper.
  The helper opens it independently and qualifies gfx1103. Keep vgem on
  the CPU. Recheck live compute when taking each job. When disabled,
  retire that worker's GPU helper before its next copy. Require a lease
  and a fresh zero-timeout POLLIN on the plane. Missing readiness uses
  the CPU path. Check both dimensions and the actual allocation against
  the helper's limits before reserving a slot. For one rectangle of at
  least 960,000 pixels in an aligned frame of 5 through 32 MiB packed
  size, a worker can replace its CPU helper with a GPU helper. Reserve at most
  two such helpers across clients, each with one private output up to
  32 MiB. Other workers can try again on later qualifying requests. Small
  jobs and multiple rectangles use the CPU even in an accelerated helper.
  Prefer a private GPU destination when available. Each request explicitly
  selects its path. A failed accelerated helper
  is reaped and disabled for that client. Only if no complete GPU request
  was sent or the reply proves no outstanding read may a qualifying job
  retry once on a CPU helper within the original deadline, keeping its
  lease and overwriting all requested pixels at frame positions. Only
  the final outcome enters normal failure accounting. On uncertain
  retirement (including
  a lost reply), keep the lease until client teardown and disconnect
  without releasing the plane, even if the surface is already gone.
  Neither the display file nor any KMS buffer goes to a helper.
- **Direct snapshots.** Reserve at most four private GTT images of at
  most 16 MiB each. Each occupies one read-only GPU address on the
  display file. Only request a spare after a successful packed GPU job
  and a fresh readiness check. Only the spare may be a destination. The previous image
  stays readable until a confirmed write lands on the same stream.
  Never recycle an address or send another spare while a display job
  is late or the backend is disabled. Retain registrations through
  retirement. Drop a failed spare and use the memfd for any CPU retry.
  An unavailable slot or larger image can still use a packed GPU copy.
  Determine what the spare lacks from the previous damage bounds if
  it holds the preceding version, otherwise assume the whole image.
  A crop covering those bounds needs no repair. Otherwise, with a
  GPU front, pin a duplicate of its export under the runtime lock.
  Keep the source slot reserved until both the surface and the repair
  reader release it, even if the surface disappears during the job.
  Outside the lock ask the same helper to copy those bounds from
  that front into the spare, then recheck the producer and copy the
  new crop over it. Both requests and any retry share one deadline.
  The private input uses offset zero and the packed frame pitch.
  Only a successful pair advances the spare to the source version
  before landing. A failed pair never publishes the spare.
  On landing, recheck the version against the current front. Restore
  any outstanding pixels outside the new crop on the CPU, including
  when the front is a CPU snapshot or the duplicate was unavailable.
  Swap the completed image into the surface, keeping
  its predecessor as the next spare. For CPU painting, bulk-copy each
  visible row of a completed image through at most 8 KiB of stack
  scratch at a time so blending reads cached pixels. A return to memfd
  copies materializes the CPU snapshot.
- **Failures are the client's or td's.** A helper that did not answer in
  time, ended, stopped reading or refused (`CopyFailure::is_clients`) is
  the client's buffer at fault: the surface keeps its last snapshot, its
  next copy reads whole and is asked at once, and `MAX_COPY_FAILURES` (3)
  such failures in a row disconnect the client through its configure
  worker, as an expired fence's run does. The run is the surface's: only
  a copy of that surface the helper completed ends it, whether or not it
  still landed, so a healthy surface beside a failing one does not hold
  the client up, and it survives the surface showing a copy in between.
  A surface destroyed with its run open leaves that run in a per-client
  tally which a completed copy of any surface ends; the tally reaching
  `MAX_COPY_FAILURES` disconnects the client too, so destroying failing
  surfaces does not start the count over, and a run continued across a
  destroyed surface is not logged again. A failure is not asked again
  while the disconnect is pending. A helper td could not start (another
  client can exhaust descriptors or processes), a memfd td could not
  create, and a landing td could not make (the snapshot's allocation,
  the read back) are td's: not counted against the client and not asked again at once;
  the surface's next copy reads whole when its next commit asks for it.
  Each run is logged once, at its first failure.
- **The memfd.** One per surface, `width * 4 * height` bytes, sealed
  against shrinking, growing and further seals, not against writing,
  and never executable (`sys::sealed_memfd`), kept while the surface
  shows a dmabuf of an unchanged geometry and the picture budget has room for
  it, and replaced when the geometry
  changes. It goes, with any pending copy, as soon as the surface stops
  showing a dmabuf — a copy committed, a detach, an unmap, the role gone
  (`Runtime::prune_copies`, after every compound commit, cursor commit,
  landed paint and finished copy, and before a worker takes a job). td
  reads it only by position, since the helper's `lseek` moves the shared
  offset. The successful reply determines the layout. Read CPU rows at
  frame positions and GPU rows consecutively from byte zero. Place both
  at the damage coordinates in the snapshot. Bytes elsewhere in the
  memfd, including remnants of a failed GPU attempt, are ignored.
- **The lease.** A job holds a clone of its buffer's lease token until it
  finishes, so a replaced dmabuf is given back only once the copy reading
  it is done; the leases are looked at after every copy that finishes.
- **Cost.** The snapshot is charged as above, the memfd as "Copy destinations".
- **Measurement.** Memfd landings read their rectangles under the runtime
  lock. Direct landings count only the bytes restored outside the crop
  as readback. See `applications/hardware-rendering.md`'s "Measurement".

**Holdings are counted, not capped.** No budget reads `shm_held` or
`dmabuf_held`, deliberately. Every copy is released at commit, so a client's
copies track its live surfaces and `MAX_OBJECTS` already bounds those. The
lease rule holds a dmabuf for as long as a placement may read it, and what
bounds those outstanding lifetimes is their device memory: a count of
buffers would admit a client's few huge ones and refuse its
many small ones, which is the wrong way round for memory. The one count is of
descriptors ("Descriptors", above).

**One place decides that a buffer's lifetime is over.** `give_back_buffer`
sends every `wl_buffer.release` the dispatch thread decides — a commit
step's `CommitEffect::GiveBack`, a cached buffer a later child commit
replaces, and `release_cached_commit` — and `give_back_from_worker` makes
the same check for a lease's, above. The serial check is what makes the
release address the right object: a client may destroy its `wl_buffer` while
td still holds the copy it took, and the id it frees is immediately reusable,
so releasing on the id alone would tell some later object its pixels are free
while the real owner is never told.
`a_buffer_is_given_back_only_while_that_id_still_names_it` drives all three
branches — still the same buffer, the id reused for another, the id gone —
and deleting the check reds it.

It is `give_back` rather than `release` because `server.rs` already has four
`release_*` methods and three of them mean something else: `release_dropped`
refunds a charge, `release_popup_grab` ends a grab, and
`release_frame_callbacks` deletes callback objects. The fourth,
`release_cached_commit`, is a buffer-lifetime function that calls this one. A
fifth would leave the single place that decides a buffer's lifetime
indistinguishable by grep from the three that have nothing to do with buffers.

Three paths deliberately give nothing back, and are recorded at that function
rather than left to be rediscovered as omissions: a second `wl_surface.attach`
before a commit overwrites the pending buffer, which never reached a commit; a
`wl_surface` destroyed while holding an attached, uncommitted buffer drops it
for the same reason, which is why `destroy_surface` releases frame callbacks
and the cached commit beside it but not that; and a `wl_buffer` whose object
the client already destroyed.

The commit is the line, not whether td drew with the buffer.
`cache_subsurface_commit` releases a replaced cached buffer it never drew
either, because a commit is what put it there; stating the rule as "a buffer
the compositor used" would make these two look inconsistent when they are not.

A synchronized child's cache is taken out of its subsurface only when it
is committed, so a cache that never was keeps any buffer in it for
whatever ends the hold;
`an_uncommitted_cache_keeps_its_buffer_instead_of_being_taken_and_dropped`
pins that by constructing the state, which the one writer never produces
over the wire. Past that check a surface lookup that failed with the cache
taken would release the cache rather than drop it; nothing removes the
surface between the two lookups, so no test reaches that arm. After dmabuf
a dropped buffer stops being a protocol discourtesy and becomes retained
GPU memory.

Everything but a leased dmabuf is given back the moment td stops needing
it, in one of five ways: it copied the bytes, so the pixels are td's; it
looked and declined to keep them, which is an oversized or dmabuf cursor
refused or a popup taken down because its parent has gone; a newer commit
replaced a cached one before it applied; the surface or subsurface went
away, which is every caller of `release_cached_commit` — the
`wl_subsurface.destroy` and `destroy_surface` paths, and the
missing-surface arm above; or a decided step found its surface gone when it
applied. The cursor step is both of the first two — `copy_new` sits inside
the size check and the release sits outside it.

"Released at commit" was therefore never quite the rule: a teardown releases a
cached buffer too, which the subsurface section above already stated. What
holds across all five is that td decides at the moment it acts, and nothing
waits on an answer from outside. td does hold an uncopied buffer in one
place — a synchronized subsurface's waits in `cached.pending_buffer` from
its own commit until td applies, replaces or discards it, bounded at 128
per client by `MAX_CACHED_SUBSURFACE_COMMITS` — and every end of that hold
is td deciding. The subsurface section above enumerates them and is the
only place that does;
`set_desync_ends_the_hold_and_gives_the_cached_buffer_back` pins the one
that is easiest to forget. A lease is the one hold that ends on an answer
from outside, the paint landing, and its release is the worker's
`give_back_from_worker`: `give_back_buffer`'s serial check made off the
dispatch thread, against the shared registrations.

An XDG toplevel becomes eligible to map only after the client performs the
required empty initial wl_surface commit and acknowledges the resulting
xdg_surface configure serial. A buffer attached before that handshake is a
client protocol failure.

**A popup is placed by its client and floated, not tiled.** `xdg_positioner`
and `get_popup` were hard errors that disconnected the client outright, so an
application opening its first menu died. They are implemented: a positioner
records the rules — size, anchor rectangle, anchor, gravity, constraint
adjustment and offset — and `get_popup` copies them. The popup's initial
configure derives a rectangle against the parent's current mapped position,
which is what the client is told in `xdg_popup.configure`, before the
`xdg_surface.configure` that makes the pair one configuration. A PAIR on the
popup object's first map only — §3's re-map paragraph is the qualification,
and on a re-map the xdg_surface event goes alone.

The rules are COPIED at `get_popup`, as the protocol requires, so the client may
reuse or destroy the positioner immediately and nothing already placed moves.
The derivation is an anchor point on the anchor rectangle, the surface hung off
that point by its gravity, and the client's own offset translating the result —
the protocol's worked example is that an anchor at (x, y) with a bottom-right
gravity and an offset (ox, oy) gives (x + ox, y + oy). Both axes resolve
independently through one function, which is what stops one of the eighteen
enum arms reading the other axis's field.

An xdg_surface holds ONE role object, a toplevel or a popup, in a single field:
"has a role object" is one question, and two `Option`s would be two places for
it to disagree. A popup is not in the layout at all — it floats over its parent
at the offset the client was told, is drawn above every window and below td's
own bar and overlays, and is hit-tested BEFORE the tiles so a click on a menu
does not reach the window it is covering. Its placement is kept RELATIVE to the
parent, so a parent that moves takes its menu with it; a submenu's parent is the
menu that opened it, and the chain is walked back to the tile it belongs to.
A popup whose parent is not on screen is drawn nowhere.

What the placement puts at its corner is the popup's WINDOW GEOMETRY, not its
buffer's corner, exactly as a tile's is: a toolkit draws a menu's shadow outside
that rectangle, so a popup that ignored the geometry would anchor the shadow
where the client asked the menu to be and clip the menu away at the far edge.

Four properties are worth stating because none of them follows from "floats over
its parent", and each was a defect before it was a rule.

- **A popup abuts its parent.** The protocol requires a child surface to
  intersect its parent or be at least partially adjacent to it, and td checks it
  — the ADJACENT half being the ordinary case, since a submenu is hung off the
  menu's right edge and overlaps it by nothing. The check is what stops a client
  dropping an input-taking rectangle anywhere on screen: popups are asked before
  the tiles, so an unanchored one would take the clicks of whatever window it
  was placed over, including another client's.
- **A popup takes no clicks over the bar.** td's own surfaces are painted after
  the popups, so a menu reaching into that strip is already invisible there, and
  one still answering for it would take clicks over pixels that are td's. Tiles
  get this for free — every rect is offset below the bar — and a popup is placed
  by its client instead.
- **Stacking is td's own order, not the object id's.** A submenu is created
  after the menu it hangs off and the protocol stacks it above, but ids cannot
  say which came first: libwayland recycles them, and td retires them with
  `wl_display.delete_id` precisely so a client may. One order serves both the
  paint and the hit test, because whichever is drawn last is what a click has to
  land on. A popup that recommits keeps its place — a toolkit repaints a menu on
  every hover, and a raise there would put the menu over its own submenu.
- **The pointer over a menu is over the WINDOW that opened it.** Focus follows
  the mouse, so answering the tile a menu overhangs would deactivate the window
  that owns the menu — and a toolkit told its window was deactivated closes the
  menu, which would then shut as the pointer moved onto it.

A popup dies with its own unmap, with its parent, and with its client, and its
SUBMENUS die with it in each case: pixels included, since a chain nothing can
reach would otherwise hold picture memory, and one left behind comes
back the moment anything remaps its parent. Its charge is given back to the
CLIENT's accounting too, on the destroy as well as the null attach — a menu
that returned its pixels to the scene and not to the ledger would have an
application that opens and dismisses menus reported with buffers td is not
holding. A destroyed popup also leaves a FRESH configure tracker behind, as a
destroyed toplevel does: one left initialised says the first configure has been
sent, so the next role on that xdg_surface would never get one and a client
waiting on it hangs with no window.

A ROLE is permanent where a role OBJECT is not. A client may destroy an
xdg_toplevel and build another on the same xdg_surface — reusing the window it
already measured — but the surface that carried a menu may not come back as a
window and be tiled, nor a window's as a menu. And a menu may not be destroyed
while a submenu hangs off it: that is the protocol's `not_the_topmost_popup`,
which for a tree is a popup with a live child.

A popup's parent edge is BROKEN when the surface it names is destroyed, rather
than left holding the number. An id is not an identity: Wayland recycles them
and td retires them with `wl_display.delete_id` precisely so a client may, so
an edge that kept the number would come to name whatever took it next. The
symptom is not subtle — a menu drawn on, and taking the clicks of, a window
that never opened it — and it has a second face, since the scan behind
`not_the_topmost_popup` looks for a popup naming this one's surface and a stale
edge answers for a submenu that does not exist, disconnecting a client for
destroying a menu with nothing hanging off it. The break is per surface, not a
sweep: one window closing must not shut the menus on every other.

The OTHER shell edge is the same bug and is broken the same way. A wl_surface
names its xdg_surface by number, and that number goes back to the client when
the xdg_surface is destroyed, so a role still holding it resolves on the
surface's next commit to whatever the client made next. That is worse than a
misplaced menu: the old surface takes a STRANGER's role object and configure
tracker — so it answers `initial_sent` and `can_attach` for a window that is
not it, and a detach unmaps that stranger's tracker. So destroying an
xdg_surface RETIRES the role — `SurfaceRole::XdgRetired` — which keeps
everything the role was for while keeping none of the number.

Retiring also repairs a refusal in the other direction. `wl_surface.destroy`
is an error while the role object lives, and asking that question by looking
the id up meant a client that tore its shell objects down in the right order
and then reused the number was refused for a role object already gone. A
retired role answers it without a lookup: `Xdg` now names a LIVE xdg_surface
and nothing else, so the check is the role itself.

What that role then FORBIDS is a divergence, and stricter than the protocol
rather than looser. `wayland.xml` says destroying a role object does not
remove the role but may stop the surface playing it, and explicitly permits
taking the SAME role again; td refuses a second xdg_surface on that surface
and makes a later commit fatal, where wlroots lets the surface go inert. The
cost is a client disconnected for something legal, and the shape that reaches
it is not exotic: destroy the role object and the xdg_surface, keep the
wl_surface, then attach a null buffer and commit. That is the ordinary
hide-a-window path — GTK4's `gdk_wayland_surface_hide_surface` is exactly it,
and its `unmap_popups_for_surface` recurses first, so a window hidden with a
menu open reaches the same refusal through the MENU. Going inert instead is
the fix and it is not here; what this commit changed is which number the role
holds, and the refusal predates it. That is a deferral rather than a defence,
and it should be read as the next thing this area owes.

The ACCOUNTING follows that cascade rather than the surface named. Taking a
surface down discards the pixels of every popup over it and theirs in turn, and
the scene REPORTS what it dropped — so the client's ledger gives back exactly
what went, rather than what a second walk of the parent edges made here would
say, which by then would be reading the edges that walk removed. Before this,
`wl_surface.destroy`, `xdg_toplevel.destroy` and a null-buffer commit on a
window or on a menu each left a client charged for descendants td no longer
held; an orphan's own submenu was the same shape seen from the orphan. Nothing
accumulated, because a repaint REPLACES a surface's charge rather than adding
to it, but the charge stood for as long as the client abandoned the surface,
and what it cost was that client's own evidence.

Of the three take-downs that refund, the one at `wl_surface.destroy` looks
unreachable and is not. `get_popup` refuses a parent xdg_surface with no role
object, so no NEW menu can be hung off a window whose toplevel has gone — but
an existing menu does not have to be created, only REPAINTED. Its popup object
and its xdg_surface both outlive the toplevel, so the client may map it again
and the placement goes back into the scene naming a parent that is no longer a
window. The destroy then reaches `remove_surface` with a live tree under it,
and its refund is the only thing that gives those bytes back. This paragraph
claimed the opposite until review built the sequence; the correction is
recorded rather than quietly swapped, because a wrong unreachability claim is
the kind that gets a live refund deleted later as dead code.

What has changed since is the COST of that repaint and not its reachability.
The tracker outlived the toplevel too, so the second buffer used to attach
with no fresh acknowledgement; a dismissal unmaps now, so the same client has
to perform the whole initial commit again. It reaches the same refund by a
longer road, which is why the paragraph above is a correction rather than a
deletion.

With that, a popup CYCLE is unbuildable — and the argument is written out
because review has had to correct it THREE times, so the conclusion is worth
less than the ability to check each leg. Read it in two halves, because the
halves are about different graphs: the rules below are about popup OBJECTS,
and what the renderer walks is a graph of SURFACES.

Over objects, "points at" is a strict order by creation. A popup's parent is
fixed when it is created and never re-pointed. The parent must already hold a
role object at that moment, and a surface's role KIND is permanent, so where
the parent is itself a menu the object answering for it is a popup and stays
one. A popup cannot be destroyed while a popup names its surface, which is the
leg that does the work: the edge PINS the popup it points at, so the object
answering for a parent is the one that was there when the edge was made rather
than a later one standing in the same place. That pin has two halves and the
quiet one is `already_constructed` — an xdg_surface holds one role object at a
time, so a second popup cannot be added ALONGSIDE the pinned one and leave the
edge naming something else. And NEITHER shell edge survives
the thing it names — a popup's parent edge is broken when its wl_surface is
destroyed, a surface's role edge is retired when its xdg_surface is — so no id
can smuggle a younger object in behind an older name. Every popup was
therefore constructed before the one naming it, and a cycle would need one
constructed before itself.

The SIXTH leg is the bridge to the graph that matters, and it is the one an
enumeration keeps losing because it is not a rule about popups at all: a
surface's placement leaves the scene when its popup role object is destroyed.
Placements are keyed per surface and written only by that surface's own
commit, so without this one a destroyed popup's placement would sit there
until the surface committed again — and a surface can hold a stale edge from a
dead popup while a fresh popup points back at it, which is a cycle built
entirely out of objects that each obeyed the five rules above. It is
`xdg_popup.destroy`'s `unmap_popup`, and deleting that one line builds the
cycle.

Take any leg away and a loop can be built; all three corrections were a leg
that was missing or misstated. The pinning is worth stating as pinning rather
than as age, because "the parent is older" was the first wrong version: that
orders only the objects standing there at the moment you look, and a destroy
plus a rebuild puts a NEWER popup at an older popup's address. The role edge
above was the second, a real route rather than a misstatement. The sixth leg
was the third, and note what it does to the first: "a popup's parent is fixed
at creation" is true of the OBJECT and false of the menu a user sees, since
destroying a popup and building another on the same xdg_surface re-points that
surface wherever the client likes.

That is a reason to expect no cycle, not a guarantee of termination, so the
renderer's depth bound stays. Six rules across two modules is exactly the kind
of conjunction that has now been corrected three times, and what it costs to be
wrong is a compositor that never paints again.

The tests split the same way, and should be read that way. At the protocol,
the server's tests drive the closing requests and see each refused or come to
nothing: a popup naming its own xdg_surface, a menu's surface taking a
toplevel, a second popup beside a live one, a menu destroyed under its
submenu, an edge to a destroyed wl_surface, a commit through a reissued
xdg_surface id, and the sixth-leg shape, which reverses an edge and leaves no
loop. No other request moves a popup edge: `xdg_popup.reposition` is version
3 and td advertises version 1, and the toplevel parent map that `set_parent`,
xdg-foreign and the portal manager write is a separate graph with its own
cycle refusal, which no popup walk follows. The scene's cycle test is not
evidence that a cycle is reachable: it calls `commit_popup` directly, below
the protocol, because that is the only way to hand the renderer one, and what
it proves is the bound.

Constraint adjustment, grabs and dismissal work as follows.
**Constraint adjustment** is acted on when the parent is visible and has
a placeable output: flip, slide and resize are applied in protocol order and
independently on each axis, against the output below td's bar expressed in the
parent's coordinates. A flip is retained only when it repairs that axis;
sliding moves as much of an oversized popup into the work area as possible;
and resize intersects as the last resort. Unknown bits remain inert
permissions. **Grabs** are recorded,
checked, and acted on: the topmost grabbing popup has the KEYBOARD, bounded as
below, and a press with none of the grabbing menus under it CLOSES them — td
takes the pixels down and sends `xdg_popup.popup_done`, rather than leaving a
client to notice for itself. td also dismisses a popup whose grab it will not
hold, which is the protocol's own answer to a denied grab rather than td
closing a menu on a user's behalf.
**Dismissal is signalled where td dismisses, and nowhere else.** Every popup a
take-down cascades over is sent `xdg_popup.popup_done`, deepest first — the
order the protocol makes a client destroy nested popups in, so a client that
destroys each one as it hears does not arrive at td's own
`not_the_topmost_popup` — for the popups a cascade reaches, which is the
qualification recorded further down. That order follows the CHAIN and not the
stacking, and the two really can disagree. The protocol requires a popup's
parent to be mapped before the popup itself; td does not police that, as
`get_popup` checks only for a role object, so a client that ignores the rule
can place a sub-submenu before the submenu it hangs off and leave a child
BELOW its own parent in the stack. Sorting the dismissal by stacking order —
which reads as the obvious way to spell "topmost first" — would then put a
parent ahead of its child and hand a client the very destroy order td refuses
— and it is exactly a client already ignoring the protocol that would get it.
Reversing the cascade cannot: it is breadth-first, so a parent's index is the
lower one whatever order the placements happened in, and whatever the client
did. That td does not enforce the mapping rule is a gap of its own, recorded
here rather than relied on.

What a recorded grab buys is the CHAIN, the answers a client can already
earn, the KEYBOARD, and the PRESS. The protocol lets a grabbing popup hang off
a toplevel or off another popup that grabbed, and nothing else, so one popup's
answer is the next one's precondition — which is why the flag is kept rather
than the request being dropped on the floor.

A PRESS with none of the grabbing menus under it closes them. "Outside" is a
question about the CHAIN and not about one rectangle: a grabbing menu survives
a press on itself or on anything hanging off it, so pressing a submenu is not
pressing outside the menu it hangs off — the alternative closes a menu as the
pointer reaches the item that opened it. Everything else in the seat's set
goes, deepest first, and a press on the bar, on a gap or on another window is
outside all of them.

The set asked here is the seat's UNFILTERED, where the keyboard's is bounded
by being drawn and by hanging off the focused window. The two questions differ
on purpose: those bounds say which menu the seat answers to, and this one says
which menus the client believes are open. A menu off screen holds no keyboard
and is still one a press ends, and leaving it recorded would leave a grab
nothing could reach.

The press itself is CONSUMED — filtered out before the pointer model sees it,
by the road a modal overlay already uses. Delivering it as well would close the
menu and click whatever the menu was covering, which is the one thing a toolkit
relies on not happening; the cost is that dismissing takes its own click, which
is what every other compositor does too. Only a press asks: motion must not
close a menu, and a release is owed to whoever took the press. Dropping the
press is safe because the model suppresses a release it matched no press to.

The work is SPLIT across two threads and WHERE the split falls is the
load-bearing part. Everything that decides a dismissal happens on the thread
that read the press: the grab is released, the pixels leave the scene, focus is
answered, the configure state machine is reset and the menu is recorded as
over. Only writing the event is the client's own seat thread.

The split has to fall there rather than one step earlier, and review found td
with it in the wrong place. A menu comes back by being COMMITTED again, so a
dismissal that dropped the pixels and left the record for the client's seat
thread leaves a gap: the client's own commit lands in it, paints the menu back,
and nothing takes it down a second time.

What closes it is the RUNTIME LOCK rather than the order of two lines. Every
commit path takes that lock to reach `commit_popup`, and the whole dismissal
runs inside one hold of it, so no commit can land between the pixels going and
the record being written. The seat thread holds no such lock, which is exactly
why the record could not stay there. Within the call the order is free, and the
cascade is recorded after the unmap because it is not known until then.

The COMMIT ITSELF is refused by the runtime, and it has to be. The shell reads
its configure gate at the top of `wl_surface.commit` and reaches the runtime
whole buffer copies later, so a commit that passed that gate honestly can
arrive after the press has taken the menu down — an ordinary repaint on the
motion just before the click is enough. Review found td's enforcement resting
on that gate, which is read too early to give it. So `commit_popup` refuses a
key it has recorded as over, under the same lock the dismissal ran in. The
client is not at fault and is not disconnected for it: it committed before it
could know, and it gets the menu back by destroying the popup and asking
again, which is what `popup_done` asked for.

For the runtime to do that it needs the client's own popup registrations, so it
holds a handle to each connected client's map. `dismissed` lives there and
nowhere else — the deciding thread writes it, the dispatch thread reads it, and
one copy cannot drift from a second. The dispatch thread is not an option for
any of it: a client that is sending nothing never reaches it.

Writing the event stays on the seat thread because ADDRESSING it needs those
registrations, and the delivery carries the xdg_popup as well as the surface so
that thread can prove the surface still wears the menu the press was about. An
id is not an identity: a client may destroy one popup and get the next in a
single buffer. The destroy path drops the registration BEFORE it retires the
id, and the seat thread holds the OUTBOUND lock across the lookup — the same
lock `wl_display.delete_id` goes out under — so while it holds, no id can be
retired, and a registration still naming this popup proves none has been.

Outbound before registrations, and never the other way. `Outbound::send` is a
blocking write on the client's own socket, so a client that stops reading holds
it for up to its write deadline (§3); the registrations are taken with the
RUNTIME lock held, by the dismissal above. A seat thread that held the
registrations inside that blocked write would park the input thread on them
while it holds the runtime lock, and every other client's input, commits and
repaints behind that — one quiet client stopping the compositor. Review built
that interleaving out of td's first two fixes taken together. The registrations are a leaf: nothing
is acquired while they are held.

The check is a WALK rather than a look at the parent. The rule reads one level
but is inductive: a popup is only a grabbing parent while the thing IT hangs
off can still hold a grab. Checking one level lets a menu whose window has
gone keep handing grabs to submenus opened under it afterwards, since neither
its own grab nor its role object goes away when its edge breaks. So the walk
runs up to a toplevel, and any popup on the way that has been DISMISSED, or
whose own edge is broken, ends it. It is bounded at the depth the renderer's
popup walk uses and for the same reason: the edge rules should make a cycle
impossible, but that is an argument across modules, and running out here says
the grab cannot be held.

Only ONE way to fail that walk is an error. The protocol names one for a popup
parent that took no explicit grab, and answers every other unholdable parent
with a dismissal — "if the parent is a grabbing popup which has already been
dismissed, this popup will be immediately dismissed", and "if the compositor
denies the grab, the popup will be immediately dismissed". td follows that
split: `invalid_popup_parent` for the ungrabbed parent, carried on the shell
object because `xdg_popup` has no code for it, and `popup_done` for a chain
that is dismissed, orphaned, or gone. Ending a connection where the protocol
says to close a menu would be td being stricter than the thing it implements,
and it would cost a client that destroyed its own window with a grab already
queued everything rather than one menu.

`invalid_grab` is the popup's own and only error, and is exactly "tried to
grab after being mapped". That is a fact about the popup's LIFE, not its state
now: the charge ledger is cleared on unmap, so a popup that mapped, took
itself down and then grabbed would slip past a check on what is mapped, and the
object keeps the fact instead. It is not the configure being answered, though
— a toolkit asks for the grab on the button press that opens the menu, long
before it has painted, and dating the refusal from the acknowledgement would
refuse every real menu. A fourth refusal is not the protocol's: the seat
argument must name a `wl_seat`, and an id that names something else is a plain
error, since xdg-shell gives no code for an argument of the wrong interface.

The SERIAL is read and not checked. It should name the input event that
justifies the grab, and td keeps no ledger of the INPUT-event serials it has
issued: `next_serial` mints and forgets, where the configure serials
`ConfigureTracker` holds are a different set for a different purpose.
Refusing what cannot be verified would reject every honest client, so the
argument is dropped and this is the gap — a client may quote any number.
Closing it means recording issued input serials with the events that carried
them and expiring them. That was triaged as worth doing "when a grab does
something", and a grab now does something, so the trigger has fired: an
unverifiable serial is the difference between a menu the operator opened and
one a client asserted. What keeps it from being a way to take the keyboard is
the focused-window bound below, not the serial — a client whose window is not
focused gets nothing whatever it quotes. The ledger is owed with the
dismissal path.

A dismissal is not permanent state. td supports painting a dismissed popup
back — the whole mapping dance after a take-down is for that — so the flag
that ends the walk is cleared when td configures the popup again. Keeping it
for the object's life would turn away a submenu opened under a menu that is up
again, for a take-down that is over.

A grab is recorded TWICE, and the two records answer different questions. The
shell keeps a flag on the popup object: whether this popup may be nested
under, which is what the walk above reads, and which outlives an unmap because
the object does. The scene keeps the SEAT's set: which mapped popup holds the
keyboard now, dropped wherever a MAPPING ends — the popup's own unmap, its
parent's, the cascade under either — and separately wherever the OBJECT or
its wl_surface is destroyed, including with the client. A menu that mapped and
then took itself down with a null attach therefore still answers the walk and
no longer holds the seat, and those are the two right answers rather than a
drift between them.

Those are two conditions rather than one because a grab is taken BEFORE the
first buffer, the protocol having refused one after. `grab`, a null attach and
an initial commit reach the unmap path with nothing ever mapped, and a first
draft dropped the grab there — deleting it before the menu had opened, which
review caught. The destroy roads carry it instead, and they are the ones that
have to: a wl_surface outlives its xdg_popup and may be given another, and a
destroyed surface's id is reusable once `delete_id` has been sent, so those
are the two moments a key can come back naming something else.

Dropping the seat's record with the popup is not hygiene. td supports painting
a dismissed menu back, and `invalid_grab` means a popup that has mapped can
never ask for another grab, so a second mapping is a menu that provably holds
none. A grab kept beside the popup rather than dropped with it would hand the
keyboard to exactly that menu.

**The topmost grabbing popup has the keyboard**, which is the protocol's rule
and not a preference: "the top most grabbing popup will always have keyboard
focus". Topmost is read off the scene's own stacking order, the same one the
paint and the hit test use, so the menu that has the keyboard is the menu
drawn over the others and the one a click lands on. A popup that grabbed and
has not mapped is not a candidate: the grab request must precede the first
buffer, and focusing pixels that do not exist would take the keyboard off the
window behind for a menu the operator cannot see.

Two bounds narrow "always", and both are DIVERGENCES from that word rather
than readings of it. They are stated here as such.

The first is that the menu must be on screen. A menu over a window on another
workspace, or behind a stacked sibling, is RETAINED rather than dismissed —
the paragraph on workspace switches below is the statement of that — so its
grab is still recorded, and one holding the keyboard there would leave the
window the operator is looking at unable to be typed into. Review argued the
protocol's alternative: dismiss the whole grab chain on a workspace switch and
send `popup_done`. That is the more faithful reading and td cannot take it
here, because td retains popups across a switch as a matter of policy already
and dismissing needs a path that landing did not build.

That path EXISTS now: the press above dismisses a chain, and a workspace switch
would use the same `dismiss_popups`. The blocker is gone and the divergence is
not — it is held open deliberately, as one gesture per landing. A switch is a
different question from a press about which menus it should end and whether a
retained non-grabbing popup should go with them, and it is owed its own tests
rather than a line folded into these. Recorded here so the next landing finds
the argument rather than the excuse.

The predicate is the drawn-ness one, in two halves. `popup_rect` resolves a
chain to a visible tile with every link abutting; `on_screen` then asks whether
the rectangle it resolved has a pixel inside the output and below the bar,
because `popup_rect` does not clip. Two shapes fail the second. A CHAIN does — a
TILED leaf is inset from the output by the gap, so a menu abutting one always
keeps a pixel, and it takes a menu at the edge with a submenu hung off the part
of it already outside. A popup on a FULLSCREEN window does too, which the
confirmation pass pointed out: that leaf is flush with the output on three sides
and with the bar on the fourth, which `on_screen` measures alike, so a single
menu abutting it has nowhere inside to land. It is NOT the same predicate as the
hit test, which also asks about the input region: a menu that takes no clicks
can still take keys, and should.

What the drawn check adds over the focus bound is narrower than the two cases
above suggest, and writing the bound down is what showed it. EVERY way a parent
hides is already under the focus bound. `Layout::focused` is the ACTIVE
workspace's focused leaf, so a parent on another workspace is not it. A GROUPED
container — stacked or tabbed alike, the two being one `run` — shows the leaf it
has focused, so a grouped-away parent is not it either, and cannot be made
focused without being shown. A leaf a sibling's fullscreen hides is not it
because the layout holds fullscreen and focus equal, and checks that it does.
The drawn check does its own work where the parent is focused and shown and the
MENU is what is not drawn: placed clear of its parent so no chain resolves, or
resolved and then clipped off the output.

The second bound is that the menu must hang off the FOCUSED window, and it is
the one that makes a grab safe to honour at all. Review demonstrated the
alternative against a first draft: a background client with any visible tile
called `grab`, mapped a one-pixel popup, and took every key the operator
typed. Nothing could get the keyboard back — the override beats click-to-focus
and `Super+arrow` alike, a grab suspends focus-follows-mouse, and no click
outside closes a menu yet — short of closing the offending window. Tying the
grab to the focused window leaves the menu of the window in use in charge,
which is the case the protocol is about, and gives the operator back the two
gestures they already have. The grab is not dropped when focus leaves, only
outranked; focusing that window again puts its menu back in charge.

Focus-follows-mouse is a way IN and not a way out, which the confirmation pass
drew out and which is a consequence of the suspension rather than a rule of
its own. The pointer crossing onto a background client's tile hands its
grabbing menu the seat; the grab then suspends the pointer, so moving off that
tile does not hand it back. `Super+arrow` and a click do. It is the reason the
recovery gestures matter and not only the bound that makes them work.

Reading the top off the stack also answers what happens when it goes, and for
a LINEAR chain answers it the way the protocol asks: "if the topmost grabbing
popup is destroyed, the grab will be returned to the parent of the popup, if
that parent previously had an explicit grab". A submenu closing hands the
keyboard back to the menu it hung off when that menu grabbed, and to the
window when it did not, because up one link and "whatever is left holding one"
are the same place.

They are not the same place in a BRANCH, which review pointed out and which is
the branch the paragraph below declines to refuse. With a grabbing menu A, a
grabbing child B, and a second grabbing child C mapped last, destroying C
returns the keyboard to B where the protocol names A. The stack answers "the
topmost grab left" and the protocol answers "up one link", and only a branch
tells them apart — a state the protocol's own parent rule reads as
disallowed.

Popups are in no layout, so this is an OVERRIDE rather than a focus the layout
could hold. `Layout::focused` goes on naming the window underneath for as long
as the menu is up, which is what the menu closing falls back to with no second
record to keep in step. A modal overlay is not consulted, because it never
was: the launcher and the cheat sheet stop keys at the input layer rather than
by moving focus, so a menu under one is focused exactly as the window under
one is, and hears no more than it does.

One thing the walk does NOT enforce is that the parent is the topmost grabbing
popup. The protocol requires the parent to be "an xdg_toplevel surface or
another xdg_popup with an explicit grab" and names no error for a second child
opened under a menu whose submenu already holds the top, so refusing one would
turn away a client the protocol permits. Review read the rule as demanding the
active top, and the strongest text for that reading is the sentence after it —
"if the parent is another xdg_popup it means that the popups are nested, with
this popup now being the topmost popup" — which describes what a grab MAKES
true rather than naming a fault when it is not. The seat has an ordered answer
now, so the consequence is no longer abstract: a client that opens such a
branch gets the keyboard on whichever branch it mapped LAST, and the sibling
that was up first keeps none. That is deterministic and it is not what a
branching client means; the reading that would have refused the second grab is
recorded here rather than acted on.

Signalling is only HALF of a dismissal, and the protocol puts both halves in
one sentence: "a popup_done event will be sent out, and at the same time the
surface will be unmapped". So a popup td tells is also unmapped — its
configure tracker is reset, and a newly-unmapped surface "must perform the
initial commit again before attaching a buffer". Without that the event is
ADVICE. A client that misses `popup_done` and repaints on its next frame gets
its menu straight back, which is exactly the client a dismissal is written
for; with it, the repaint is `unconfigured_buffer` and the client is
disconnected. That is the harsher answer and the one the protocol names.

The two halves are ONE call rather than an event sent here and a state change
made there, because a caller reaching for only one of them would leave a
client told its menu was gone by a compositor still willing to show it — and
which half you got would depend on which helper was nearest.

Saying `unconfigured_buffer` on the WIRE took a fix of its own, and the gap
predates the dismissal that made it matter: the pre-configure attach returned
a plain error, so it went out as the generic implementation code against the
wl_surface whose commit raised it. A code is read against the INTERFACE of the
object it arrives on, and 3 on a wl_surface is `invalid_offset` — which is
about the x and y of `wl_surface.attach`, so a client would have been told it
passed a bad offset in a request that carries none. (`invalid_size` is 2 and
a different error; naming it here was this paragraph's own slip.) The
refusal now names the xdg_surface and carries the xdg_surface's own code, the
same override the decoration errors take and for the same reason.

BOTH refusals, because the protocol gives them one code between them. td
checks twice — a buffer attached before the configure was sent, and one
attached before it was acknowledged — and "the client must acknowledge it and
is then allowed to attach a buffer" makes the second an unconfigured surface
exactly as the first is. Fixing one and leaving the other would have made the
code a property of which check happened to fire. Both reach every
pre-configure attach and not only a repainted menu, so this is a conformance
fix riding along rather than the point of the landing.

Re-mapping raises one question in two halves — what should td answer a
re-map's initial commit WITH? — and both halves are answered below.

Where the parent is LIVE the re-map is legal, and what it gets is the
`xdg_surface.configure` ALONE. The popup's own configure is sent once per
popup OBJECT, because "for version 2 or older, the configure event for an
xdg_popup is only ever sent once for the initial configuration" and td
advertises `xdg_wm_base` version 1; repeated role configures begin at version
3 with `set_reactive` and `reposition`, neither of which td has. The
xdg_surface half is still owed, since it carries the serial the client must
acknowledge before attaching — drop both and a re-map has nothing to ack and
no way back on screen.

What the client gives up is a fresh POSITION, and on version 1 that is not
td's to give: the placement was resolved for the initial configure and this
version has no event that may revise it. The flag sits on the popup object
rather than
beside the dismissal deliberately. A client's own null attach unmaps the same
tracker and has done since before td dismissed anything, so a fix hung off
dismissal would have left the older route — the one a toolkit reaches without
ignoring any event — still placing a popup twice.

Where the parent is GONE the answer is a DISMISSAL rather than a configure.
Nothing can resolve a position for that popup again, so configuring it would
ask the client to acknowledge a serial and paint a buffer the commit path is
then obliged to refund — work solicited for an outcome td has already decided.
`popup_done` is what td sends instead, at the first moment it knows: the
protocol has no error code for "not placeable", and this is precisely what
that event means. It goes out through the same take-down every dismissal
uses, so the submenus the scene is holding come down first and their pixels
are refunded — a menu is not left up over a parent td has just disowned.

What that take-down reaches is the PLACED submenus, and the gap between that
and the object graph is recorded rather than closed here. A submenu that
exists as an `xdg_popup` but has committed no buffer is in no placement, so
no cascade tells it — while `not_the_topmost_popup` is raised off the live
parent edges, which do include it. A client told its menu is gone, doing what
the protocol asks and destroying that popup, is then refused for a submenu it
was never told about. This is not new and not this path's: the window-destroy
cascade has the same hole and predates it, which is why the claim above about
a client never arriving at td's own `not_the_topmost_popup` holds only for
the placed subset. Closing it means walking the parent edges for dismissal
rather than the scene, at every dismissal site at once, and that is its own
landing.

A client that ignores the event and attaches anyway meets
`unconfigured_buffer`, but NOT because this dismissal unmapped anything.
Reaching it took the surface being unconfigured already, which is the same
condition the refusal tests; the tracker reset inside the dismissal has
nothing left to clear here and no test can see it. The reset earns its place
on the paths that reach it with a configure outstanding, and the pairing is
what keeps a dismissal one act rather than two. What this path changes is
only that the client was told.

This DIVERGES from xdg_surface's own words, and the divergence is deliberate.
That description is unconditional — a client "must perform an initial commit
without any buffer attached" and the compositor "will reply with initial
wl_surface state ... followed by an xdg_surface.configure event" — and here td
replies with a dismissal and no configure. Sending the configure anyway would
be conformant to the letter and dishonest: it promises a placement td has
already resolved never to make. The risk raised against it is a toolkit that
blocks in a roundtrip on the first popup configure and never wakes. The events
share ONE queue, which is most of the answer: a client waiting out a roundtrip
dispatches whatever arrives in it, and the dismissal is in it. Hanging takes a
client that receives `popup_done`, does nothing with it, and keeps waiting —
which is a client that hangs on any compositor that dismisses a popup it has
not configured, and the spec permits that on a denied grab. The alternative,
configuring and then dismissing at once, was weighed and declined: the
configure would carry a placement measured against a parent that no longer
exists, which is a worse thing to say than nothing. If a real toolkit is found
to hang here, that alternative is the answer, and adopting it costs one send.

The dismissal does NOT short-circuit the rest of the commit, and that is the
part worth writing down: a client asks for a frame callback and commits in one
breath, so the request is already in the buffer when td decides to turn the
popup away. Returning early there would leave a `done` that never arrives —
a client blocked in its own frame loop, which is a worse failure than the menu
not opening and one with nothing on the wire to explain it.

What this does NOT reach is the buffer commit of a popup that was configured
and acknowledged while its parent was still alive and orphaned afterwards.
That one is declined and refunded where it always was, because the invitation
it is answering was legitimate when it was issued. It is also the only
remaining way into that arm: a popup that got as far as being MAPPED has its
tracker reset by the cascade, so its next attach meets one of the two
pre-configure refusals above rather than the orphan check.

The surface NAMED gets nothing: its client took it down and is not owed an
event saying so. One take-down is not a cascade at all and is signalled
separately — a popup still unmapped when its window went was never in the
scene to be cascaded over, so it is told at its own next step, whichever that
turns out to be. A popup already configured and acknowledged is told when it
commits the buffer it was preparing: td declines the menu and says so there.
One that has not made its initial commit yet is told at that commit, which is
earlier and asks it to paint nothing. Without either a client waits on a menu
td discarded in silence. Both are the same call, so the popup is unmapped as a
cascade's are, and a client that simply re-attaches on a timer is refused
instead of being refunded round after round. Not one that repeats the whole
mapping dance, though: that is legal every time and answered every time. What
it is answered WITH is the dismissal rather than a configure, since the parent
is still gone — so no buffer is ever invited, and the round costs a commit and
an event rather than a paint. It is unbounded in rounds: a dismissal with no
configure outstanding retires nothing, so the tracker's ceiling stays out of
reach and leaving the loop is the client's to decide. The dismissal makes the
cheap loop illegal, not the expensive one. What remains is that td closes no
menu because a user clicked elsewhere, which is the grab bullet above rather
than this one — the dismissal it does make there is the protocol's answer to a
grab td will not hold, not a take-down of its own choosing. A workspace switch
is not a dismissal either and correctly sends nothing — a menu on a workspace
that is not showing is RETAINED rather than taken down, so it is still the
client's and reappears on return, which is a different thing from the client
being told it closed. A window hidden in a stacked container is the same case
for the same reason: the placement stops being visible and the menu is not
dropped. **Reposition** is version 3 and out of reach at the `xdg_wm_base`
version td advertises. td also refuses a NULL parent, which the protocol
permits only so that another protocol may supply one before the first commit:
td implements no such protocol, so a popup that arrived that way could never
be placed at all. A zero-area anchor rectangle IS accepted, against the
protocol's "non-zero anchor rectangle": it names a point perfectly well, and
disconnecting a client over a rule with a defined answer is the worse reading.

An error is posted against an OBJECT, so an error whose code belongs to another
interface has to name that interface's object. Five codes are `xdg_wm_base`'s
and only `defunct_surfaces` is raised from a request that arrives at one:
`invalid_popup_parent`, `invalid_positioner` and `role` arrive at an
xdg_surface, where 3 and 5 are `unconfigured_buffer` and `invalid_size`, and
`not_the_topmost_popup` arrives at an xdg_popup, whose only code is
`invalid_grab`. Each xdg_surface therefore carries the shell object it was made
by, and `defunct_surfaces` needs no override at all.

The original boot profile started one `td-term` toplevel and reached a
`td-ui-demo` toplevel from the launcher; the current Firefox profile retains
the conformance below only as lower-level protocol coverage. The demo
discovers and binds
globals rather than depending on registry names, binds the version-5-or-newer
seat, and completes the initial XDG configure/ack handshake. It accepts only a
seat with both keyboard and pointer capabilities, requests those devices only
after receiving that capability event, and verifies the keymap descriptor
byte-for-byte against td's pinned map before becoming ready. It uses 512x320
only for the first client-selected buffer. Once mapped, it acknowledges the
compositor's nonzero tile configure, regenerates its dependency-free software
pattern at that exact size, and replaces its XRGB8888 wl_shm buffer. Later
layout configures do the same. Dynamic wl_shm pool, buffer, and frame-callback
ids are reused only after
wl_display.delete_id. A zero width or height in a third-party compositor's
configure independently keeps the demo's current or default dimension, as the
XDG protocol requires. A bare xdg_surface.configure reuses the last applied
toplevel size and states.

The demo exposes its mode-0600 readiness socket and prints
`TD-UI-CLIENT-READY` only after the tile-sized replacement receives both
wl_buffer release and its frame callback and its seat and keymap are ready.
The client has no toolkit. Its pure UI model tracks keyboard focus, held and
last keys, modifier masks, pointer focus and 24.8 coordinates, and held
buttons. A built-in 5x7 bitmap font paints that state without a font library.
Keyboard events update the model individually. Pointer events are bounded and
applied transactionally only at `wl_pointer.frame`, so an incomplete frame is
never rendered. An evdev report retains at most 64 button transitions.
Pointer routing can add at most an initial motion plus one leave and enter
when an implicit grab ends, and one axis event per axis, so the composed
maximum is 69 events per frame and that is what the client accepts. Its own
model queues at most 67 of them: an axis is validated and consumed where it
arrives rather than joining the pending list, because the demo has nothing to
scroll. So the guard it enforces moved with the routing bound while what it can
actually hold did not, leaving it two looser than tight — noted rather than
tightened, since the constant is the one the SERVER may compose and a second
one meaning "what the demo queues" would be a number nothing checks.
At most one input-driven replacement is in flight; further
updates coalesce into the latest model revision until both buffer release and
frame completion arrive. Configure-driven replacement retains the existing
XDG behavior. The presentation handshake has a 20-second absolute deadline,
shorter than the supervisor's 30-second readiness deadline, so a stalled
compositor makes the client exit and permits `restart=always` to retry.

The launcher is a compositor-owned overlay, so opening it never depends on an
already-running client. In authority mode its entries are table-driven
(td-software/DESIGN.md §5): fixed entries first, a terminal entry that starts a
`td-term`, Software, the desktop programs and an explicit close entry, and
after them each application of the image's launcher table,
`/etc/td-launcher.tsv` (`applications/architecture.md#the-launcher`),
that root's installed set says is installed, sorted by display name and
labelled with it uppercased, its search text the display name, the row's
terms and the registry name. The desktop programs are system tools the
image ships beside the terminal: Software, Task Manager, Sound, Sound Recorder, Text
Editor, Photos, Code Review, Settings, Disk Usage and Coding Agent issue
fixed private requests 22, 07, 30, 35, 08, 09, 0a, 34, 0b and 0c, and run with the
human credentials described in td-authd/DESIGN.md (the task manager with
its system PID view). No request carries a path; Code Review's fixed
`--choose-repo`, added by the authority, has td-review ask which
repository, for the reason td-authd/DESIGN.md gives. Settings opens
`td-settings` without arguments. Searching for the forge builder also
finds Settings. Password Notebook,
last of them, issues the secret session's request 28 instead, and root
starts td-pass and its vault service itself (td-pass/DESIGN.md, "Trusted
td backend"); its `a8 01`, that root could not open one, is reported
only on standard error, as a refused desktop program is, and root's log
says why. A press the authority worker takes in the turn a session lock
revoked the notebook is dropped, so no window opens behind the lock.
With the notebook already open the entry starts nothing and raises no
window. The card has no update entry: an application updates only from
td-software (td-software/DESIGN.md §7), and `--update-application` and
private request `0e` are retired with the row. A filter that matches no
other entry but an application root says is not installed shows one row,
`INSTALL` and its uppercase display name, the first such by display
name, its search text the application's with `install`, which asks root
for td-software opened at that application (`22` and its registry name).
The compositor reports a refused Install request only on its standard
error. Direct development mode shows a terminal entry, an input-monitor
entry that starts `td-ui-demo`, and close; it hides the table and the
desktop programs and refuses their requests, and there the programs run
directly on the user's Wayland session. The terminal is FIRST, so it is
what an unfiltered Enter opens. The card shows a window of at most
eleven rows, which a full card holds and
`the_window_fits_and_every_entry_is_reachable` states, over every match:
the window follows the selection, so the keyboard reaches every entry,
as the filter does; the same test holds a table of 256 applications
reachable by selection, by a press where its row is shown, and by its
name. Each entry owns a label, lowercase search terms, and a typed
launch request; a table application's request names its position in the
card's order, which the runtime turns back into its registry name. The
pure launcher model stores a bounded 64-byte ASCII filter, requires
every whitespace-separated term to occur in an entry's search text, and
resets selection to the first match after an edit. An empty result is
explicit and Enter leaves it open; Backspace can recover it. Opening
clears the previous filter. The pointer reaches the same model: while
the overlay is up the adapter withholds every press from the runtime's
report, as it always has, and asks the runtime what a LEFT one meant on
the card; other buttons ask nothing. The press is the device's own
transition in that report, never the seat's, since a withheld press
never reaches the forwarded set and another device's release could
otherwise read as one. A press in a row's highlight area is
`Choose(row)`, a position in the window of the FILTERED list that
selects and activates it exactly as Enter would; a press off the card is
Close; the title, the filter line and the air between rows ask nothing.
The paint and the hit test share one card and row geometry and one
window, so a click lands on the row it was drawn over. A row is on the
card only when its whole label fits, so on a short output a row the card
cut off is not drawn and the pointer cannot choose it, even where a
sliver of its highlight area would remain; the window moves so the
selection is always a row that is drawn. While the overlay is open, all
non-modifier keys are consumed by the compositor, and modified keys that
are not launcher commands do not become text. Activation with a match
closes the overlay before native process creation or application surface
activation; activation with no matches keeps both the overlay and input
capture active. The input adapter updates its capture state from the
model's post-action visibility instead of guessing which action opened
or closed it. It never enables capture before a successful open. An
overlay action is transactional with its framebuffer paint: a failed
paint restores the complete prior launcher model, so another input
device cannot observe model state with stale capture. In direct mode the
compositor requires an explicit absolute `--terminal-client` and an
absolute `--launcher-client` for `td-ui-demo`; the authority's card
takes no client and reads the launcher table instead. The table is the
builder's and immutable, read once at startup in the builder's bounds (1
MiB, 256 rows of four fields, display names of at most 128 bytes, at
most 32 terms of 64 bytes, app ids of 1 to 128 ASCII letters, digits,
`.`, `_` and `-`, no name or app id twice); a missing or malformed table
ends the start, as a malformed bus application policy does, and a row
whose name is outside the registry grammar every request names
applications in is left off the card, since no request could start it.
Root's installed set (td-authd/DESIGN.md, request `23`) is asked when
the authority connects, each time the card opens, when an application
operation has started and when a control `launch` is refused or finds no
settled answer, and again each second while root says a row may change
or could not read its registry; the sampler's one-second tick brings a
new answer to the card. Before the first answer no table application is
shown; a live boot's answer shows none and offers no Install row. An
answer naming anything outside the table ends the generation. The
supervised service owns the application instance, started on request or
under the oracle's token
(`applications/updates.md#flathub-applications`): an application's entry
activates a mapped toplevel whose own app id is its table row's,
switching workspaces and leaving an unrelated fullscreen view if
necessary. Any client may claim an app id, so this is a window to raise,
not a proof of who drew it. It never starts another process: with no
mapped surface it asks the authority (request `0d` and the name) to have
root start the application's supervised unit, which td-svc answers as
already running if it is, and reports a refusal. An open-with card's
pick is the one start that asks whatever is mapped ("Open with"). The
bar shows that launch until a window with its app id maps or the start
fails (the
strip's LAUNCH cell above), and the card asks once per launch of an
application; a launch of another application takes the cell. The image
has no `/bin/<application>` route
(`applications/architecture.md#the-launcher`), and there is no single-instance
lock. Direct `td-ui-demo` and `td-term` requests select their
program and take the same two run flags. The compositor derives a unique
readiness-socket name beside the socket and passes both paths as literal
argv values without a shell. It reaps exited native children before each
launch and retains at most as many live launched clients as may connect. A
native launch that fails is logged and said on the bar, and neither it nor a
reap failure terminates the evdev reader.
Application activation is a scene mutation, so its paint or focus
failure propagates like any other input-driven scene failure. Reaping
also removes a dead child's private readiness socket and reports any
path that cannot be safely removed. Opening the modal overlay
immediately withdraws ungrabbed pointer focus; closing it immediately
restores focus under the stationary cursor. An existing implicit grab
remains routed through the overlay until release, but unmapping its
surface clears the grab and sends leave before object deletion. If the
compositor exits while a launched child is still live, its readiness
socket may remain until logout clears the runtime-directory tmpfs. Names
carry the compositor pid, so that residual path cannot block a later
compositor.

Between the terminal and the other fixed entries are the person's own, from
`~/.config/td-launcher` (`td-term/DESIGN.md`, "Own launcher entries"), in
that file's order. Each row reads `YOURS:` and its name, whatever the name is,
so none passes for a program of td's or for an installed application, and
`yours` finds them all. If a line of the file is wrong, one more row,
`YOURS: LINE N IS WRONG`, names the first; it also stands alone when a
filter matches nothing else, since the name typed may be the one on that
line. For a file that cannot be read the row says so, and the names known
before stay. Choosing it opens a terminal that lists every wrong line and
why. Without a file the card has no such row. A choice is kept as the name,
not as a position, so a listing that arrives in between cannot change which
entry is meant. The desktop viewer's card and the direct development card show
none of these rows, and a locked session opens no card.

The application-window observer is an oracle's readiness check, apart from the
card: it is optional in either mode, and configured by the paired
`--application-ready-socket`, `--application-app-id`, and
`--application-content-rgb-a`/`--application-content-rgb-b` arguments.
The authority service supplies these arguments on every boot. Only
the exact `td.autotest=1` word in the bounded command line read for
dmabuf selection enables its observer. On ordinary boots the service
opens no probe socket and scans no Firefox buffers for test colors.
A development run without the authority can opt in with the arguments
alone. The socket path must be an absolute
path whose resolved parent and final name differ from the Wayland
socket, so the ordinary compositor listener cannot answer its probe before a
window exists. Both resolved endpoints are retained after validation rather
than following a mutable parent symlink again. The expected id is at most 128
ASCII letters, digits, dots, underscores, or hyphens, keeping the diagnostic
one unambiguous field. Each distinct RGB is exactly six lowercase hexadecimal
digits. App-id matches, buffer scans and accepted-content messages share one
eight-line diagnostic budget, so repeated foreign role churn or repaint
failure cannot grow the compositor's serial output without bound.
A bare app-id match would say only that browser chrome painted, so readiness
also requires a newly committed buffer on that candidate or in its bounded
active subsurface tree to contain at least 4,096 exact pixels of the first
expected color in its left half and 4,096 of the second in its right half.
XRGB pixels are opaque by definition; ARGB pixels count only at alpha 255.
Requiring both uncommon colors in their prescribed halves of one buffer
distinguishes the fixed two-panel document from Firefox's ordinary chrome,
default/error pages and single-color toplevel startup frame. Attribution walks
the scene's active subsurface edges only while every surface from the content
leaf through the app-id-bearing root remains mapped; an absent, detached or
over-depth link is not evidence. The scan examines at most the first 1,048,576
four-byte pixels, bounding work even at the largest accepted surface size. A
compound parent/subsurface commit revalidates the exact fully mapped chain,
counts and current pixels after every cached child update. After its complete
paint settles successfully, the observer rerenders with only the qualifying
surface omitted and requires both colors to have reached the compositor's
rendered output from that surface at the same minimum counts before it
publishes. A hidden, clipped, unstacked, occluded, failed or superseded
observation therefore leaves readiness unpublished. Unrelated surfaces with
the same colors cannot contribute to those counts. The comparison frame is
allocated fallibly on first qualifying evidence, reused thereafter and bounded
by the framebuffer's separate 256 MiB stride-padded ceiling.

Firefox can commit a child before the synchronized commit that activates its
subsurface edge. Until publication, the observer therefore retains the latest
two bounded color counts for each surface owned by a client with a candidate
toplevel. A changed association or newly mapped chain member revalidates every
retained surface whose possibly nested, fully mapped active chain now reaches
that candidate before using the stored counts. Both scheduling and final
compound settlement require every chain member to remain mapped. The ordinary
per-client object ceiling bounds this map;
detaching or destroying a subsurface, destroying its toplevel role or surface,
unmapping it with a null buffer, changing the candidate identity, and client
teardown remove the matching observations so object-id reuse cannot inherit
evidence. Final compound-settlement revalidation separately prevents a
scheduled observation from surviving a later detach or buffer replacement in
the same parent commit.

The readiness answer is one newline-terminated structured line carrying the
app id, one random compositor-process generation, both RGB values, both
bounded matching-pixel counts and that
connection's monotonic high-water counts for objects, retained shm pools and
bytes, frame callbacks, synchronized commit caches, deferred events and bytes,
and copied surface bytes AND buffers, which are separate high-waters because a
charge is two quantities and a pair taken together would report neither.
`probe-application` requires the expected app id and colors, exact field
order, no trailing data, the minimum and maximum sentinel-pixel counts, at
least one object/pool/shm byte/copied byte/copied buffer, and each resource's
absolute ceiling before it reproduces the line. For copied pixels that is
2 GiB, the most a picture budget is. Matching surface
keys remain after the one-shot publication so launcher activation can reuse
the service-owned window; role, surface and client teardown remove them and their
telemetry registration. `probe-application SOCKET ID RGB-A RGB-B` connects and
reads against one five-second absolute deadline, then reproduces the structured
line; its `--quiet` form
applies the same validation for supervisor readiness without putting a second
evidence record on the console. The published answer is also latched to that
exact Wayland client connection, and carries a random generation for this
compositor process. Client teardown clears the latch, so a later probe receives
no stale first-frame answer even if a new client asserts the same app id. The
five-minute Firefox td-vmm soak compares the complete record before and after its
navigation loop: generation equality closes compositor restart, while the live
latch closes original-client departure. The held Marionette session and stable
process and bus identities independently cover those connections.

The same configured observer has a second one-shot output for client-cursor
evidence. It remains gated on successful content publication, then accepts
only the cursor image currently selected for drawing by the exact client whose
rendered content satisfied that publication. A second client with the same
app id is still a launcher candidate, but cannot complete another connection's
proof. Retained cursor buffers which are not selected, the fallback cross, a
null cursor, and another client's image cannot satisfy it.
Publication follows the repaint that selected or committed the image, or,
on the KMS cursor plane, the completion of the commit that shows it, and
emits exactly one bounded
`TD-APPLICATION-CURSOR-READY app-id=ID width=N height=N` line from a separate
publisher thread, so stdout I/O never occurs under the runtime lock. The
system-image oracle requires that line alongside Firefox's own staged physical
input assertions; ordinary compositor operation does not consume it.

A publisher failure exits the compositor for its existing `restart=always`
supervisor to reconstruct the one-shot observer; losing stdout after the
socket is live reports an error but does not retract readiness.

The one supported output owns workspaces 1 through 9. Each workspace owns an
n-ary split tree whose leaves are mapped XDG toplevels. A new toplevel is
inserted after the focused leaf, in the container that DIRECTLY holds it,
and becomes focused. Directly, rather than in the nearest ancestor running
some chosen way: same-axis nesting is reachable — a drop can leave a
container holding one child, and the collapse lifts it into a parent that
may run the same way — and an ancestor taking the insert would put the new
window beside its neighbour's container instead of in it, which for a
grouped container means outside the run on screen. There is no separately
selected axis to insert along:
`Super+v`/`Super+h` name a PRESENTATION now, so the only axis a new window
could join by is its neighbour's, and joining an existing column or row is
what "open it next to this one" means. `Super+Shift+Arrow` is how a window
leaves the container it landed in, making the perpendicular one where none
runs that way. Directional focus chooses the closest cross-axis-aligned tile
with a stable surface-key tie break. Directional move swaps two leaves while
focus stays with the moved toplevel. Unmapping a leaf collapses one-child
containers. A transient buffer detach remembers the toplevel's workspace and
reinserts it there on remap; destroying its wl_surface or disconnecting the
client forgets that assignment. A new mapping exits fullscreen so focus never
points behind a fullscreen tile.

Geometry uses a fixed outer and inner gap and divides remainders from the
first child onward. The gap is exactly one border wide, 2 pixels, as sway's
default frame is: a border is drawn OUTSIDE its tile and into the gap, so
around split tiles the output's edge is all frame and two neighbours share
one divider rather than being separated by dead space. A grouped container
is the exception: its frame wraps the client area alone (below), so the gap
beside and above its run of bands stays background. The border pass paints
unfocused frames before the focused one, so the focused colour takes every
divider it shares. Undersized splits reserve a pixel for as many children as
the axis can show before budgeting gaps, and zero-area tiles draw neither
decoration nor client pixels. Borders are composed before all client buffers
so overlapping decorations cannot overwrite a neighboring client. These
rules make every result stable for odd and undersized output dimensions.
The runtime publishes changed view snapshots through a capacity-one wakeup
per client. The runtime computes and indexes one immutable snapshot per layout
change; workers clone its shared handle rather than rebuilding it. A pending
wakeup represents the latest snapshot rather than a queue of intermediate
layouts. The client's configure worker converts that snapshot into nonzero
xdg_toplevel sizes and the fullscreen and activated states, followed by an
xdg_surface serial. Every mapped leaf carries the tile size from its home
workspace, including when hidden, so the first coalesced post-map snapshot
cannot lose its configure. Hidden views lose active states. An observed unmap
clears the last layout state without emitting an event. Repeated states are
deduplicated.

Clients may acknowledge any known outstanding serial; that acknowledgement
also supersedes every older serial. Attaching the first buffer remains blocked
until the initial serial is acknowledged, while later unacknowledged layout
configures leave the previous copied buffer visible and clipped. This avoids
freezing a client during resize without accepting an unknown ACK. Once 32
serials are outstanding, newer states remain implicit in the latest runtime
snapshot. An ACK wakes the worker to send that latest state after space opens.
A null buffer that unmaps a mapped surface resets the initial handshake, so a
remap needs another null-buffer or empty commit, initial configure, and ACK. A
null attach on an already-unmapped surface is itself a valid initial commit.
Configures still in flight at the mapped-to-unmapped transition remain
acknowledgeable until the new initial serial is acknowledged; they cannot
authorize a buffer in the new mapping generation.
`xdg_toplevel.set_title` is RETAINED, keyed by surface: it is what names a
window, and a client MAY send it once, before its first buffer, and never
again — some resend on every tab or directory change, but a compositor cannot
ask, so one that drops a title may never see another. The scene retains at
most 256 characters per title or app id, preserving UTF-8 boundaries.
Empty text clears the entry. App ids identify windows for the control
channel, independently of their displayed titles.

The server borrows both strings from the request. The scene stores each
kind in surface-key order, so the first match among duplicate app ids is
stable. A rename reuses the existing text buffer when it fits. The runtime
reserves space for a new observer candidate, text and table entry before
publishing a change. A refusal preserves the previous values until client
teardown. After releasing the runtime lock the server attempts a
`wl_display.error` with `no_memory` and disconnects only that client.

When the compositor has an expected application id and a readiness socket,
it compares the complete wire id, including any suffix beyond the retained
prefix. A matching surface key is held until the
configured application's first successfully painted mapped toplevel wakes a
capacity-one channel. A dedicated thread publishes a session-admitted socket;
before that commit the path does not exist. The match must precede the commit;
a later app id cannot bless a mapped scene whose framebuffer paint may have
failed. Replacing an id before mapping clears the candidate. The socket is
boot evidence, not application identity: app ids are client assertions, and
the image's authenticated launch and sole selected application provide the
attribution around this behavioral observation. A changed title on a
mapped window requests a repaint. An unchanged title or a title set
before mapping needs no extra paint.

A title's lifetime is its xdg_toplevel OBJECT's, not its mapped pixels'. It
survives every unmap, because a null-buffer attach is both the transient unmap
AND the opening of the initial handshake, so dropping it there would lose the
name of a window before its first buffer ever arrived. It is dropped when the
toplevel is destroyed, when the wl_surface is, and with the client. The app id
has exactly this lifetime, dropped by the same three teardowns in the same
places: a toplevel created next on the same `wl_surface` must not inherit the
dead one's name, which matters more for the field a caller ADDRESSES windows
by than for the one it only reads. An input
region can be dropped with the pixels only because the client re-supplies one
on every commit; nothing re-supplies a title.

`Super+q` is the one event td sends a toplevel that no layout change
explains: `xdg_toplevel.close`, the protocol's polite request. The runtime
chooses the window when the key arrives — the portal's modal dialog while
one is up, otherwise the focused tile's topmost mapped child dialog or the
tile itself, which in a tabbed or stacked group is the visible member and
in fullscreen the fullscreen window — and queues it per client by
wl_surface; the client's configure worker sends it after that wake's
configures. Repeats before the worker runs are one event. A destroyed
toplevel or a departed client takes its queued close with it, and the
worker takes the queue with the client's toplevel registrations held, so
the event reaches the toplevel the surface wore at the key or nothing: one
created later on the same surface is never sent it. A grabbing menu is not
a window and does not move the target; the menu goes with its window.
Nothing is asked behind an overlay (the overlay owns the key first), on
the attention screen or the lock surface (neither runs an ordinary
binding, and `Runtime::close_focused` refuses a private screen itself),
or while a resume withholds input.

In the paired desktop, physical Super+Shift+Q asks the session authority to
stop the focused application. The public Wayland connection supplies its kernel
peer identity. The compositor pins the process directory at admission and sends
the PID, directory inode and optional deployment application name. Private
surfaces, the portal dialog, lock and attention screens have no target. Root
routes native peers to the human account and registered applications to
their current supervised instance.

The compositor never signals a process, and a client that does not answer
keeps its window: what a close means is the client's. td-ui hands it to its
handler as `Input::Close` (td-ui/DESIGN.md), so each td program decides,
and may ask about unsaved work; td-term closes at once while its shell is
idle and asks first while a job runs (td-term/DESIGN.md §4), and once
closed it ends with status zero in either profile and its child hears the
hangup; the session's own terminal unit's supervisor restarts it. The
headless input
grant may send the chord, since asking is no more than typing into the
window, which that grant already can. The control channel has no request
for it: its vocabulary is the layout's (section 15), and a close is not.

Every tile that carries decoration has a title band across its top, 20
pixels tall, holding the retained title in one row of text cells ("Chrome
text"). A tile is therefore a band and the client's own area beneath it, and
a PLACEMENT carries both as separate rectangles: the layout decides where
each goes, and the band's height is passed in beside the gap rather than
known there, because how tall a band is belongs to whatever draws one. Two
rectangles rather than one derived from the other because the two need not
touch — a grouped container puts its children's bands in a run at its top
and gives the content below all of them.

The client rectangle is what the blit covers, what the pointer hit test asks
about, and what is published to clients, and the CARVE that separates it from
the band happens in exactly one place, for the reason the status bar's offset
has one place: two of them disagreeing is a click landing somewhere other than
where it looks. The fullscreen arrangement then overrides that rect outright,
in the two places that build one, and zeroes the band with it. The band
and the client PARTITION the tile — the band is taken first, clipped to a tile
too short to hold one, and the client is what is left — so a short tile is all
band and no client rather than the two overlapping. The BORDER wraps the two
together, since one around the client area alone would leave a window's own
title bar outside its own frame. A STACKED leaf is the exception and the
placement SAYS which it is rather than being measured: the run's last band
abuts the content exactly as an ordinary band does, so adjacency cannot tell
the two apart, and joining it would draw that leaf's border one border above
its own band — over the band before it — and only when the last of a stack is
shown. A stack's frame is therefore the client area alone. A leaf its
WORKSPACE presents is NOT that exception, whichever of the three the workspace
is in: it is in no run, nothing sits above its band, and the frame wraps the
two as an ordinary tile's does.

The band takes the focused or unfocused colour with the border, in its own
pair rather than the border's, and its text is clipped to itself so an
overlong title cannot reach a neighbour. A window with no title gets a bare
band and no placeholder: the band is what says the window is there, and
inventing a name for it would put a word on screen no client chose. A click
anywhere in a band therefore reaches no client — the hit test knows only the
client area — which is the seam a drag handle needs.

A client may ask for FULLSCREEN itself, with `xdg_toplevel.set_fullscreen`
(a video player's fullscreen button), and leave it with `unset_fullscreen`.

- **Who may enter.** Only the focused window of the workspace in view, the
  one the person is using. A window on a hidden workspace is not found
  fullscreen later.
- **Who may leave.** Only the fullscreen window, including a fullscreen the
  person chose with `Super+Shift+f`.
- **When nothing changes.** Behind an overlay, on the attention or lock
  screen, while a resume withholds input, and for a window not yet mapped:
  a client that asks before its first buffer maps tiled.
- **Every request is answered.** Honoured or declined, a mapped window
  gets an `xdg_surface.configure`, as xdg-shell requires; a client
  finishing a fullscreen transition waits on it. A declined request is not
  a protocol error. The optional output is ignored, since td drives one.
- **What it does not protect against.** This keeps benign background
  requests from rearranging the screen. It is not a boundary against a
  hostile client, which can map a new toplevel (mapping focuses it) and
  then ask. What bounds such a client is that fullscreen never covers the
  status bar's rows, the attention and lock screens refuse it, and
  `Super+Shift+f` always leaves.

The interactive requests, `show_window_menu`, `move` and `resize`, are
ignored: the seat, the edges and the message length are checked, a
malformed request is a protocol error, and nothing else happens. The
tiling layout keeps the pointer. A toolkit that draws its own title bar
sends them on an ordinary drag or right click, and version 1 of
`xdg_wm_base` has no event that would tell it not to.

FULLSCREEN is undecorated: a window with a band across the top of it is not
fullscreen, so a fullscreen leaf's band has zero height and its client area is
the whole arrangement. That is decided where the rect is overridden, which
happens for a fullscreen leaf on ANY workspace, and deliberately not from the
fullscreen STATE published beside it, which is set only for the visible one: a
client on a hidden workspace would otherwise be sized for the whole output and
carved for a band it does not have.

MOVING a window is i3's tree walk, not an exchange of two windows. The
nearest ancestor that RUNS along the direction's axis is the one that acts,
and what it does depends on what is beside the leaf there: a neighbouring
WINDOW trades places with it, a neighbouring CONTAINER is entered at its near
edge — entering from the left lands FIRST and entering from the right lands
last, which is spatially exact along the axis and merely an end when the
container runs across it — and a leaf with no neighbour that way LEAVES the
container it is in and becomes a sibling of it. Where i3 inserts relative to
the target container's own focused child, this inserts at the end, which is
the simpler rule and the one that does not need the target to have a
focus. Where NO ancestor runs that way at all — moving a
window up out of a row of them, the commonest arrangement there is — the
workspace is wrapped in a container that does, as i3 wraps it, rather than
the chord doing nothing.

Running out of ROOM is a different answer to the same walk, and telling the
two apart is what the workspace's own axis is asked for. A leaf that walks
off the end of a workspace already running that way is at its edge and stays
put; wrapping there would nest a container inside one of its own axis and
turn a row of three into a window beside a row of two — every width on
screen changed by a chord that should have done nothing.

Every arm is about the tree and none about the screen, which is what
separates a move from the swap it replaces. A swap exchanges two keys, so the
arrangement it leaves always has the shape it started with and a window can
never enter or leave a column; the geometry it produces is reachable, but
half of what an operator means by "move it there" is not. Directional FOCUS
still asks the geometry, because "the window to the left" is a question about
what is on screen, and a move is a question about where a window belongs.

Nothing mutates until an arm commits, which is a property of the WALK and
not of the whole command: a walk that reaches the root having found no
ancestor to act hands back a tree it did not touch, and what happens next —
the wrap, or nothing — is then decided on a pristine one. A container a leaf
has left may hold a single child, which is collapsed as an unmap's is; and
the lone-window case is a guard rather than something that falls out, since
without it the wrap would build a container with one child in it. Focus does
not follow the geometry afterwards — the window that moved stays focused,
since it is the one the operator was acting on.

DRAGGING a window is the same move with the destination named by the pointer
instead of by a direction. A press on a title BAND picks the window up and
focuses it; from there a semi-transparent BLOCK is drawn over the region the
window would land in, and the release is what moves it. Nothing in the
arrangement moves while the button is down.

A tile has FIVE zones and the one the pointer is in says what landing there
MEANS. Over the middle the two windows trade places, keeping their
containers and their neighbours. Over an edge the dragged window lands on
that side — in a column for the top and bottom edges, in a row for the left
and right — and the drop NAMES that axis rather than reading one off the
target's container, so the insert can make the container it needs. That last
part is what the five zones buy over a two-sided drop: "put it below this
window" over a window in a row reaches an arrangement the keyboard only gets
to as a sequence of commands, and the two-sided drop could not express at
all.

It only MAKES one where the named axis differs from the container the target
is already in. Asking for "below" inside a column, or "right" inside a row,
is asking for a place in a run that already goes that way, so the leaf is
inserted into it rather than wrapped in a redundant container of its own.
That is the ordinary case rather than a corner, and it is why the block for
one is a bar on an edge rather than a half.

A STACKED container refuses the axis outright and takes the leaf into its
run whatever was asked. It draws one band per LEAF beneath it, so a split
among its children is a container it never shows: the operator sees it join
the run exactly as it would have anyway, and finds a row waiting for them
the moment they unstack. What a stack presents is a list, so a drop into one
is a place in that list however it was aimed — the same answer its own bands
give. Leaving a stack sideways is `Move` from the keyboard, or a drop onto a
window outside it.

The middle is the middle NINTH, and outside it the NEAREST edge picks the
side, judged in proportion to the tile rather than in pixels — or a wide
short one would answer top or bottom almost everywhere. The edges get the
bulk of the tile because they are what an operator aims at; a swap is the
one drop with a deliberate target to hit. Every point in a tile answers, and
a tile with no area answers Swap, having no edges to be nearer one of.

A title BAND is the exception and keeps TWO zones along the run it is part
of. Five will not fit in a strip a line of text tall, and a run is a list
rather than an area: a position in it is the only thing a drop onto one can
mean. It therefore names NO axis — the target's own container, whatever that
is — and the half is read along the direction that run actually goes: across
for a row, where each leaf carries its own band at the top of its own tile,
and down for a column. A GROUPED container answers from its presentation
rather than from its axis, since its bands are a list rather than one per
tile: down for a stack, across for tabs, whatever axis the tree beneath has.

Both of those are asked of the tree the drop will be APPLIED to, which is
the one on screen and the only one there is. That was worth saying while a
second, dragged-window-removed tree existed to get it wrong from; it is now
a property of there being nothing else to ask.

The zone is read within whichever rectangle the pointer is in rather than
over the tile as a whole, because a grouped leaf's band and its client area
are far apart and a point between them is in neither.

The dragged window is DETACHED rather than removed, and that is the whole of
this operation's correctness. A removal collapses the container the leaf came
out of, and when the two are siblings that container is the one the TARGET
sits in — so dropping one member of a two-window column onto the other would
collapse the column, land in the row beside it, and flatten the arrangement;
and a two-window stack reordered that way would silently unstack. Collapsing
once at the END leaves the target's container standing.

The whole drag lives outside the pointer protocol and has to: a band belongs
to no client, so a press on one establishes no grab. That is the same seam
that makes a click on a band reach no client, used rather than worked around.

TWO presses start a drag. A bare BTN_LEFT press on a title band, and an ALT
press anywhere on a window — its band or its client area. The band is the
handle that exists without a modifier, so a window can be moved with the mouse
alone; the modifier is what makes the whole window one, so a window whose band
is a sliver in a crowded stack is still draggable. A bare press on a client
area remains that client's.

A band's right end is BUTTONS rather than handle, and they answer BEFORE the
band does. Three of them, one per presentation: stack the container, tab it,
or split it — the same three `Super+v`/`h`/`s` reach, by pointer. The order of
precedence is the whole of the wiring: both gestures open identically, with a
press on the same strip, so a band that picked the window up first would leave
every button a drag handle that never fires. An ALT press is the exception and
keeps the whole window, buttons included, because that gesture exists for
moving a window from anywhere in it.

A button acts on the container the FOCUSED leaf is in, so the press moves
focus to the band it landed on before running the command; without that,
pressing a button on an unfocused window would present some other container
entirely. The button marked in a lit ink is the one the container is already
in, so the band SAYS which of the three it is as well as offering the other
two — and each button draws the arrangement rather than a letter: two
collapsed titles over the window they leave for a stack, one divided row over
a body for tabs, two tiles for a split. A letter would name the chord, and the
chords are already on the help sheet. Three EQUAL bars for the stack would be
a hamburger, which is a menu everywhere else on a screen and says nothing
about which of the leaves under it is shown; each icon also fills its own
rectangle top to bottom — the slot inset on all four sides, so the padding
around it is the same for all three — or one of them reads as a smaller button
beside its neighbours.

TWO bands carry NO buttons, both for want of ROOM, and the painter and the
hit test decide it in one place, because a button drawn where nothing
answers is a button that does nothing when pressed with nothing on screen to
say so. A band too NARROW to hold them beside a name gets none: a tabbed run
divides ONE strip between its leaves, so a column of eight gives each tab a
few dozen pixels, and buttons there would be the whole tab with the title
squeezed out — the room reserved for the name is a whole text cell as titles
are DRAWN, or the reserve is part of one and the smear is what the band
shows. And a band too SHORT to draw an icon in gets none either, which is
the same rule seen the other way: a tile clipped to a sliver keeps its band
and loses its client, and the run's last band is clipped to whatever the
container has left, so this is reachable rather than theoretical. The keys
still reach every presentation, and any larger band on the workspace still
carries them.

A LONE window was a third case and is not. It is in no container of its own,
so it had no presentation to mark and all three of its buttons would have
changed nothing — which left the band an operator sees FIRST as the one saying
least about how the shell works. Its WORKSPACE presents it instead, and is the
container of last resort the keys reach too.

Grouping one window moves no pixels, and that is arranged rather than
observed. The placement takes the presentation WITHOUT taking a run, so the
geometry is the ungrouped geometry and the border still wraps the band
together with the client. Laying the leaf out as a run of one would draw the
same picture — one band over one content rectangle is what an ordinary tile
already is — but a placement in a run gives up that border, and the operator's
only window would have its own title bar outside its own frame the moment a
button was pressed.

What the choice buys is therefore entirely the NEXT window: it is carried onto
the container the second window creates, and forgotten by the workspace at
that same moment, so `Super+h` while one window is open means the second opens
into a tab rather than being an instruction that quietly expired. An EMPTY
workspace cannot be set up that way — no leaf is focused, so the command never
reaches the workspace — and the first window is where the choice starts.

Handed over rather than copied, in both directions. A workspace that kept its
choice would re-apply it to some later lone leaf that never asked: a container
collapsing back to one child is gone and its presentation with it, and the
survivor must not find the workspace still holding what that container was
given. And a workspace holding NOTHING must not overwrite the container a
window arrives into — `Split` is both "no choice" and a presentation, so
handing it on unconditionally would ungroup a grouped root every time a window
opened in it. A workspace emptied of its last window forgets the choice by
that same rule the tree already follows, so a window opened long afterwards is
not grouped by one that is gone.

Which presentation a band MARKS is read off the placement rather than walked
out of the tree, and the placement carries the presentation ITSELF beside the
`run` its geometry needs. The two are the same fact for every leaf in a
container — the direction its bands travel names which of the two grouped
presentations that container is in — and they are NOT the same for a leaf a
workspace presents, which is in no run at all. Two fields rather than one
because a run is what costs a window the border around its own title bar, and
a run of one leaf would pay that for a picture identical to the one it already
draws. Asking the layout per band instead would search the tree once for every
window on every repaint, which is quadratic in a flat row of them, and would
be a SECOND reading of the rule that picks the container a leaf is displayed
in: a band could then mark one container while its buttons changed another.

An Alt PRESS is withheld from the client. It is what starts the gesture, so
handing it on would leave the client acting on a click the operator aimed at
the compositor. That is the same seam a band uses — the compositor keeping a
button to itself — reached by a CLAIM rather than by geometry, since an Alt
press lands on a client area where a band press does not.

A press that could move NOTHING is not claimed. Under fullscreen the one
placement covers the output, so every Alt click anywhere in that client would
be taken and none of them could ever land — an application silently losing the
modifier everywhere. A lone window USED to be the same case for a different
reason, there being nothing to land it beside, and is not one since the strip
began naming a spare workspace: the only window on one can still be sent
to another, so refusing the claim would leave its title band dragging it to the
bar while the same drag held by Alt never started. So the claim asks whether a
drag of the window under the pointer could reach anywhere — a second window OR
a workspace that is not this one — and leaves the click to its client when it
could not. That the strip always names such a workspace while the range holds
more than one number is an arithmetic coincidence rather than a reason, so the
question is asked instead of assumed. That is also what keeps this gesture
from reaching
around the rule the tiling commands already have, where `Move` refuses to pull
a fullscreen window into an arrangement nobody asked for.

The claim is answered by the pointer model, walking the report's transitions
in ORDER, rather than by the compositor once for the report. A report carries
every transition up to its SYN_REPORT, so the grab a claimed press must not
steal can be established or dropped by an earlier transition IN THE SAME ONE:
answered once, a right press beside a left one would let the left be taken
from a client that had just grabbed it, and a right RELEASE beside one would
refuse a press whose grab had already ended. The model owns the grab, so it
owns the question; what the compositor supplies is only what a claim looks
like. That is also what keeps the claim and the drag from disagreeing about
who owns a button — the drag acts on the presses the model reports having
claimed, rather than on a second answer of its own.

Its RELEASE needs no handling of its own. A claimed press enters neither of
the model's button sets, so its release stops at the first of them — the one
that asks whether the button was down at all — and never reaches a client.
Withholding it as well would be a second copy of that bookkeeping, and one
that can DISAGREE with it: a batch that overflows its transition limit is
reset, and a genuine press delivered after such a reset would have its release
swallowed by that second copy and its grab left standing, which is worse than
the case it was guarding.

Letting ALT go before the button PUTS THE WINDOW BACK. The modifier is half of
what holds that gesture open, so releasing it abandons the drag rather than
completing it, and the picture goes with it — which is the whole of the
revert, since the layout underneath was never touched. The release that
eventually follows still reaches no client, by the rule above: the press it
belongs to was never delivered, whatever became of the drag in between.
Pressing Alt again does not resume — the gesture ended, and only a new press
starts one. Which gesture a press begins is decided by whether Alt was down AT
THE PRESS, so a band pressed under Alt is an Alt drag, and a band drag is not
ended by a modifier that never held it open.

A client already holding an implicit grab is the exception, and it owns every
button until it lets go. The pointer model routes a press made during a grab
to the grabbing surface, so that press IS delivered wherever it lands: taking
it as a handle would make one button both the window's and the compositor's,
and would move focus mid-grab, which both halves of the focus policy refuse
for the same reason. Neither press begins a drag while a grab is held —
which is a rule about the grab AT THE PRESS, not for the length of a
gesture: a second button pressed during a live drag is still the client's
and still establishes one.

Which presses those were is the REPORT's answer and not the grab's, for the
reason `pressed_on` is (§3): the model names an OWNER for each transition it
carries — the client it was routed to, the compositor's own claim, or nobody —
and every compositor gesture, a band handle, a band button, a workspace cell,
spends only a press that belongs to nobody. Comparing the grab around the
report cannot express the rule above. A report carrying a new press and then
the releases that end an older grab leaves no grab behind at all, so the press
the client was given looks free; the shape is reachable because a mouse reports
its whole button bitmap per poll, and rolling off one button onto another
arrives as one report.

Per TRANSITION, not per button code, and not one answer for the whole report.
One report can carry the same button twice — a press the grab took, the
release that ends it, and a press that is then nobody's — so an answer keyed
by the code would refuse that last press, which is a whole gesture lost to a
button pressed earlier in the same poll. The CLAIM is named the same way for
the same reason: a claim is refused while a grab is held, so a report can hand
one press over and claim another once the grab has ended inside it, and a
report-wide flag would let the claimed gesture spend the press that was handed
over. The owner is written where the press is routed, so it cannot drift from
the routing: a duplicate press of a held button routes nothing and is nobody's,
where a caller reading the focus beside it would have called it the client's
and refused a gesture never given away.

A drag is also forgotten when the window it names goes away — on a single
toplevel's removal, on a whole client's, and on an unmap. Object ids are
recycled per client, so a stale one does not merely name nothing: it can come
to name a DIFFERENT window, and the release would then move one nobody picked
up. The unmap case is the one that can be UNDONE — the same surface maps again
and is the same window — so a drag that survived it would come back to life
and move that window under a button pressed before it ever vanished.

A press that picks NOTHING up ends whatever was live, rather than leaving a
block standing with no drag able to commit or clear it. That is not
reachable while every release arrives, since a second press of a held button
is not forwarded, but a batch that overflows its transition limit is reset and
the release in it is what goes.

A release off every tile cancels rather
than moving to nowhere, and an overlay going up drops what was held, since it
covers the screen the operator was aiming at. That cancel happens where the
overlay BECOMES visible rather than on the next modal pointer frame, because
an overlay is opened from the keyboard: raising and dismissing one without
moving the mouse would otherwise leave the drag standing. It is folded into
the paint the overlay already owes rather than settling on its own, since a
failure of its own would be the one path through those two that returns
without restoring what it changed.

A drop reports whether the ARRANGEMENT changed rather than whether it was
asked for, so putting a window back exactly where it came from — the
commonest gesture there is — costs no round of configures. It still costs a
REPAINT, and those are two answers rather than one for exactly that reason: a
block came down whatever the drop landed, so a release that reported "nothing
happened" to both would leave a blue rectangle standing with the drag already
over and nothing left to clear it.

The drag INDICATOR is a BLOCK over the region a release would land in, drawn
ON the arrangement rather than in place of it. It is blended in integer
thirds, two parts what is already there to one part blue: this framebuffer
has no alpha channel to carry transparency, and mixing at draw time is the
whole of what "semi-transparent" can mean for a surface that gets composited
once.

A swap covers the target's whole frame — the dragged window really does end
up there. Everything else is one of two shapes, and which one is decided by
the TREE rather than by the zone that was aimed, because `insert_beside` only
SPLITS where the asked-for axis differs from the target's own container and
the target is not in a stack. Anywhere else the drop degenerates to a plain
insert into a run, where the dragged window takes a whole slot and every
sibling shrinks. A split therefore gets the HALF it would leave; an insert
gets a twelve-pixel bar on the edge it goes in at, running the way that run
travels. Promising the half for an insert would be a picture the release
cannot keep — dropping "to the right of" a window in a ROW is an insert, not
a split, and that is the ordinary case rather than a corner.

A STACKED target then differs once more in WHERE the bar goes. Its leaves all
share one content rectangle, while the run itself is the column of BANDS at
the container's top — so a bar on the content rectangle would mark a place
the new band does not appear. It is drawn on the target's own band instead,
where the run is and where the operator was pointing. The swap stays the
exception in the tree too, keeping the content rectangle it really does take.

The dragged window's OWN tile promises nothing, because a window cannot be
moved beside itself, so a gesture that never leaves it lands nothing on
release.

CLIENTS are told nothing until that release. A block is pixels over the
arrangement, so a client redrawing mid-drag is still drawing the tile it
actually has, and an abandoned gesture has no round of configures to undo —
which is what makes every cancel (an overlay going up, Alt released, the
pointer leaving every tile) cost a repaint alone. A mutation that takes a
block down therefore reports its OWN change and not the block's: every caller
repaints unconditionally, and answering otherwise would reconfigure every
client for a rectangle none of them was ever told about.

FOCUS moves at the PRESS and at the DROP and nowhere between. Picking a
window up focuses it, as clicking it would, and the drop focuses what it
moved, as every other way of moving a window does. Aiming touches neither.

ONE arrangement is in play, and that is what replaced two. The drop used to
be DRAWN — the layout re-flowed with the dragged window already moved to
where the pointer said — and aimed at a third geometry, the layout with that
window taken OUT, which existed so the picture could not push its own target
away. It was coherent and it was hard to use: tiles slid out from under the
pointer as the operator approached them, and the answer was computed against
a geometry that was on no screen, so a point read off the screen asked a
different question than the drag did. Holding the picture still and drawing
the answer on it makes the target stable without a second geometry to be
right about.

A press alone must not move a window, and a click on a title bar has to stay a
click. That is said as a THRESHOLD from the press point: a drag aims at
nothing until the pointer has left where the button went down by more than
eight pixels on either axis, and once it has it goes on aiming for the rest of
the gesture. Eight is GTK's `gtk-dnd-drag-threshold` default, and per axis
rather than by true distance is GTK's shape too — no multiply, so no overflow
to reason about.

It LATCHES because not aiming leaves the last block STANDING rather than
clearing it: a block is recomputed only on the frames a drag aims, so one
that un-aimed on the way back would promise a landing the pointer had left
and the release would take it. Before the latch nothing has been promised,
which is what makes skipping safe at all.

What the threshold replaced was a REGION — the dragged window's whole tile
was a dead zone and every aim inside it was refused. The trouble with the
region was that it was read in the SCREEN geometry while the target was read
in the AIM one, and the two did not correspond: with the dragged window taken
out, the neighbour that grew into its place lay mostly underneath it, so the
zone covered that neighbour's live drop points along with the window's own.
Swept pixel by pixel across a 1600-wide output, `H[1, 2]` through `H[1 … 5]`
all had 2's left third entirely dead; its middle ninth kept 271 columns of
517 at two windows, 8 of 255 at three, and none at all from four on. That
defect went with the second geometry rather than with the region, and the
threshold remains what a region could never be: the thing that tells a click
from a drag.

The region and the block refuse the same gesture, and the period between them
is where they differed — which is a real behaviour change and not only a cost
removed. Under the two geometries, pressing a band in `H[1, 2, 3, 4]` and
pulling straight down 300 pixels without ever leaving that window's own tile
traded it with 2, because the pointer was over the dragged window on SCREEN
and over its neighbour in the AIM one. With one geometry the pointer is over
the dragged window, full stop, and the release lands nothing. It also costs a
STACK nothing, where the region cost something real: for the leaf a stack was
showing, the zone was its band plus the whole shared content rect, which left
the other leaves' bands as the only live targets inside that stack.

The block is DERIVED, never a second source of truth: it is recomputed on
every frame a drag aims and DROPPED by every change to the arrangement, so a
window arriving or leaving mid-drag cannot leave one promising a landing in a
tree that no longer has it. The drag itself survives that and re-aims on the
next motion; a release in the window between them lands nothing, which is the
honest answer when the arrangement the drop was aimed at is gone. The release
APPLIES the block rather than recomputing one, so what lands is exactly what
was on screen.

Button transitions are handled in the ORDER they happened, one pass over the
frame. A frame can carry several — evdev keeps every transition up to its
SYN_REPORT — and a release followed by a press is one window dropped and the
next picked up in a single batch. Handling all the presses first would let the
new drag consume the old one's release: the old drop lost and the new drag
ended where it began.

The block is a frame behind the pointer when a batch carries both the motion
that chose it and the release that takes it, so a release brings it up to
date first — but only when that frame MOVED. On a still pointer there is
nothing new to account for, and computing an answer anyway is how a release
after an INVALIDATED block would land one the operator never saw. A still
release over a block that is still up does land it: what the guard skips is
the re-aim, not the drop.

GROUPING is what a container does instead of splitting, and it takes two
forms. A STACKED container runs its leaves' bands DOWN its top, one after
another; a TABBED one divides a single band-high strip ACROSS it, one tab per
leaf. Either way ONE leaf gets everything below the run and the rest are a
band alone. `Super+v` stacks the focused leaf's container, `Super+h` tabs it,
and `Super+s` groups an ungrouped one or ungroups a grouped one.

The run is clipped to the container, so one too short to hold every band is
all band and no content rather than the two overlapping — the short-tile rule
again, one level up. That clipping is why the two forms are not one mode with
a flag rather than a presentation each: a stack's run costs a band PER LEAF,
so a column of twelve on a short output is all run and no window, while tabs
cost ONE band however many leaves there are and leave the same content height
for twenty as for two. What tabs give up for it is the titles: a stack shows
every name in full, and a tab shows a name in its share of one strip, which
past a handful of leaves is a few characters.

A lone window is in no container of its own, so its WORKSPACE is the one that
presents it and all three bindings land there. That moves no pixels while the
window is alone — the placement takes the presentation without taking a run —
and what it decides is the container the second window makes.

Which leaf is shown is the container's own most recently focused, which is
the focused one whenever focus is in the stack at all. Focus alone cannot
answer it: it names one leaf per workspace, so every stack the operator is
not in would fall back to its first and snap there the moment focus left.
The workspace therefore keeps an MRU record of its leaves, and a stack reads
the first of its own that appears in it. A workspace never yet visited has no
record and shows its first leaf, which is what makes a hidden stack publish
the sizes it will have when it is shown.

All three chords GROUP the focused leaf's own parent, and reach the outermost
GROUPED ancestor when there is one. The asymmetry is not one: a group runs
every leaf beneath it, so it hides what the containers under it are doing,
and that ancestor is what the leaf is displayed in whatever they say.
Descending past it would present a container nothing can see — and a group
whose direct children have all since become splits could then never be undone
from the keyboard, since no leaf in it is a child of it any more.

A split container records no former presentation, so `Super+s` on one always
groups it as a STACK, including one that was tabbed a moment earlier.
`Super+h` is how the other is asked for, and the pair of set chords is why
that is a simplification rather than a gap: the operator who wants tabs back
names them, and a third state on `Presentation::Split` would exist only to
remember something two other chords already say.

Bands in a run are NOT separated by a border, and adjacent unfocused ones
therefore read as one block distinguished only by their titles. That was
decided when the border was 4 pixels and would have drawn over a band's text,
which occupies rows 3 to 16 of its 20; at 2 pixels a border per band would
clear the text, so separating them is now possible and simply not done.

Where this diverges from i3 is WHAT is presented: i3 groups a container's
CHILDREN, so a nested split shows as one title, and td groups its LEAVES, so
every window in the container has a band of its own. A group is a way to see
what is in a column without giving each window a share of it, and a title
naming a container rather than a window answers a question nobody asked.

A grouped-away leaf keeps the SIZE of the content area rather than being
zeroed, so a client does not resize its buffer down and back across a
toggle. That is why "shown" cannot be read off the rectangle — a hidden
leaf's rectangle is exactly the shown one's — and a placement carries an
explicit flag instead. Five sites read it: the border pass, the blit, the
pointer hit test, the GRAB — which answers nothing for a leaf that is not
shown, the way it already answers nothing for one on another workspace — and
`views`, which is what the CLIENT is told, a grouped-away toplevel being
published NOT visible at the size it would have so it holds a buffer ready
for the moment it is shown. The band pass is the one that deliberately does
not ask: a band is drawn whether or not its client is.

Bands are drawn in a pass of their own, before any border rather than beside
each one. The two are separate rectangles that OVERLAP in a group — the shown
leaf's border rides one border up into the run's last band — so interleaving
them lets a band belonging to a later placement erase a border already drawn,
and only when the shown leaf is not the last of its run. That is the same
argument one level down from decoration preceding client pixels.

All three presentation chords are refused under fullscreen, as directional
focus and move already are: nothing on screen would report the change, and
leaving fullscreen would land the operator in an arrangement they never asked
for.

Directional focus and movement ask for the arrangement the container would
have UNGROUPED, because in a group every leaf shares the one content
rectangle and there is no geometry to rank them by. Presentation is about
what is DRAWN, and the tree a chord walks is otherwise the same either way.

Directional FOCUS is the exception, and movement is not: `Super+Shift+Down`
still reads the ungrouped arrangement, so on a tabbed column it carries the
window OUT of the container rather than along the tab strip — the chord that
walks the bands and the chord that carries a window along them are
perpendicular there. Recorded rather than fixed, and the reason to be wary of
fixing it by symmetry: a move that reordered the run would have to mean
something different again in the other presentation.

The pair ALONG THE RUN is that exception, and it is the one that can be
answered without geometry: a stack runs its bands top to bottom and tabs run
theirs left to right, whatever axis the container beneath has, so
`Super+Up`/`Down` walk a stack's run and `Super+Left`/`Right` walk a tabbed
one's — the leaves the OUTERMOST grouped ancestor presents, in band order.
Outermost because that is where the renderer stops: the first grouped
container met from the root is handed to `place_group`, which draws one band
per leaf beneath it, so a group nested in another is not presented at all and
its run is bands nobody can see.

WHICH pair walks the run is now a property of what is on screen rather than
of the tree, and that is what an explicit tabbed presentation buys beyond its
geometry. Under a single stacked mode the answer came from the container's
hidden axis: a stack made from a row and one made from a column drew
identically and answered opposite chords, the same keystroke meaning
different things for two arrangements the operator cannot tell apart. Now the
bands say it — they run the way the chord that walks them points.

The OTHER pair leaves the group, and leaves it WHOLE. Those steps rank the
ungrouped arrangement, where a group's leaves each hold a fraction of the
container, so ranking against the group's OWN leaves would walk the run a
second way and by the wrong rule: `Up` inside a tabbed column — which is a
vertical split — would step to the tab above it in the TREE, one the screen
shows beside it. The group's other leaves are therefore dropped from the
ranking before the step, which leaves each pair of directions with exactly
one meaning, along the run or out of the group. A step off either END of the
run falls through to that same ranking, which is what lets the walking pair
leave as well rather than trapping focus in the group.

Coming BACK to a group lands on the leaf it is SHOWING, which is a step the
geometry cannot take. The ranking runs over the UNGROUPED arrangement, where a
group's leaves hold a fraction of the container each, and a step in from
outside ranks those fractions — none of which is on screen, since the group
draws one leaf. Ties go to the lowest key, and for the common shape they ARE
tied: leaves split evenly about their container are equidistant from a
neighbour's centre, so `H[1, Vstacked[2, 3]]` answers 2 whichever leaf is
drawn. Worse, it did not come back: focusing the leaf the ranking picked also
puts THAT leaf at the front of the record `place_group` reads, so `Left` then
`Right` returned to a different window with a different one drawn. Only a step
arriving from OUTSIDE is redirected, since a step within a group is the run
walk above and never reaches the ranking at all.

One consequence is recorded rather than fixed: the fall-through search starts
from the focused leaf's ungrouped fraction rather than from the group's whole
area, so a window beside another part of a wide group can be missed. That is
how directional focus has always left a group and is not introduced here.

And the OTHER round trip — INTO a group from outside, then straight back out —
gets worse, which is the price of this one and is paid knowingly. The step
back is measured from the fraction of whichever leaf was landed on, so
redirecting to the shown leaf moves where it starts from. Swept over 4096
generated five-leaf shapes: the trip this section IS about, leaving a group
and returning, goes from 1048 of 1602 broken to NONE, and from 1048 whose
drawn leaf changed to none; the entering trip goes from 246 of 682 broken to
296. Fifty steps worse against a thousand fixed, on a trip that was already
failing more often than not. Closing that one needs the search to measure from
the group's whole area rather than from a leaf's fraction, which is the same
fall-through limit the paragraph above records.

Primary selection, drag-and-drop, output reconfiguration, fractional scale,
screen capture, and touch are not yet advertised. Unknown objects, malformed
sizes, invalid object reuse, missing file descriptors, and unsupported requests
disconnect only that client.

Before registering a client, the server reserves one input buffer for the
largest request the 16-bit wire size can name and space for the 64 pending
descriptors. If either reservation fails, it logs the refusal and attempts
a stack-built `wl_display.error` with `no_memory` under the write deadline,
then closes that connection. Dispatch borrows each complete request and
moves only the last incomplete one before the next read. No limit applies
to the number of requests in a stream. The ancillary parser keeps received
descriptor numbers inline. The 1,024-byte control buffer holds at least
one 16-byte header whenever it carries descriptors, leaving space for at
most 252 four-byte numbers. This covers even a batch the server refuses
for exceeding the pending queue. Request handlers and event encoding have
their own storage.

The server advertises `wl_seat` version 7 as `td-seat0` with keyboard and
pointer capabilities. Every `wl_keyboard` receives a dependency-free,
self-contained US XKB v1 keymap through a descriptor for one process-wide
backing file. The file is created beside the Wayland socket in its private
runtime directory, created owner-only and normalized to mode 0600 so an
unusual umask cannot remove owner read access, reopened read-only, and
unlinked before the server accepts clients. Repeated `get_keyboard` requests
send descriptors for that same inode rather than creating unbounded keymap
files. Repeat information is 25 keys per second after a 600 millisecond
delay. The map covers the PC alphanumeric block, modifiers, function keys,
navigation keys, keypad, and the supported media keys. It uses the standard
XKB masks: Shift, Control, Mod1 for Alt, Mod2 for Num Lock, and Mod4 for
Super. Caps Lock and Num Lock are sent as locked rather than depressed
modifiers. Modifier and lock keys are explicitly non-repeating. The first
profile's keypad is digits-only: Num Lock state is reported but does not
select navigation symbols.

Only the visible activated XDG toplevel has keyboard focus. Focus changes
produce an ordered leave, enter, and modifier snapshot; enter carries the
forwarded keys that remain physically held. A keyboard bound after focus
already exists receives the same enter/modifier snapshot after its keymap.
One routed seat event receives one serial shared by every existing keyboard
resource to which that event is delivered. A newly bound keyboard's initial
enter and modifier snapshot are separate events with fresh serials.
The keyboard side of the per-client seat queue is active only while that
client owns at least one keyboard resource, so keyboard-agnostic clients
receive no keyboard deliveries.
Evdev timestamps cross the adapter as explicit milliseconds modulo 2^32.
The direct profile retains evdev's default realtime clock. The trusted
profile selects CLOCK_MONOTONIC and separately retains the full nanosecond
timestamp for attention filtering; Wayland's millisecond field still wraps.
All event nodes contribute to one logical seat state. Duplicate presses and
unmatched releases are suppressed, a key held on two devices remains down
until both release it, and an event node that closes releases its contribution.
That synthetic release burst holds the same seat-ordering boundary as normal
events, so another device cannot interleave halfway through it.
For a modifier key, the forwarded key transition precedes the resulting
modifier snapshot, matching the ordering established by wlroots.
After `SYN_DROPPED`, the adapter releases that node's state, discards records
through the next `SYN_REPORT`, and resumes without guessing the lost state.

Each reader owns a slot in the seat for its pressed, forwarded and
consumed XKB key codes (zero through 247), eight mouse buttons, pending
report and secure attention classification. The slot holds fixed masks.
A pointer report carries its 64 possible button transitions inline, in
order. Delivery produces at most one change per transition in caller
storage, and release walks the masks in code order. Updating that state
and assembling a frame require no heap growth.

Before a surface id is released, its `wl_display.delete_id` is placed in the
bounded seat queue after the focus update. The worker therefore writes
the queued leave first without making request dispatch wait for socket
backpressure. The numeric object id has an independent reservation until that
ordered `delete_id` write completes, so its premature reuse cannot stall
unrelated ids. Queue saturation closes the subscription and makes deletion
fail closed rather than allowing a stale surface reference onto the wire.
Keyboard objects may be released at their negotiated protocol version.
`get_touch` fails with `wl_seat.missing_capability` because touch is not
advertised.

Pointer focus is the visible surface pixel under the software cursor. Gaps,
borders, TITLE BANDS, clipped-away pixels, empty tile space, and pixels
excluded by the surface's committed input region have no pointer focus. A region retains at
most 256 nondegenerate add/subtract operations and one client can retain at
most 4,096 operations across surface snapshots. Overflow and degenerate
requests are bounded no-ops. `set_input_region` takes an immutable
copy-on-write snapshot immediately, and the pending snapshot takes effect
atomically on the next surface commit; later mutation or destruction of the
region object cannot change it. A null region restores the default infinite
input region. Enter and motion coordinates are surface-local integers encoded
as checked 24.8 `wl_fixed` values. Motion is coalesced through the evdev
`SYN_REPORT` boundary, preserving its explicit timestamp. Pointer objects at
version 5 or newer receive one `wl_pointer.frame` after each logical delivery;
a leave and enter caused by one focus transition form one delivery. Objects
before version 5 receive the same events without a frame, and `release` is
accepted only from version 3 onward.
When a retile changes local coordinates under a stationary cursor, the
synthetic motion reuses the most recent evdev timestamp, or zero before the
first evdev frame; it is a coordinate refresh rather than a gesture clock.

Mouse buttons from `BTN_MOUSE` through `BTN_TASK` retain their Linux evdev
codes on the wire. Duplicate physical presses and unmatched releases are
suppressed across the logical seat. Logical edges are derived from global
physical and delivered state only when a device reaches `SYN_REPORT`, so
reports from two devices cannot reorder a replacement press behind the last
release. A press starts Wayland's implicit grab: motion and further buttons
continue to the pressed surface until every button is released. If another
press follows the last release in the same frame, focus first reconciles with
the surface under the cursor and the new grab starts there.

KEYBOARD focus FOLLOWS THE POINTER: a motion that leaves the cursor over a
different window aims the keyboard at it, with no click to say so. Only on
MOTION — a cursor that did not change POSITION cannot have changed which
window is under it, so a still pointer never re-answers the question and a
`Super+arrow` is not undone by the next button or wheel report that happens
to arrive. A nonzero delta is not that question's answer: one pointing off
the edge of the output is clamped away, leaving a report that asked to move
and did not. The paint owed, the focus re-answered and the drop re-derived
all read the same "moved", which is what `Scene::move_pointer` reports.
Outside a vertical stack, a title band takes hover focus like its tile. The
band is the handle a drag picks it up by, and the tile is what a tiling
compositor means by the window. So an undersized buffer or a narrow input
region — which DELIVER nothing over the rest of the tile, and under
click-to-focus could not be clicked into focus there — are hovered into
focus anyway. Deliberate: a client cannot decline the keyboard by shrinking,
which would otherwise leave part of a tile nothing could focus. The cost is
that the two halves no longer name the same target over such a spot, where
a press focuses nothing and a hover focuses the tile.

Anywhere belonging to no window — the status bar, a gap, a border — KEEPS
the focus that was there rather than clearing it, so crossing a gap on the
way between two tiles does not leave the keyboard aimed at nothing. In a
vertical stack, motion across any title band keeps keyboard focus where it
is and keeps the same window on display. A press on a title selects its
window. Motion into the shared content area focuses the displayed window.
In a tabbed group, hovering a tab selects the window it names.

Four things suspend it, and each would otherwise aim the keyboard somewhere
the operator did not. A modal launcher owns the screen and keeps focus for as
long as it is up. A DRAG carries the pointer across other windows on purpose,
and focus belongs to the window being carried. A client holding an implicit
grab owns the pointer until it lets go, which is the same reason a press made
during one establishes nothing. And a MENU holding the seat's explicit grab
suspends it for the length of that grab — not because the keyboard would move,
since the override above holds it either way, but because the FALLBACK would:
the pointer crossing a neighbouring tile on its way to a menu item would leave
that tile focused when the menu closed, and the band would light up saying so
while the menu was still up. A menu is opened ON a window, and closing it puts
the keyboard back where it was rather than wherever the hand passed over.

Click-to-focus is NOT suspended by a menu's grab, and that is deliberate: it
is half of how the operator takes the seat back. A press on another window
moves the layout's focus, and a grab holds the keyboard only while it hangs
off the FOCUSED window, so the press ends the menu's hold. `Super+arrow` is
the other half and works the same way. Neither DISMISSES the menu — the client
is told nothing and its popup stays drawn over its own window — which is the
part the pointer landing owes.

That grab is sampled BEFORE the frame, because the frame is what ends one: a
report carrying the last release along with its motion clears the grab in the
same call that delivered the motion to the grabbing client, so reading it
afterwards would call that motion ungrabbed and hand focus to whatever the
pointer was dragged over. Whether the motion and the release arrive together
or in two reports is the device's batching, not anything the operator did,
and focus must not turn on it.

That same press ALSO moves keyboard focus, and it is not made redundant by
the above: it focuses a window the pointer is ALREADY over, which is what a
`Super+arrow` leaves behind — focus carried off the hovered window with no
motion coming to bring it back — and what a newly mapped window under a still
cursor leaves. The surface focused is the one the
press ESTABLISHED its grab on — the same surface the button event was routed
to, so keyboard focus cannot disagree with delivery — and only a press that
starts a grab counts, so a second button pressed mid-drag does not drag focus
along with the pointer, and a held grab does not re-assert its focus against a
`Super+arrow` issued while the button is down. A press over the gap between
tiles focuses nothing rather than unfocusing: it is a click on the desktop.

The pointer model REPORTS that surface from the one place it assigns a grab,
rather than the runtime inferring it by comparing the grab before and after
the frame. The two are not the same predicate, and the paragraph above says
why: a frame carrying a release and then a press retargets the grab, so the
comparison sees `Some` on both sides and misses a press that WAS delivered
elsewhere; a press and its release together end with no grab at all, which the
comparison cannot tell from a frame with no press in it. Both shapes are
reachable — a mouse reports its whole button bitmap per poll, so rolling from
one button to another arrives as one report — and the failure is silent: the
button goes to the tile under the cursor and the keyboard stays behind. Within
one report every establishing press names the same surface anyway, since a
press establishes only while no grab is held and focus is the hovered surface
whenever none is.

`Layout::focus_key` then refuses any surface that is not a leaf of the ACTIVE
workspace, and under fullscreen refuses everything but the fullscreen leaf, so
no click can put the keyboard somewhere the screen does not show. A modal
launcher filters presses out before any of this, so nothing is established and
the overlay keeps focus while it is up. A focusing click repaints
synchronously, which settles any paint the same report's motion deferred; and
because it can fail as any other paint can, a click can now end the evdev
reader where only keys and commands could before. A focusing HOVER is the
same paint and carries the same consequence, which widens that from a report
with a button in it to any report that moved.

Removing or hiding the grabbed surface cancels the grab and reconciles focus
without leaving a stale surface reference. Partial button or motion records
are discarded on `SYN_DROPPED`; delivered button state is tracked separately
so recovery releases only buttons the client had actually seen. A report
retains at most 64 button transitions; crossing that limit performs the same
fail-closed release and resynchronization through the next `SYN_REPORT`.
Hiding or
destroying a grabbed surface instead cancels its delivered state and sends
leave, because an unmapped surface is no longer a valid button target.

`set_cursor` accepts a null surface or assigns the cursor role to a
`wl_surface`, preventing later XDG-role reuse, only when its serial matches the
latest enter sent to that client for the seat and the runtime still focuses
that entered surface. Late pointer resources reuse the client-wide serial.
Stale, pre-enter, and logically post-leave requests are ignored without
consuming a role even when socket delivery of the leave is delayed; a valid
incompatible role uses `wl_pointer.error.role`. Cursor buffers are released as
soon as their pixels are copied and never enter the tiling scene: a cursor is
arranged by nothing, focuses nothing and is drawn over everything.

A buffer committed before any role is assigned is retained but undisplayed.
This matters when the first cursor response arrives after pointer focus has
left: the ignored `set_cursor` consumes no role, but its following buffer
commit must not disconnect the client. Such contents are held as a retired
subsurface's are, under the picture budgets and the output-relative size
bound ("Picture budgets"). Input regions commit normally;
callbacks receive done/delete-id at this commit, not at later role
assignment. Buffer releases follow copying, and no tile or hit target is
created. Replacement, null attach, surface destruction and disconnect
give back what they hold. Stale cursor serials and focus checks are
unchanged.

A later valid cursor-role assignment transfers the retained image into the
existing cursor bounds without copying it again; oversized images are
discarded by the cursor policy, not displayed as windows. A subsurface-role
assignment restores the image through the existing parent-commit visibility
rules. Creating an XDG surface while a buffer is pending or retained is
refused with `xdg_wm_base.error.invalid_surface_state`, preserving XDG's
bufferless construction/configure handshake. A pending null attach on an
already empty core surface carries no buffer and does not prevent XDG
creation. Pre-role attach offsets do not
adjust a later cursor hotspot: no cursor was selected when those contents
committed, and the valid `set_cursor` supplies its hotspot anew.

That image is what the pointer PAINTS, at the position the hotspot names —
the pixel of the image that sits on the pointer's own coordinate, so the
image's corner is that far back from it and lands off the top or left edge
whenever the pointer is near one. Clipping there is ordinary rather than an
error, which is why the cursor's origin is signed where a placement's is not.
A null surface asks for NO cursor and is the whole of the request: there is no
surface to give a role to and no commit to wait for. td's own cross is the
FALLBACK rather than the default, and it stands for three situations an
operator cannot tell apart anyway — no client focused, a focused client that
has asked for nothing, and one that named a cursor surface whose pixels have
not arrived.

A cursor belongs to the client the pointer is FOCUSED on, as the pointer model
answers it rather than as the geometry under the pointer does: a grab holds
focus off its own surface, so a client that set a resize cursor before a press
keeps it for the whole drag. Any change of focused client drops the cursor,
because `wl_pointer.leave` makes it undefined — a client sets one on every
enter, and keeping the last one would show a departed client's cursor over the
bar and the gaps. That drop is taken wherever focus is RECOMPUTED and not only
on a pointer report, because the changes that strand a cursor are exactly the
ones that arrive without one — a window closing under a stationary pointer, a
workspace switch, a client disconnecting. One slot serves the whole scene for
that reason: remembering what every client that ever held focus last asked for
would be unbounded state nothing reads.

What a cursor SURFACE contains is separate state from which surface is being
pointed with, and only the second is the cursor's. A surface's contents are
the surface's: they are retained per surface, survive the client pointing with
something else, and are there again when it points back. That is what a client
switching between pre-rendered cursor surfaces relies on — `set_cursor` alone,
with no commit behind it, is a legal way to change cursors, and a compositor
that dropped the contents on the way out would draw nothing for it. Committing
to a surface nobody is pointing with is likewise retained rather than ignored;
it just owes no repaint. Conflating the two was this increment's own bug: the
selection is undefined after a leave, the contents are not.

Those contents go when the SURFACE does. Destroying it takes them, as
destroying a toplevel takes its tile's pixels — what td holds is a COPY, so
nothing dangles, but a copy of a surface that no longer exists is not what the
operator should be pointing with — and so does the client's departure, which
the tiling sweep would otherwise miss because cursor surfaces are not tiles. A
null attach takes them too and leaves the surface named and still aimed, so a
later commit is adopted without another `set_cursor`. None of the three is
read as "hide": a client asking for no cursor says so with a null SURFACE,
which cannot be confused with one between two frames of an animated cursor.

A WHEEL, including the touchpad's emulated wheel (§2), reaches clients
as `wl_pointer.axis`. `REL_WHEEL` and `REL_HWHEEL`
accumulate into the same evdev frame the deltas and buttons do, so one report
is one delivery and one `wl_pointer.frame`: a notch is not a path of its own.
The high-resolution codes (`REL_WHEEL_HI_RES` and its horizontal twin) are
deliberately NOT read — they report the same motion again in units of 120, and
a device sending both would scroll twice.

Two conversions happen once, in `PointerScroll::steps`, and both are the kind
nothing observable would catch. The vertical SIGN flips: evdev counts a wheel
pushed away from the operator as positive, while the protocol's value is a
movement of the surface's own content, where positive is downward. Horizontal
agrees in both, so it is carried through — which is why this is not one
negation over a pair. The SCALE is ten surface units a detent, weston's, and a
choice rather than a conversion: the protocol gives a wheel no unit. Both
numbers come back together as an `AxisStep`, because `axis_discrete` must
agree in SIGN with the value beside it and a pair passed separately would not
enforce that.

A notch goes to the pointer FOCUS, as a button does, so a wheel turned during
a drag belongs to the surface being dragged rather than to whatever the cursor
has moved over. A notch over nothing is DROPPED rather than queued: there is
no surface to owe it to, and delivering it with the next enter would scroll a
window the operator never scrolled over. Over the BAR it is not nothing: the
strip takes it and walks the workspaces (§1). That is a gesture of td's own
rather than an exception to the rule above, and it is defined BY the rule —
the strip takes exactly the notch this paragraph drops, asked after the report
rather than before it, so one notch is never both a switch and a client's
scroll. It is often NEITHER, which is ordinary rather than a gap: §1 carries
two cases that refuse it outright, a modal and a drag in flight, and the walk
itself answers nothing at either end of the range or for a tilt that cancels
its own turn. What the rule forbids is one notch counted twice, not a notch
that lands nowhere.

A modal overlay swallows it outright where it lets a RELEASE through — a
release is owed to a client already holding the button, and a notch is a whole
gesture rather than half of one.

Version 5 and newer also receive `axis_source` naming the wheel and
`axis_discrete` carrying the notch count. Version 4 and below receive the axis
alone, those two events not existing for them. The source is named rather than
omitted because the protocol's silence means "unknown", which would be false
here: a client uses it to decide whether to kinetic-scroll, and a wheel that
claimed to be a finger would coast.

The two are scoped DIFFERENTLY, and that difference is the whole of how they
are emitted. `axis_source` "carries the source information for all events
within that frame" and only one is permitted per frame, so it is the FRAME's:
the first axis in a frame carries it and a second — which a tilting wheel
produces, reporting both axes at once — carries none. `axis_discrete` is the
AXIS's, one per axis, each immediately before the `axis` it belongs to. So the
wire for a tilting wheel is one source, then a discrete-and-axis pair per axis,
then one frame. Deciding the source per axis event instead is a spec violation
on a path this compositor explicitly serves, and it is why the encoder is told
whether this is the frame's first axis rather than working it out: it sees one
event, and the question is about the frame.

`axis_discrete` is DEPRECATED at `wl_pointer` version 8, which gets
`axis_value120` instead, so it is gated at both ends rather than from below.
That upper bound is unreachable while `wl_seat` is advertised at 7 — and is
pinned precisely because nothing else relates those two numbers. `SEAT_VERSION`
exists so the relation is checkable, and a test holds it inside the bound, so
raising the seat reds rather than silently sending a version-8 client an event
the protocol forbids it.

Two silence tests had to learn about the wheel, and each would have swallowed
every ordinary scroll on its own: a notch moves the pointer nowhere and
presses nothing, so both the evdev frame and the delivery path would have read
a wheel-only report as a report about nothing.

Detents are CLAMPED before they are scaled, because the wheel is the first
input to reach `wl_fixed` unbounded. A delta is clamped to the framebuffer
before it is encoded and enter/motion coordinates are surface-local, but
detents are summed straight off the device — and the reader's saturating sum
lands a wheel-spamming device on exactly `i32::MAX`, the one value 24.8 cannot
carry. The bound is an ENCODING one derived from `AXIS_STEP` rather than a
physical guess, and it is a clamp rather than an error because the error would
propagate out of the seat worker: one malformed report would end a client's
whole event delivery rather than one absurd scroll.

Keyboard and pointer deliveries share one bounded per-client seat queue
(`seat_queue.rs`), which holds 256 deliveries. A program may be busy for the
whole write deadline ("Time is bounded", below) while the pointer moves over
it, so waiting movement does not take an entry per report: a report that only
moves the pointer replaces the newest waiting one when that also only moves
it over the same surface, and reports that only scroll one surface the same
way are summed, per axis. A turn back is a report of its own, because a view
at its end ignores the rest of a turn and counts the turn back from there.
The client gets the last position and the exact totals. Past 64 waiting
entries movement, scrolling and turns back all join, which can place a scroll
where the pointer went after it and take one turn from the other; a total of
zero is then not sent. Nothing is merged across a button, a key, an enter, a
leave or any other delivery, so those keep their order; they take an entry
each, and one that finds the queue full ends the client. A delivery that may
be refused, a clipboard transfer or a staged agent gesture, is refused past
64 instead.
Each event serial is shared by all matching resources, and a resource bound
after an event receives an exact current snapshot rather than queued history.
A client with neither resource receives no seat deliveries. Surface leave,
pointer frame, and `wl_display.delete_id` therefore retain one order, and the
object ID reservation remains held until every earlier keyboard or pointer
event naming that surface is serialized.

Resource ceilings are part of the protocol boundary: at most 256 clients run
at once, and fewer where descriptors run out ("Descriptors"), each has at most
16,384 objects, 12 to 20 MiB of td's own table of them, 256 shm pools, params
planes and dmabufs, 64 queued descriptors, one pending layout
wakeup, 256 pending seat deliveries, 128 unapplied synchronized-subsurface
commits, and 256 pending frame callbacks. Retained surface pixels are bounded
for all clients together, as described below.
The pool-resource identity stays charged through live buffer objects, pending
attaches and synchronized caches after its pool object is destroyed; its
declared size, kept for the evidence, rises monotonically with a resize across
the pool and all buffers made from it, then is refunded only when the last
such reference goes. Firefox's first window has shown five pool resources at
once, and nine with a native menu and a client cursor.
The offline-document boot oracle snapshots the matching connection's
monotonic high-water counters at the first successfully painted frame with
the bounded exact content-pixel region and validates every field against
its absolute ceiling. This makes the production accounting paths and their
admission constants part of the td-vmm
answer, while the saturation regressions separately pin every instrumentation
site at its exact limit. The snapshot is intentionally an early fixed-page
trace, not authority to tune limits below a later mixed browsing workload.
The copied-surface charge ledger is independent and covers toplevels, popups
and subsurfaces rather than mistaking shared pool address space for memory
copied into the compositor.
One compound commit may defer at most 2,048 events and 256 KiB of encoded
event bytes while the runtime lock is held, including at most 512 buffer
releases. Frame-callback completions are not in that queue: they are paced
(the page-flip section) under the 256 pending-callback bound. The cap is
checked before each
message joins the queue; overflow fails that client and the runtime lock is
released before disconnection.
Each XDG surface has at most 32 current-generation configures. During remap it
may additionally retain the previous generation's bounded set while the one
new initial serial is pending, for at most 33 serials total; the tracker
enforces the retained-generation bound itself. Output pixels and the bundled
demo's generated buffer each have a 128 MiB ceiling, an 8K screen's. A card's
mode also stays within 1/32 of the machine's memory, and never under 32 MiB,
a 3840x2160 screen's (`Limits::output_bytes`): where the preferred mode takes
more, the largest that does not is lit instead, or where a screen has no such
mode the preferred one all the same, and the log says which. What
clients' pictures
and GPU buffers may make td hold is bounded for all of them together
("Picture budgets", above), and so are the descriptors behind them. Cursor-role
pixels
are outside those budgets and carry a PER-CLIENT ceiling of 1 MiB, which
is four cursors at the maximum
dimension below or an ordinary animated set hundreds of frames deep. Per
client rather than one shared ledger, for the reason the tile path is: a
single first-come total lets one client that pointed with a few full-size
cursors deny every other client a cursor for as long as it stays connected,
and the denial is silent — the others simply show td's cross. A framebuffer's
render and device-shadow allocations each have a separate 256 MiB
stride-padded ceiling. The application oracle may lazily allocate one
same-sized comparison frame; it fails rather than publishing if that bounded
allocation cannot be made, and reuses it across later attempts. Framebuffer and
client buffer dimensions share a 16,384-pixel ceiling. The separate output
area limit is 33,554,432 pixels at four bytes per pixel. It admits a tight
7680x4320 output. A non-cursor client buffer
that is more than twice the current scale-1 output on a side is not read: its
surface is a plain window ("Picture budgets") and the buffer goes back. Exact
output dimensions
are too tight: XDG window geometry may crop client-side shadows and decoration
extents outside the window, and the pinned Firefox startup frame is 1256x824
on a 1280x800 output. A synchronized child is checked when its parent applies
its commit. A CURSOR is bounded
separately and far more tightly, at 256 pixels on a side: themes stop
there, so nothing an operator would see is refused, and what it bounds is a
client naming a surface of output size as its cursor — which the protocol
permits and which would cost the scene a second framebuffer for an image a few
dozen pixels of are ever on screen at once. An image over that bound is
REFUSED rather than clipped, since a clip would draw part of an image whose
hotspot was computed for the whole of it, putting the operator's point
somewhere other than where they are pointing; td's own cross stands instead.
A refusal DISCARDS whatever that surface held before, whether it was refused
for its size or for the client's ceiling: the surface's contents are now the
image just committed, so keeping the previous frame would paint one the client
has replaced — and, since the buffer is released either way, would freeze an
animated cursor on a frame while the client believed every one of them took.
The cross says something is wrong; a stale frame says nothing. The dimension
check is applied BEFORE the buffer is copied rather than on what is retained,
or the bound would limit what td holds while every connected client could
still make it materialise an image of full output size at once. Its buffer is
released either way, because a client left waiting on a buffer it is entitled
to reuse stops drawing altogether — a worse failure than the cursor it asked
for not appearing. Rendering
clips rows and columns to the output before visiting pixels. These are
availability bounds on what clients make td hold, not isolation between
mutually distrusting users.

A full seat queue closes that client's runtime subscription instead of
blocking the evdev reader. The seat worker drains the bounded queue and
disconnects the client when it observes the closed subscription. If that
worker is already blocked writing to a client that does not read, the
disconnect waits for that write's deadline, below; other clients and the
input reader continue.
A request that illegally reuses the exact id whose ordered `delete_id` is
blocked on that socket also waits for the write, preserving ordering instead
of letting request dispatch overtake it.
A client that stalls during the initial keymap and focus burst holds its
keyboard-registration ordering guard; its worker queues behind that guard
until saturation closes the subscription. The worker cannot observe that
closure or disconnect the client until the blocked initial write and guard
unblock, which the write deadline below bounds.

Time is bounded by a per-connection write deadline. Every event to a client
leaves through its `Outbound`, and while a client reads, nothing about that
changes. A client that stops reading can block a write for at most the
deadline: five seconds for a public client, and the portal's existing
thirty-second I/O timeout for the private portal. The write that exceeds it
shuts the socket down, which ends the dispatch thread's read, tears the
connection down and releases its client slot. It is the writer's error, logged
under the client's id. While the write waits it holds no runtime or
framebuffer lock, so input and other clients continue. It does hold that
client's configure-registration and tracker locks, to keep event pairs
ordered, so the same client's ACK, role mutation and request dispatch wait
with it: for seconds, no longer indefinitely.

The deadline is per event and absolute, not per syscall. A per-syscall send
timeout is renewed by every byte, so a client that drains a few bytes a second
would never trip it. Each client socket instead carries a quarter-second
`SO_SNDTIMEO` as a slice. A send call that expires a slice, or that takes less
than it was offered, is a stall observation: the first starts the event's clock,
and the event fails once it has been stalled for the budget, however much the
client drained in between. That first observation comes up to a slice after
the socket stopped taking bytes, and the clock is read once per slice, so a
stalled event fails within the budget plus about two slices. That holds only
if one send call waits at most one slice. A Unix stream send re-arms its
timeout for every buffer it allocates, so each call offers at most 4 KiB,
which fits one buffer. Nearly every event is smaller, so the common case is
still one call. A longer event takes several calls, and a chunk taken whole
is progress, not a stall. So a client that frees a whole chunk within each
slice is not stalled, and the bound above counts from the first stall rather
than from the event's first byte. A 64 KiB event, `wire::MAX_MESSAGE` and
sixteen chunks, paced that way can spend up to sixteen slices before its
clock starts. A write interrupted by a signal is a stall observation too. An
event that never stalls never reads the clock, however many chunks it takes.

The slice is set with std's safe `set_write_timeout` and touches only sends,
so the dispatch thread's reader on the same socket is unaffected. The
portal's read timeout is still its own. A descriptor event's `sendmsg`
either takes bytes, and the descriptor with them, or takes nothing.
`sys::send_prefix_with_fd` returns that count, so the tail is finished under
the same deadline and a retried `sendmsg` never sends a second copy of the
descriptor. That wrapper retries `EINTR` itself, without the clock. No
client can signal the compositor, which runs under its own uid, and the call
offers one chunk.

The policy (budget, slice and clock) is an explicit `WriteDeadline` passed to
each connection. Tests inject a clock that steps a full hour-long budget per
reading, so a stalled event, a dribbling reader, a stalled descriptor event
and a whole connection that stops reading are all disconnected without the
suite waiting for the deadline. A frozen clock proves that expiring slices
alone never disconnect a slow reader. This is an availability bound against a
same-user client, like the ceilings above. It does not claim fairness: a
client that keeps reading slowly, one event within each deadline, is served
at its own pace. It applies to td's own clients as well: a terminal or dialog
that stops reading its socket for longer than the deadline is disconnected.

## 4. Unsafe confinement

Wayland carries wl_shm and wl_keyboard keymap descriptors as SCM_RIGHTS
ancillary data on its Unix stream. Stable Rust 1.101 exposes no stable
ancillary-data API. The user approved one new target-side exception for this
transport.

The demo client reads only enough stream bytes to complete its next Wayland
event. SCM_RIGHTS descriptors can arrive with bytes that begin an earlier
non-descriptor event, so descriptors remain in one bounded stream-order queue
until the next event whose signature consumes one. The completed presentation
handshake rejects any descriptor left over after all expected events. The
descriptor queue and keymap read are bounded, and every overflow or abandoned
connection closes all descriptors it owns.

An unsupported ancillary record marks the whole receive for refusal but does
not stop the bounded framing walk. Neither does an invalid rights-payload width
or descriptor number: later SCM_RIGHTS records in the same kernel result were
already installed into this process and are collected and closed before the
refusal returns. Regressions fabricate each ordering and prove the later
descriptor no longer reads its unlinked sentinel file.
Structural framing errors close every descriptor collected through the last
trusted boundary and return immediately: once a record boundary is invalid,
the parser cannot identify later installed descriptors itself and relies on
the kernel's conforming ancillary framing.

`td-compositor/src/sys.rs` has five scoped unsafe blocks for the five-
and six-argument syscall bodies, descriptor adoption and both forms of
mapped-region access. A sixth scoped allowance covers `unsafe impl Send for
MappedRegion`, which lets the KMS backend live in the lock-shared runtime.
The `syscall5` body carries:

- sendmsg(2), to send the demo client's wl_shm descriptor, the server's XKB
  keymap descriptor, a test request, or the copy helper's request with a
  dmabuf plane and its memfd, one descriptor a send, from `copier.rs`;
- recvmsg(2), to receive wl_shm pool descriptors or the demo client's XKB
  keymap descriptor;
- close(2), to release discarded raw descriptors or owned clipboard endpoints;
- getsockopt(2), with fixed `SOL_SOCKET` and `SO_PEERCRED`, an exact 12-byte
  result, and one server caller, to admit only uid 991 on the private portal
  listener;
- getsockopt(2) with fixed `SOL_SOCKET/SO_PEERPIDFD` to pin the original
  connector of a public Wayland client alongside its peer UID;
- fcntl(2), with only `F_GETFL` and `F_SETFL`, to add `O_NONBLOCK` while one
  clipboard source writes and restore the destination's prior status, and
  to make the fence waiter's wake pipe non-blocking; and with `F_ADD_SEALS`
  admitted only with two seal sets: `F_SEAL_SHRINK | F_SEAL_GROW |
  F_SEAL_SEAL`, to seal the copy helper's destination against resizing,
  and that set with `F_SEAL_WRITE`, to seal the dmabuf format table
  against every change once it is written by position (no mapping of it
  exists for the write seal to refuse);
- memfd_create(2), with fixed flags `MFD_CLOEXEC | MFD_ALLOW_SEALING |
  MFD_NOEXEC_SEAL` (never executable) and one of two fixed names, each
  passed by its one caller: `td-dmabuf-copy` for that destination, from
  `copier.rs` alone through `sys::sealed_memfd`, and `td-dmabuf-formats`
  for the format table, from `dmabuf.rs` alone through
  `sys::sealed_table`; the descriptor the kernel installs is adopted by
  the same `ReceivedFd::into_file` as an SCM_RIGHTS one;
- fstatfs(2), into fifteen initialized words, for two readers: the status
  bar's free space on the home volume (`bar.rs`), and the dmabuf import's
  dma-buf test (`sys::is_dma_buf`, from `dmabuf.rs` alone), which reads
  only the filesystem type of a client's plane descriptor and admits it
  only as `DMA_BUF_MAGIC`, the dma-buf pseudo filesystem's. Asking has no
  effect on whatever the descriptor is, which a request sent to an
  unknown driver's ioctl could not promise;
- ioctl(2), for the two pinned `EVIOCGABS` requests that read an absolute
  pointer's declared axis range and resolution, EVIOCSCLOCKID fixed to
  CLOCK_MONOTONIC, the thirty DRM requests below, and
  `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`, which the server issues on a client's
  dmabuf for the commit fence waiter and pre-submission recheck;
- poll(2), from `fence.rs` alone — the waiter's wait over held sync
  files and its wake pipe, and a zero-timeout check of a sync file when a
  commit is submitted or delivered, or of the job's held plane before
  requesting a GPU snapshot;
- clock_gettime(2), fixed to CLOCK_MONOTONIC for the attention cutoff; and
- munmap(2), for an owned dumb or amdgpu GEM mapping. The six-argument body carries
  only mmap(2), pinned to that buffer's shared read/write mapping.

The thirty DRM requests are reached only from `drm.rs`.

- **Four read the card**: `DRM_IOCTL_VERSION`, `MODE_GETRESOURCES`,
  `MODE_GETCONNECTOR` and `MODE_GETENCODER`.
- **Three allocate**: `MODE_CREATE_DUMB`, `MODE_MAP_DUMB` and
  `MODE_DESTROY_DUMB`. They are what makes `mmap` unavoidable and the
  mapping class real.
- **Five hold mastership and framebuffers**: `SET_MASTER` and
  `DROP_MASTER`, `MODE_GETCRTC`, which saves the CRTC and reads a modeset
  back, and `MODE_ADDFB2` and `MODE_RMFB`.
- **Three commit**: `MODE_ATOMIC` makes a modeset, queues a frame or a
  cursor change, turns the CRTC off or tests primary, cursor and overlay images,
  with flags chosen by `AtomicMode`. `MODE_CREATEPROPBLOB` and
  `MODE_DESTROYPROPBLOB` hold the mode a CRTC's `MODE_ID` names.
- **Six read planes and properties**: `SET_CLIENT_CAP` (atomic, and a
  virtual driver's cursor plane with its hotspot), `MODE_GETPLANERESOURCES`,
  `MODE_GETPLANE`, `MODE_OBJ_GETPROPERTIES` (of a plane, a CRTC or a
  connector, by enum arm), `MODE_GETPROPERTY` and `MODE_GETPROPBLOB`.
- **One sizes the cursor plane**: `GET_CAP` reads its width and height.
  It, the three that commit and the six above report a `Copy`
  `DrmFailure` through a third, quiet retry loop over the same allow-list
  (`unsafe/td-compositor.md`).
- **One monitors resets** on amdgpu only. `DRM_IOCTL_AMDGPU_CTX`
  allocates an idle context on the card and queries it through that
  quiet loop. The context ends with the open file description.
- **Two manage private GEM objects** in the amdgpu diagnostic and live renderer.
  `AMDGPU_GEM_CREATE` and `GEM_CLOSE` use `ioctl_checked` directly
  without retry.
- **Five support live compute** on amdgpu. `AMDGPU_INFO` checks IP and ring,
  `AMDGPU_GEM_MMAP` and `AMDGPU_GEM_VA` map owned objects, `AMDGPU_CS`
  submits one batch and `AMDGPU_WAIT_CS` polls one fence with zero timeout.
  These use the same allow-list without retry. A separate normal-priority
  context created with `AMDGPU_CTX` owns the submissions.

The confinement test names `MODE_SETPLANE`, and the legacy `MODE_SETCRTC`,
`MODE_PAGE_FLIP`, `MODE_CURSOR` and `MODE_CURSOR2`, as absent.

A frame's completion is matched without a correlation of td's own: a
nonblocking `DRM_IOCTL_MODE_ATOMIC` with `PAGE_FLIP_EVENT` carries a `u64`
`user_data`
that the kernel copies into the completion event. `FrameId` is that value
as a type, and `Submission::Queued` and `OutputEvent::Presented` both carry
one. The backend delivers completions from a thread, and its shape is the
rest of this subsection.

**The KMS backend** is `SwapChain` in `drm.rs`, built by `open_kms` for
`run --card`. It opens the card, re-takes the mastership `open_card` gave
back — permitted to the non-root compositor account only because its
descriptor was master when opened — and keeps it for the backend's life. It
asks for atomic commits, which a driver without them refuses and so fails
the start, and for a virtual driver's cursor plane with its hotspot, which
every other driver refuses harmlessly. It then discovers as master, reads
the property ids its commits set (the CRTC's `ACTIVE` and `MODE_ID`, the
connectors' `CRTC_ID`, and the primary plane's framebuffer, CRTC and
rectangles), saves the CRTC state and routing, creates a blob holding the
mode, allocates, maps and registers two dumb buffers at the mode's size,
and modesets onto a blanked buffer 0. Both buffers must come back at one
pitch, since one frame is rendered at it and copied into either.

- **Which planes.** The primary plane driven is the one discovery found on
  the CRTC, else a free one; a plane another CRTC shows is never taken,
  since a commit naming it would change that CRTC's picture and deliver its
  completion too. Every modeset turns off the overlay planes on the CRTC or
  on none, which nothing is placed on yet, and detaches any other connector
  the saved state routed to the CRTC, so the driven connector is the
  CRTC's only one.
- **Overlay probe.** After the modeset, amdgpu with a working cursor
  plane gets a `TEST_ONLY` request per eligible overlay until one passes.
  Each uses the spare linear XRGB8888 dumb buffer unscaled below the
  bar, the cursor test image and the live primary. Only cleared planes
  advertising that layout with all placement properties qualify. The
  test requires a zpos strictly above the primary range and below the
  cursor range. It sets a writable zpos and accepts an immutable one
  only at a known fixed position. No client buffer enters
  KMS. The result is diagnostic and changes no displayed state.
- **Commits.** The modeset is one blocking commit with `ALLOW_MODESET`:
  the mode blob, `ACTIVE`, the connector's routing, the primary plane
  filled at the mode's size, the cursor plane as staged, and the overlays
  off. Each frame is a nonblocking commit with `PAGE_FLIP_EVENT` that
  changes the primary plane's framebuffer and the cursor plane when a
  change is staged, and nothing else, tagged with its `FrameId`. Off is a
  blocking commit with no mode, not active, no connector and nothing on
  the primary or cursor plane. Pure functions build each property list,
  and host tests pin them object by object.

- **CPU rendering and copying.** The scene renders into an ordinary CPU frame,
  which is `composed()`. `present` copies into the BACK buffer only the rows
  that differ from what that buffer holds, and queues a flip to it tagged with
  the next `FrameId`. The back buffer is two frames old, so each buffer keeps
  its own shadow. The shadows also mean the mapping is never read, which on
  real hardware is write-combined and slow to read. A frame identical to the
  one on glass answers `Presented` with no flip. `Damage::Whole` marks both
  buffers for a whole copy, each made when that buffer is next written, and
  flips even when nothing changed. `Damage::Region`, which a clipped paint
  passes, names the only output rectangles the frame changed in; each
  buffer accumulates the regions presented since it was last written, so
  the back buffer, two frames old, receives just the column spans of
  those rectangles (one copy for a rectangle of whole rows) in its memory
  and its shadow, and the unchanged test compares only them against the
  front. A region is relative to the frame last handed to `present`. Any
  present that names no region, a target handed out and never presented,
  and a present refused while a flip is queued make both buffers fall
  back to the row comparison until each is written again; the runtime
  follows a failed paint with one that names no region. fbdev treats a region as
  `Unknown` and keeps its row bands, since its write is a syscall per band.
- **One flip at a time.** `present` refuses a second flip while one is queued,
  and the runtime never asks it to. A repaint requested while a frame is in
  flight is OWED rather than taken, however many are requested. The completion
  takes exactly one, which renders the current scene. A burst of commits
  therefore coalesces into one frame per vblank rather than a queue of stale
  ones.
- **Completion.** `FlipEvents` owns a `dup` of the card descriptor, which
  shares its event queue. It blocks in `read` on a thread of its own and
  answers each completion's `FrameId`, refusing one that names another CRTC
  or bytes that do not frame an event. The thread delivers
  `OutputEvent::Presented` under the runtime lock. The runtime refuses a
  completion that is not the frame in flight, except a RECOVERED frame's,
  accepted once. The last eight recoveries are remembered exactly, and a
  completion older than all of them is late too, as a guest paused across
  many stalls delivers. On completion the latest paint's `Queued(frame)` becomes
  `Presented`, and the owed paint is taken. That paint failing is a failed
  paint, not a failed completion, and stays owed.
- **`completed()`** lends the CPU front's shadow or the signalled compute
  front's mapping only while nothing is queued. Once a flip is queued,
  the glass shows the front buffer until a
  vblank and the back buffer after it, and which of the two is not known
  until the completion arrives.
- **The watchdog.** A second thread looks at the frame in flight once a
  second. A flip unanswered after `FLIP_DEADLINE` (five seconds, since a
  completion's timer needs the guest scheduled and a loaded KVM host can
  leave it unscheduled that long) is recovered by modesetting onto its buffer
  and reading the CRTC back. It is then treated as completed, so a late
  completion costs one modeset rather than a frozen screen. That modeset is a
  blocking commit taken under the runtime lock. It may first wait out the
  stalled flip, for up to the kernel's own ten-second timeout. A failed
  recovery leaves the frame queued and `completed()` empty, and is retried on
  later ticks. With nothing in flight, a tick takes a paint left owed by a
  failed one. A vblank that is dead rather than slow is beyond repair: later
  flips are refused, each paint fails and stays owed, and the log says so.
- **GPU reset.** On a card that reports exactly `amdgpu` the CPU backend
  keeps one context for reset detection. It checks at every completion,
  on each watchdog tick even when idle or dark, after a blocking
  stall recovery and either side of a wake. Linux 7.3.11's
  `amdgpu_ctx_query` reports resets since the last query. The counter
  advances partway through reset, so each check also reads
  `QUERY_STATE2`'s in-progress flag. A reset in progress at startup or
  failure to obtain the context fails the start. A failed wake check
  holds the paint for a fresh watchdog check.
  - A reset invalidates both shadows, the frame clock and cursor image.
    It leaves a whole paint owed until reset has finished, still subject
    to the resume lock and display sleep. The cursor clears with that
    paint and can be uploaded again after the public frame lands.
  - A queued flip still retires by completion or stall recovery. Its
    recovery attempt does not count against the retry limit if a
    reset intervenes during the modeset. An invalidated buffer
    supplies no completed view, presentation receipt,
    callback, clock sample, first-flip marker or lease release. Those
    wait for a valid frame.
- **Failure ends the process** only where the compositor can no longer learn
  when a frame reached the screen: an unreadable card, a failed reset
  query on the watchdog or flip reader, a completion the
  runtime cannot place, or `MAX_FAILED_RECOVERIES` failed recoveries in a
  row. Such a compositor can never queue another frame, and a frozen one that
  looks alive is worse than a restart. The kernel releases mastership with
  the descriptors. The one exception is a dead vblank: the recovery
  "succeeds" and every later flip is refused. A restart cannot revive the
  vblank, so the process stays up, retrying the owed paint each tick and
  logging when that starts and stops failing. The screen is frozen, and
  clients stay connected, waiting for their frame callbacks.
- **The pointer on the cursor plane.** When discovery lists a cursor
  plane on the driven CRTC or on none, with every placement property,
  `open_kms` reads its size with `GET_CAP`, capped at
  `MAX_CURSOR_DIMENSION`. It allocates two dumb buffers of that size,
  whose pitch must be exactly `width * 4` (amdgpu's display core reads a
  cursor at that pitch), registers each as an ARGB8888 framebuffer, and
  keeps them only if a `TEST_ONLY` commit of one shown on the plane
  passes. Otherwise, and under fbdev and headless, the pointer is drawn
  into the frame. A virtual driver (virtio-gpu) lists its cursor plane
  only to a client that set `CURSOR_PLANE_HOTSPOT`, and the plane's
  `HOTSPOT_X` and `HOTSPOT_Y` are then set with every image.
  - `Scene::plane_cursor` is the one answer every render follows, the
    comparison renders included. The pointer is drawn into the frame
    without a plane, under a desktop viewport (it scales with the scene),
    and for a client image larger than the plane or unreadable. It is
    shown nowhere on a private screen or for a hidden cursor. Otherwise it
    is on the plane, and no frame carries it.
  - Requests to the plane are STAGED, and the commits carry them on the
    plane's own properties (`FB_ID`, `CRTC_ID`, the source and CRTC
    rectangles, unscaled, and the hotspot). A frame's commit carries
    whatever is staged with the frame; with no frame to make, the change
    is committed alone, naming the cursor plane and no primary
    framebuffer, so a driver that uploads on every `FB_ID` (virtio-gpu)
    uploads nothing for it. That commit is in flight like a frame and
    completes like one, so the one commit in flight counts it: a paint
    requested meanwhile is owed, and a change staged while any commit is
    in flight waits for its completion, which takes the owed paint with
    it or commits it alone. Motion is therefore one position-only commit
    per vblank at most, with no composition.
  - **Frame clock.** A cursor-only commit holds the next vblank, so one
    made as soon as the pointer moves would make a client frame
    committed just after it land a vblank late. Under continuous motion
    over an animating client, the two would alternate and halve the
    client's rate. So an image or a move staged with nothing in flight
    is not committed at once. It is committed at a deadline
    `CURSOR_COMMIT_MARGIN` (3 ms) before the next predicted vblank, and
    a paint owed before then carries it in the frame's own commit. One
    commit per vblank carries both, and a cursor change never takes the
    slot from a client frame owed before the deadline.
    - What remains: a frame owed inside the margin finds the cursor's
      commit in flight and lands a vblank later than it might have, so
      under continuous motion a client whose frames come in the last
      3 ms of every refresh (about 13.7 to 16.7 ms of frame time at
      60 Hz) still alternates with cursor commits. The margin is the
      setting that trades this window against a missed deadline;
      hardware measurement decides whether it can shrink.
    - The prediction (`frame_clock.rs`) reads each completion's
      `tv_sec`/`tv_usec`, a CLOCK_MONOTONIC time in the vblank (the
      end of vblank, under a driver with precise timestamps, which may
      follow the event), and its vblank `sequence`. `Instant` is that
      clock but cannot be built from a raw time, so the stamp is related
      to the `Instant` its completion was read at, through the least of
      the newest eight offsets: the delivery whose wake and read added
      least, which puts the deadline relative to the earliest a
      completion is seen in the refresh. The next vblank is the newest
      stamp, so mapped, advanced by whole periods of the stamps' own
      spacing.
    - The phase is known only from two completions read within a
      second of each other and of now, whose sequences advance and
      whose spacing agrees with the mode's period (`clock`, `htotal`,
      `vtotal`; none for an interlaced, doublescan or vscan mode) to
      5%. With no phase
      the change is committed at once, as before. That is the case for
      the first frames, after a wake or a stall recovery (both reset the
      clock), after a second without completions, and on a driver
      without vblank interrupts, which reports sequence zero (simpledrm).
    - A deadline already within the margin commits at once. A clear is
      never put off: it goes at once, as a private screen needs.
    - The KMS watchdog thread keeps the deadline. It waits on the
      process's one `ClockWake` (a static mutex and condition variable;
      futex waits the compositor already makes) until the sooner of its
      one-second tick and the deadline. At the deadline,
      `Runtime::frame_clock_tick` takes an owed paint, which carries the
      change, or commits the change alone; a commit in flight or a dark
      CRTC leaves it to the completion or the wake. A frame queued with
      the change clears the deadline. Replacing a move with an image
      or clear, or abandoning the plane, cancels its prediction and
      deadline even if the repaint fails. The watchdog's idle
      `flush_cursor` backs every case within a tick. The wake's mutex is
      a leaf, never held while the runtime's is taken.
    - The [layout report](#the-report) counts the watchdog's delay
      after taking the runtime lock and compares the sequence of a
      displayed move with the prediction made when it was staged.
  - An image is written at the top left of a buffer neither on glass nor
    in flight, the rest transparent, and staged at the pointer less its
    hotspot. With one buffer on glass and the other in flight there is
    none, and the show waits for the completion, which asks again. The
    hotspot the plane is told is clamped into the image, and the corner
    to just off the output. An XRGB image gets full alpha. ARGB is passed
    premultiplied, as amdgpu's display core blends a cursor; hardware has
    yet to confirm it. A move keeps the image.
  - The image's identity is the selection and a generation that a change
    of the selection or of the drawn surface's pixels advances, so
    another surface's commits never turn a move into a show, and a
    surface selected again after its pixels changed is shown anew.
  - Clearing is never put off. Every repaint request stages the clear
    before any gate, so the private screen's own commit, or one before it,
    carries it, and from the first repaint request while a resume
    withholds paints the clear is committed alone (pointer reports are
    dropped meanwhile). It shows again only once a paint that was public
    and drew no pointer is on glass, so it never doubles a drawn pointer
    or rides over a private screen still shown. The remote desktop's
    pointer moves nothing on it while locked. The off commit of display
    sleep ("Display sleep") clears the plane with the CRTC; asleep it
    shows nothing, and it shows again only once the frame that wakes the
    display is on glass, never onto a CRTC still off.
  - Cursor evidence on the plane waits for the commit carrying the image
    to complete: the backend answers whether the plane shows what is
    staged and nothing in flight changes it.
  - A refusal that says the commit could not be made now (`EBUSY`,
    `ENOMEM`, `EINTR`, `EAGAIN`, a request interrupted on every attempt)
    leaves the change staged for the next commit. Any other answer, an
    unexpected one included, abandons the plane: the pointer goes back to
    the frame for the rest of the backend's life, and one more commit
    tries to clear the plane. The runtime takes that fault even when
    the primary-only retry fails. The paint then stays owed.
  - A refused frame that carried an image or a move is retried at once
    without it, so the plane never holds a frame back. A refused frame
    that carried a clear is not: no frame goes out without the clear
    staged before it, so a private screen never reaches the glass under
    a client's image; the paint stays owed. Only when an abandoned
    plane's last clear is refused too do frames go without it, and such
    a plane may keep its last image. A refused modeset (a wake or a
    stalled frame's recovery) with an image on the plane is made again
    with the plane clear, and the plane is abandoned.
- **Teardown.** `SwapChain` declares its `CardCrtc` before its buffers, so
  the CRTC's drop runs first: its restore commit, which clears the cursor
  plane in the same commit, runs while still master, and then mastership
  is given back. Each `ScanoutBuffer`, the cursor images among them, then
  unmaps, unregisters its framebuffer and frees its handle. Confinement
  tests pin both orders. It runs when a
  start fails once the CRTC state is saved; a running compositor's backend
  lives until the process ends. At exit the kernel releases mastership, and
  `drm_lastclose` restores the fbdev client once the last descriptor
  closes.

**Display sleep.** The KMS backend turns its display off after
`IDLE_SLEEP` (five minutes) without physical input, or at the attention
menu's `D: DISPLAY OFF`, and physical input wakes it.
- **Off** is the backend's blocking atomic commit with no mode, not
  active, no connector and no primary framebuffer, which disables the
  CRTC; the sink loses its signal and sleeps. It is the commit a restore
  of a dark CRTC also sends. Where off saves nothing
  (`IDLE_EXEMPT_DRIVERS`) the idle limit is never and only `D` sleeps: a
  virtual GPU (virtio-gpu, bochs, QXL and the like) is a window on a
  host, which would go black under whoever watches the guest, and a
  firmware framebuffer (simpledrm and its kin, td-vmm's guests among
  them) cannot power its sink down. fbdev and the headless backend never
  sleep.
- **When.** The watchdog thread's once-a-second tick sleeps the display
  when the idle limit has passed or `D` asked, but never while the
  attention screen is up, since every frame of the trusted path must be
  seen, nor with a flip in flight or a compound commit settling; those
  wait for a later tick. A Sound Recorder card defers idle sleep until
  dismissal. Attention closes the card and a pending display-off
  request blocks a new one. An attached viewer also prevents sleep. Its
  frames, paced callbacks and the lock epoch it waits on
  (`REMOTE-DESKTOP.md`) all follow the glass, so attaching wakes the
  display and a `D` then is dropped. `D` ends the attention lifetime as
  Escape does, so the display goes dark only after that screen closed,
  once held keys are released. It asks root nothing, so it is not gated
  as `U` is. Input after the screen closed withdraws a `D` not yet taken.
- **Asleep, every paint is owed**, as while a flip is in flight. No paint
  reaches the glass or is recorded as on it, and `completed()` answers
  nothing, so no presentation receipt, prompt cutoff, capture or paced
  frame callback claims a frame nobody could see; clients waiting on
  frame callbacks stop drawing until the wake.
- **Activity** is every key event, every pointer report that moved,
  pressed a button or scrolled, and an opened lid. The evdev adapter
  reads it before the bindings, so whatever that input paints is lit, not
  owed. A key press that woke the display only wakes it: the bindings
  never see it, and its release, finding nothing pressed, is dropped too,
  so a key pressed at a dark screen confirms nothing the person cannot
  see. A modifier is the exception: it wakes and is kept, so a chord
  begun at a dark screen, the attention chord above all, is read whole
  rather than reaching a client without its first key; held alone, a
  modifier types nothing. A pointer report is delivered as usual. Control-socket and remote
  desktop input are not activity.
- **Waking** takes the owed paint, and the backend lights the CRTC by a
  modeset onto the frame that paint rendered, never onto the front buffer
  it went dark with: a lock made while dark (a lid close) is the first
  thing shown, and a paint withheld for a resume's lock keeps the display
  dark until the lock frame is ready. A failed wake or an intervening
  reset leaves a paint owed for the watchdog. The waking key rule
  continues through subsequent presses until a frame is on glass.
  A successful modeset counts after the reset check. A sink
  still resynchronising is not observable. A chord begun at a dark screen
  can open the attention menu in the same gesture, perhaps while the sink
  resynchronises; every choice on it still needs a later press, and `U`
  one after the menu's presentation settles.
- There is no idle-inhibit protocol yet, so a video played without input
  sleeps at the limit like anything else.

Frame callbacks are PACED to presentation. A client drawing on
`wl_callback.done` otherwise draws once per commit, and a queued paint no
longer holds it to the screen's rate the way a synchronous one did:
- A commit's callbacks leave the client's objects, keep their ids reserved
  for delete_id, and at the end of the transaction are handed to the
  runtime with the epoch of the paint that shows the commit
  (`current_epoch()`).
- Once the paint is on glass, the client thread may answer immediately
  when a page flip has completed since the client's previous batch or
  at least one advertised refresh interval has elapsed. Otherwise the runtime
  holds the callbacks for its configure worker.
- The paint landing wakes that client's configure worker, the per-client
  thread the runtime already wakes for layout. It takes the due callbacks
  under the lock and writes `done` and delete_id after it, following any
  configure, so no client write is made under the runtime lock.
- A frame callback's `done` carries elapsed milliseconds from a shared
  monotonic origin, modulo 2^32. Both delivery paths use that clock.
- A client's callbacks stay in order. A newer one queues behind any held,
  and behind any the worker has taken and not yet written: those are in
  transit until it reports them sent.
- Held and in-transit callbacks count against the client's 256 pending
  callbacks, so a screen that never completes bounds them. A departing
  client's are dropped with its layout subscription.
- Between completed flips, callback batches follow the advertised 60 Hz.
  This includes callback-only commits, identical KMS frames that skip the
  flip, and synchronous fbdev paints. The configure worker waits on its existing wake channel
  with a deadline only while such callbacks are due. Layout changes, new
  presentations and shutdown can interrupt the wait. A callback alone
  schedules no repaint. A callback awaiting an unpresented paint still
  needs that paint to land, even after a refresh interval has elapsed.
- The epoch is read after the transaction's lock is released, so a paint
  queued in between can lengthen the wait by a frame, never shorten it.

The image runs `run --card /run/td-seat-card --framebuffer /dev/fb0`: the KMS
backend, with fbdev only for a machine that has no card. Its boot evidence is
two stdout lines the compositor prints itself, each flushed and pinned
byte-for-byte by a unit test. `TD-COMPOSITOR-KMS-READY` follows `open_kms`'s
modeset once, carrying discovery's report, both framebuffer ids,
`modeset=ok` (the CRTC read back what was committed), `atomic=1` (the
backend drives the card by atomic commits, its only path), `primary=ID`
(the primary plane those commits drive, which the boot check requires to
be listed as a primary plane in `planes=`), the cursor plane's size as
used (`cursor=WxH`, capped at
`MAX_CURSOR_DIMENSION`; `none` when discovery listed no cursor plane;
`unavailable/REASON` when the planes, the plane's properties, the size or
the images could not be had, or the plane refused the test of an image),
`cursor-plane=ID` (the cursor plane the commits drive, `none` without
one; when `cursor=` is `unavailable/...` the commits still name it, to
keep it clear), and the output geometry and stride the runtime renders
at. The boot check requires a `cursor-plane=` that names a plane
`planes=` lists as a cursor whenever `cursor=` is a size; whether a
driver puts the pointer on its plane at all is checked on hardware.

Discovery's report includes `planes=`, the planes the driven CRTC can
use, read after the atomic capability (`applications/hardware-rendering.md`,
"Atomic KMS and planes"):

- Each plane is `id/kind/fFORMATS/pPAIRS/zMIN-MAX`, with `-` for an
  absent `IN_FORMATS` or `zpos` and `p?` for an `IN_FORMATS` blob that
  could not be read or parsed. A known count carries `+XR24` for
  linear XRGB8888 and `+AR24` for linear ARGB8888 when the blob names
  the exact pair. A format listed only for a tiled layout gets no tag.
- The field reads `none` when the CRTC has no usable plane, or
  `unavailable/REASON` when the card would not describe them. Either
  fails the start, since an atomic commit needs the primary plane, and
  so does a primary plane missing a property the commits set
  (`REASON/missing`).
- On real hardware the line records each plane's counts, linear RGB
  support and zpos range in the `wayland` log. Plane assignment's host
  tests will also need the complete lists of formats and modifiers.

`overlay-test=` reports `ID/zPOSITION/ok` on acceptance, the last
plane id and failure on refusal, or `none` when the probe had no
candidate. A pass does not establish that other layouts will work.

`TD-COMPOSITOR-FLIP-OK
cookie=... flip=ok` follows, once per process, the first completion the
runtime accepts: the frame in flight's, or a recovered frame's late one. A
recovery by modeset alone prints nothing. Each is one write beginning with a
newline, since outside td-svc's capture the console is shared with
unbuffered stderr and the boot check reads a marker only at a line's start.
The `[wayland]` unit logs the pair's output to `/var/log/svc/wayland.log`
and td-svc copies each line to the console behind `wayland: `, so the check
reads the marker after that name. A marker that cannot be written is
logged rather than fatal. The fbdev backend prints
neither. No separate probe subcommand touches the card: it would contend
with the running compositor for mastership.

While the compositor holds the display, the VT and fbcon console is not
visible. Once the backend's framebuffer is on the primary plane, fbcon's
damage lands in a buffer nothing scans out (`drm_damage_helper.c:168`). That
loss is accepted: the serial `ttyS0` greeter remains the recovery console, and
when the compositor exits the kernel's `drm_lastclose` restores fbcon. The
selector's disk-recovery prompt on the VT
(`td-install/encryption/keyboard-console.md`) runs before any compositor
exists, so this loss never reaches it.

The backend unwinds in one order, for a narrower reason than it first appears.
The atomic commit is the only teardown step the kernel flags `DRM_MASTER`
(`drm_ioctl.c:714`); `GETCRTC`, `ADDFB2`, `RMFB` and `DESTROYPROPBLOB` need
no master at all. The restore is an atomic commit, so mastership is released
after it. Unregistering the framebuffer first would not fail —
`drm_framebuffer_remove` disables the CRTCs using it, as the DRM ABI requires
— it would blank the CRTC and leave the restore to turn it back on, which is
a flicker rather than an error. The mode blobs are destroyed after the
restore, by their own guards; a commit that named one keeps its own
reference, so destroying one never changes the screen.

`GETCRTC` reports the mode, framebuffer and position but NOT the connector
routing, so the routing is read the other way round — every connector names its
encoder and every encoder names its CRTC — under the mastership just taken and
before anything is changed. An earlier revision substituted the connector the
backend was about to drive; on a card with two connected sinks that is not the
same set, and restoring to it would leave the other sink dark. The restore
commit is built at open from what was read: the saved mode as a blob of its
own, `ACTIVE`, each routed connector's `CRTC_ID`, the driven connector
detached if it was not routed, and the saved framebuffer on the primary
plane at the saved panning offset, filling the mode, and the cursor plane
cleared. The replay assumes an unrotated primary plane, as fbcon leaves
it on every machine td drives; a rotated one fails the restore, which
says so, and `drm_lastclose` still puts fbcon back. Properties the
backend does not set (rotation, alpha, gamma) are left as found by both
the modeset and the restore. A saved state a replay
cannot express — an enabled CRTC with no primary framebuffer, or a mode with
no connectors — or a saved mode the kernel will not take as a blob is
turned into a deliberate disable rather than sent and silently failed, and
a restore that fails anyway says so on stderr.

The kernel's own backstop is real but conditional: `drm_lastclose` puts the
fbdev client back exactly, and `drm_release` reaches it only when the device's
open count falls to zero (`drm_file.c:440`). The compositor holds the node
open for its life, so on a failed start `CardCrtc`'s restore is the only one;
at exit its descriptors are the last to close, and the backstop runs.

A dumb buffer is unmapped BEFORE its handle is freed, and that ordering is a
property of declaration order rather than of a comment. `ScanoutBuffer` holds
its `MappedRegion` ahead of its `Registration` guard, which unregisters the
framebuffer and then frees the handle, and deliberately has no `Drop` of its
own: a type's own destructor runs before its fields are dropped, so writing
the release there would invert the order it exists to guarantee. The
confinement test pins both the field order and the absence of that destructor,
because either alone permits the bad order.

The kernel does not require this order. A GEM mapping holds its own reference
to the object, so closing the handle first leaves the mapping valid; the order
is kept as hygiene — release in the reverse of acquisition — and not as a
correctness constraint. `unsafe/td-compositor.md` carries the citation.

`DROP_MASTER` is on the roster because opening a primary node
GRANTS mastership: `drm_master_open` makes the first opener master when
`dev->master` is NULL, and fbcon never sets it. So `open_card` releases it
immediately, and `open_kms`'s explicit `SET_MASTER` is the one place it is
taken. The confinement test pins the release rather than the absence of
`SET_MASTER`, which an earlier revision mistook for proof of not being
master. They are issued
through a second entry point, `drm_ioctl`, which retries `EINTR`/`EAGAIN` a
bounded number of times because the kernel's own `drm_ioctl` takes the
mode-config lock interruptibly — that entry point shares the one allow-list, so
the roster stays a single list. Each request number's `_IOC` size field is
tested against `size_of` of the struct it carries, and `DrmModeInfo` is pinned
at 68 bytes separately because it is not an argument but the ELEMENT of the
array `modes_ptr` points at, making its size the kernel's copy stride, and
the exact length a `MODE_ID` blob must have.

devtmpfs creates each `/dev/dri/cardN` root-owned at mode 0600, and td runs no
udev. `td-seatd` therefore assigns the selected card to the compositor account beside
`/dev/fb0`. The compositor opens it as that account, so its
`TD-COMPOSITOR-KMS-READY` marker proves the grant: without it, the open fails
with `EACCES`, which is an error rather than a fallback. The non-root
compositor may `SET_MASTER` because its descriptor was the card's master at
open (`drm_master_check_perm`'s `was_master`).

Discovery gates graphical readiness. A card that exists but offers no
connector with a mode fails `open_kms`, and with it the compositor's start,
like any other card error; only a missing card falls back to fbdev. The native deployment check requires both markers, the `simpledrm` driver
and a non-zero scanout size.

No framebuffer, socket, allocation, process, or filesystem operation passes
through that surface, and no input REPORT: every evdev record td acts on is
read as bytes off an ordinary `File`. One POSITION does, and it is stated
rather than glossed, because a resync is the one moment no record can answer
for: `EVIOCGABS` returns `value` beside the bounds, and the frame published
after a tablet's dropped batch carries it. That is a cursor move — and,
through focus-follows-mouse, possibly a keyboard focus change — sourced from
an ioctl rather than from a file. It is the only one, it happens only at a
recovery, and §2 is where what it means is argued. A touchpad's recovery
publishes nothing. Its motion is scaled by the `resolution` word of the same
answer, so the ioctl sets how FAR a finger moves the cursor, never where.
Which kind a device is comes from sysfs, not from `EVIOCGPROP` or
`EVIOCGBIT`.

The second block consumes one `ReceivedFd` as a `File` with
`File::from_raw_fd`. This serves received SHM pools, keymaps and the client-side
end of a selection transfer. Reopening through `/proc/self/fd/N` can fail across
UIDs or for a socket and would not preserve the original open-file description.
`ManuallyDrop` suppresses the raw owner's close after `File` assumes sole
ownership. No lock is held across the eventual write. The writer
temporarily adds `O_NONBLOCK`, retries against a five-second absolute deadline,
and restores the complete prior status word before closing the endpoint. A
receiver can therefore lose its own transfer but cannot park every later one.

The crate denies unsafe globally; confinement tests pin the allow count, all four
unsafe bodies, the region's `Send` and the absence of `Sync`, syscall numbers,
callers, and the absence of unsafe from every
other target source file. Each developer tool is a separate crate root that
also denies unsafe. Adding a syscall or another scoped allow amends this
document and the repository-wide unsafe inventory.

The standalone demo client creates its frame buffers beside its
own readiness socket, independently of the display socket's owner. Embedded
demo sessions retain their explicitly supplied client runtime. The portal
dialog uses its separate configured human runtime for both initial and resized
buffers.

Received wl_shm and keymap descriptors are consumed through
`sys::take_received`, using the existing `ReceivedFd::into_file` conversion.
The source-pinned consumers are the server SHM pool, client keymap and shipped
descriptor selftest paths. Each removes the number from its raw disposal queue
before adoption; all file reads are positional so their shared offset stays
unchanged.
Server clipboard endpoints use the opaque `TransferEndpoint` File owner.
The server consumes its received descriptor through the existing exact
`ReceivedFd::into_file` conversion; a VM export may instead supply a native
owned Unix socket endpoint. Ordinary forwarding preserves the exact open-file
description. No compositor client adopts a clipboard endpoint; td-term's did,
and left with it for td-ui.

Confinement tests pin each wrapper family to its callers across every module:
descriptor transport to `client.rs`, `conn.rs`, and `server.rs`;
absolute-axis recovery and evdev clock selection to
`input.rs`; peer authentication to `server.rs` and `session.rs`; DRM to
`drm.rs`; descriptor status changes to `conn.rs`; and the
monotonic attention cutoff to `runtime.rs`. The complete family/module
matrix also rejects a wrong-family call from an otherwise admitted module,
and aliases cannot bypass it. The extracted connection is crate-visible,
so its naming roster is separately pinned to `client.rs` and `conn.rs`.

`ioctl(2)` carries thirty-four value-pinned requests. One allow-list refuses
any other value before issuing the syscall. Tests pin each value, the
shared guard, the entry points, and each wrapper's operand shape.
Two values also pin a length: the
size field of an evdev request encodes `sizeof(struct input_absinfo)`, so
`EVIOCGABS`'s 0x8018 prefix and the crate's 24-byte buffer express the same
size. A test holds them together because shortening the buffer without
changing the request number permits an out-of-bounds kernel write.

Client wl_shm pixels are copied with `FileExt::read_exact_at`, and the file
framebuffer is written with `seek` and `write_all`. Each dumb buffer
or private compute object uses a shared read/write mapping at the
offset the kernel returned for that object. `MappedRegion` retains the
construction length and unmaps on drop. The renderer borrows a mutable
slice only outside GPU access. A completed GPU front can also lend an
immutable slice for capture. No pointer escapes. The region is `Send`
and lacks `Sync`. Both borrows are tied to the sole owning guard.
Confinement tests pin these bodies, the `Send`, the mapping construction and
length, and the backend `ScanoutBuffer`'s unmap-before-handle-release
order.
`unsafe/td-compositor.md` records the complete mapping contract.

## 5. Boot and recovery

An ordinary installed desktop starts the compositor with no terminal window.
The person opens `td-term` or `td-term (sandbox)` from the launcher. These
terminals are tracked by the private terminal authority and are not respawned
when closed. A live session opens only the installer initially
(td-install/INSTALLER.md, "Live startup").

PID 1 mounts devtmpfs, procfs, sysfs, tmpfs, and the immutable root.
`td-svc` starts `td-seatd` after root checking, then the paired compositor
and terminal authority. The `terminal` unit names
`/run/td-applications-on-demand` in `unless-exists=`: the init creates that
path on ordinary and live boots, so the unit settles ready without starting
or probing a terminal. The strict compositor and seat-access dependencies
still gate deployment health. On an automated non-live boot the path is
absent, so the terminal starts after the compositor and its private socket
proves a presented frame and a started shell before deployment health runs.
That test terminal and the compositor are restartable with backoff.
Graphical failure never suppresses or owns the serial `ttyS0` greeter;
that remains the recovery console.

The serial greeter remains independent of graphical readiness and can recover
when the graphical daemon fails. The automated deployment-success transaction
strictly requires td-svc to declare the graphical service ready, however, so a
broken UI cannot mark an update healthy or let td-vmm power off before testing
the new boot seam. The
graphical service prints `TD-WAYLAND-READY` only after its first frame has
been submitted and both Wayland sockets are listening. Under fbdev that frame
is written; under KMS it is queued as a flip and may not have landed yet, which
`TD-COMPOSITOR-FLIP-OK` records separately. A separate evidence unit
then validates the private socket's exact registry and completes the first
privileged manager's dialog association and dismissal lifecycle. The td-vmm
system oracle requires both markers and the first client's later
`TD-TERM-READY` marker.

## 6. Required proof

These are the compositor and client proofs. The td-term proof of
[td-term/DESIGN.md](../td-term/DESIGN.md) §6 supersedes the
demo-specific `TD-UI-CLIENT-READY` requirement; the demo's protocol coverage
remains host-side rather than an image-launcher claim. Where a bullet below
says "the boot client" it means td-term. The terminal takes a pointer for
its wheel and consumes every framed event on it, but that is proved by
td-term's host tests over a scripted peer, not by the boot oracle, which
delivers the boot client no pointer input. Nothing about the terminal
requires the capability either: it binds a pointer only where a seat offers
one.

The landing must prove:

- the kernel pins fbdev, virtio-gpu, PS/2, virtio-input, evdev, USB PCI
  xHCI, generic HID, USB HID and hidraw built in;
- interactive td-vmm provides a simpledrm display and keeps ttyS0 on stdio,
- the seat and compositor multicall artifacts are static ELF64 ET_EXEC files,
  and the demo entry point is a relative symlink to that static multicall;
- the seat assigner rejects symlinks/non-devices and verifies ownership/mode;
- the compositor resolves and refuses aliases among its public, private
  portal, and application-readiness endpoints, binds the private then public
  session-admitted Wayland listeners before readiness with independent ceilings
  of 254 public and two private clients, authenticates public peers as uid 1000
  and private portal peers as uid 991, and advertises the exact private
  registry with the privileged `td_portal_manager_v1` the portal dialog binds;
- wire parsing rejects truncation, overflow, invalid object use, and a
  descriptor-less wl_shm request;
- an SCM_RIGHTS-backed wl_shm buffer commits and is copied into the scene;
- a retained shm pool resource survives pool-object destruction in its
  accounting until the last buffer reference leaves, and a resize shares its
  monotonic declared charge with buffers made before it; pool count,
  declarations, scale-1 committed dimensions, synchronized commit caches,
  pending callbacks, and the compound buffer-release queue stop at their
  exact bounds; a callback held for its paint counts against that bound and
  keeps its id reserved until the configure worker answers it when the
  paint lands; ordinary surface destruction retires a full callback ceiling
  and reaches a stalled outbound flush only after releasing the runtime lock;
- the boot client discovers globals, completes both initial and tile-sized XDG
  configure/ack cycles, replaces its buffer at the requested size, receives
  wl_buffer release and a frame callback, verifies its exact keymap
  descriptor, consumes focused keyboard and framed pointer input, redraws the
  resulting model, and remains mapped;
- every tiling command, split geometry edge case, workspace transition, tree
  collapse, fullscreen transition, and Super chord is a deterministic host
  test;
- a group's two presentations are proved against each OTHER over one tree,
  which is what makes them a presentation rather than an arrangement: the
  stack's bands run down and cost a band per leaf, the tabs' divide one strip
  across and cost one band whatever the count, and switching between them
  moves no leaf and changes no key order; the pair of directions that walks a
  run swaps with them while the other pair leaves the group WHOLE, so `Up` in
  a tabbed column does not step to the tab the tree happens to put above it;
  and an overlong title is clipped to its own tab rather than into the name
  beside it;
- a band's presentation buttons are proved where they are, where they are
  NOT, and in the order they take a press: the three slots are adjacent and
  flush to the band's right edge with room left for a name, each answers
  over its own slot while the strip's left stays a drag handle, exactly one
  is lit and it follows the presentation, a long title stops before them
  rather than running under them, and neither a tab too narrow for them nor
  a band too short to draw one carries any — both pinned at the threshold
  and one pixel under it, and the short case as the implication that
  matters, that a band which ANSWERS has all three icons to draw. The FIRST
  window's band carries them, which is the case that used to carry none: the
  hit test is driven over a slot on that band, the lit mark is proved to
  follow, and the choice is proved to reach the container the second window
  opens into. That press is also held to moving no pixel OFF the three
  slots, frame against frame and for BOTH grouped presentations — the
  lone-leaf case is served by one line, and a line can be written for one of
  the two. The claim it carries is about pixels, which is where a run would
  have been felt: the border wrapping the window's own title bar. The
  hand-over is pinned in both directions, neither the workspace keeping a
  copy nor an empty one overwriting the container a window arrives into, and
  a workspace emptied of a grouped lone window hands its grouping to neither
  the next window nor the one after. The stack icon is counted as three
  separate runs of ink at EVERY height a band carries buttons at rather than
  at a sample of them — the reachable set is the gate's threshold up to a
  full band, and dividing by a constant other than the gate's own draws
  three equal bars in the middle of it that a sample misses. Two marks
  merged would colour the same rows and read as one thicker mark, so the
  last run is held thicker than the two above it, with ink on the icon's own
  first and last row and none outside it: a hamburger, an icon sitting short
  inside its rectangle, and one that overran onto its neighbour each pass
  the count alone. The press is driven through the runtime, where it both
  presents the container and takes focus to the band, and leaves NO drag
  live — verified red with the interception removed and again with the press
  allowed to fall through to the band — while an ALT press over the same
  pixels picks the window up instead and runs no command, which is the one
  contract that rested on a single token no test covered;
- a tile's five drop zones are proved as a function — each zone by a point,
  the middle ninth by the points just outside it, the nearest edge by a wide
  short tile where pixels and proportion disagree, and a sweep of the whole
  rect reaching all five — then again through the scene, where a band answers
  two along its run — across for a row, down for a column or a stack, and
  across its own share of the strip for a TAB, where a reading taken the other
  way would answer the same for every point in it and leave half of each tab
  unreachable — and a grouped leaf answers for its shared content rect only
  while it is the one shown; a row of two proves the run's direction is read
  from the tree the drop LANDS in rather than the one it aims at, where that
  row has collapsed, and a whole gesture over a stacked pair proves the same
  seam end to end, aimed where the two geometries give opposite halves; and
  the layout's side proves that a swap trades two windows without moving a
  tile or ungrouping the container it lands in, that it is its own inverse,
  that a band drop keeps its container's axis whichever that is, that a drop
  across the axis MAKES the column a row did not have, and that a group takes
  that same drop into its run instead while the ungrouped column still builds
  the row;
- parsed key chords and complete pointer frames cross the evdev adapter into
  a recording target, while the runtime integration test proves a layout
  command repaints a file-backed framebuffer;
- configure model tests cover initial gating, stale and superseding ACKs,
  deduplication, the remap handshake, hidden state, fullscreen, focus, invalid
  sizes, and backpressure at the outstanding-serial ceiling;
- a worker/dispatch socket test proves an ACK at that ceiling wakes and emits
  the latest deferred layout rather than stalling;
- a real server/client socket test resizes the demo after a second map, changes
  activation without resizing, enters fullscreen, and crosses workspaces;
- wl_seat advertises keyboard and pointer, sends a structurally validated
  self-contained keymap descriptor, repeat information, held keys, and all
  four modifier fields;
- the registry test pins all ten globals by name, order, and version, and
  the dmabuf test pins the conditional eleventh;
- data-device tests pin initial NULL selection,
  selection-before-keyboard-enter and selection-before-sync ordering, no
  re-offer across same-client surface focus, exact per-string, per-source and
  aggregate MIME ceilings, server-created id and retained-offer ceilings,
  source reuse and versioned action errors, deferred DnD, focus-loss
  invalidation, device release, source destruction and departure, stale-race
  EOF, cross-client source replacement, generation-safe id reuse, a real
  descriptor forwarded from
  `wl_data_offer.receive` to `wl_data_source.send` and written through by the
  source, and MIME neutrality: a picture's `text/html`, `image/png` and
  `image/jpeg` offered in order, the second asked for, and a megabyte of
  binary, far past a socket buffer, crossing byte for byte;
- xdg-foreign tests pin fixed-width handle delivery, unknown and
  oversized-handle destruction, inert-object requests, exact invalid-surface
  and invalid-parent error objects, mapped cross-client placement and focus,
  local-versus-foreign replacement, unmap bypass without remap restoration,
  fullscreen exit for both initially parented mapping and mapped reparenting,
  reverse-object-order multi-generation workspace repair, exported-object,
  surface, and client lifetime, one batched delivery for a saturated export,
  and actual imported-object id reuse with a stale generation suppressed;
- portal-manager runtime and scene tests pin a mapped dialog leaving tiling
  for the centred three-quarter frame, workspace retention, single activation
  and keyboard ownership, outside-pointer withdrawal, application-popup
  occlusion, dialog-popup precedence, newest-first hide/reveal, dismissal and
  later-parent preservation. A separate implicit-grab regression proves that
  opening the modal layer preserves an application's owed release while
  filtering its new presses and wheel gestures. Layout and composed-scene
  regressions prove that direct floating preserves fullscreen, focus, and a
  lone workspace's selected presentation, while a child inherits the retained
  home of a parent which is itself floating;
- the exact serialized keymap parses with libxkbcommon 1.11, where an ordinary
  key reports repeatable and an excluded modifier reports non-repeating;
  in-tree tests also pin its delimiter, type, explicit repeat exclusions,
  ordinary-key omissions, symbol, and evdev-code invariants without adding
  libxkbcommon to the target graph;
- focus changes and ordinary evdev keys cross the bounded seat worker in
  order, while pre-registration events and intercepted Super chords do not;
- keyboard model tests cover held-key snapshots, cross-client focus, modifier
  locks, key releases, registration cutoffs, and queue saturation;
- pointer model tests cover enter, leave, motion, cross-client routing,
  duplicate buttons, mid-frame re-grabs, implicit grabs, surface removal,
  workspace cancellation, snapshots, and revision exhaustion; and the presses
  a report handed to a client are pinned in the three shapes a compositor
  gesture turns on — a press taken by a grab that ENDS later in the same
  report, a press over nothing, and a duplicate press that routed nothing;
- every painted help row is driven through the dispatch, both columns
  derived from the result, with the row count pinned; the mouse rows name an
  EFFECT rather than words of their own, though nothing there ties a GESTURE
  to the effect it claims — a keyboard row derives its effect from the
  dispatch and a mouse row has none to derive from, so what each gesture
  does is proved in the runtime instead; the sheet's own tests cover
  toggling, column and card fit, and clipping on an undersized output, and
  runtime tests cover its modal pointer — hover withdrawal and the button
  filter separately, since either alone hides the other;
- the status bar's `/proc` parsing is driven from fixture roots rather than
  the host's own `/proc`, its calendar is walked day by day across a leap
  year, its strip is proved to paint only its own rows and to clip on an
  output shorter than itself, the layout/render/hit-test agreement is
  checked at several output sizes with the bar's rows proved to reach no
  client — which is what leaves a press there for the strip to answer —
  and the runtime is held to repainting only on a changed line and to
  restoring the previous one when that paint fails; the workspace strip is
  proved as its own list — every occupied workspace plus the active one,
  named once and in order, with an EMPTY active one still named — and as
  pixels: the active cell is the same cell's ink and background COUNTS
  exchanged, the status line starts after the cells and leaves their pixels
  exactly as no status line would, and the mark is driven through the scene
  across two switches to prove it follows the layout rather than a constant;
- the UPDATE field is proved from records and a selector as the service and
  td-boot write them: every job step's words with and without a waiting
  update, one bar followed across jobs and a compositor restart, a
  selector that moves before the record does, an empty directory as after
  a boot, a service silent for a minute against one that is slow, and
  records cut, overlong or reworded, or a socket in their place; and the
  line at each width where a field gives way, with the volume's place in
  it, and unchanged at every width without an update;
- the audio field's gestures are proved through the runtime's pointer
  reports and both adapters: a press opens the panel only with the
  authority, once, reaching no client, its report's notch spent; a vertical
  notch steps either way and switches nothing, under the volume's own notice
  too, while another notice, a client's grab, a sideways tilt and the line
  beside the field step nothing; the field is found after a pending launch's
  cell and after multibyte text; the live adapter asks the authority for
  request 30's program and the locked session starts nothing;
- the strip's pointer gestures are proved where the drop onto it is, through
  the real driver: a press on a cell switches to it and picks nothing up and
  reaches no client, a press on the active cell is refused where the state
  afterwards could not tell, a notch over the status line walks either way
  and stops at the end of the range, and each refusal carries the control
  that says it is about the bar rather than about a compositor that swallowed
  every report — a notch over a window, a notch while a client holds a grab,
  and a press and a notch both reaching past a modal portal dialog, with the
  first two proved to have reached the client instead. Ownership is proved in
  the shapes a grab cannot express: a left press rolled onto a button another
  already holds is the client's even though the report ends with no grab, the
  same button pressed AGAIN later in that report is nobody's and does switch,
  and the notch arriving with a last release — a client's grab or td's own
  drag — is the strip's. The model's own answer is pinned per transition
  beside them, claims and duplicate presses included. An Alt-held press on a
  cell switches, since Alt is claimed only where it could pick a window up.
  A report carrying both a press and a notch makes them DISAGREE and lands the
  press, the notch it spends being the one that would have moved the cell under
  it; a report carrying a DROP onto a cell and a notch lands the drop and spends
  the notch, against the release over the status line that names no cell and
  leaves it. That drop carries its own last motion, which is what separates the
  hint read after the re-aim from the one read before it. The walk itself is a
  range test: every workspace reaches every other, a notch back undoes a notch
  forward, and an overshoot clamps rather than wraps. The wheel's own sign is
  pinned beside the protocol conversion it agrees with, tilt included. A menu
  open over the bar takes the press and leaves the notch, which §1 claims and
  neither the strip's tests nor the menus' would otherwise reach: both follow
  from code elsewhere — the dismissal filter and the model's focus — so a change
  to either would flip them silently;
- the focus policy is proved end to end through the runtime in both its
  halves — a hover focuses over an ordinary title band and over a tile its
  client does not fill; a still pointer, a delta clamped away at the edge,
  a modal overlay, a live drag and a held grab each leave focus alone, the
  grab whether or not its last release shares a report with the motion;
  fullscreen and an empty workspace refuse a hover that would reach past
  them; sweeping a stack's bands preserves focus and the displayed leaf,
  and clicking a title selects it; a client press
  focuses where it lands with the pointer still, not over the gap, not
  mid-drag, and where the press landed when a release and a press share one
  report — with the pointer model's press report and `Layout::focus_key`'s
  refusals tested on their own, each positive case carrying a control that
  the same gesture DOES focus, and a failed focus paint proved not to
  swallow the press in its own report;
- scene tests prove pointer hit testing excludes gaps and clipped-away
  pixels while retaining local coordinates for an implicit grab, and server
  tests pin per-region and aggregate retained-operation ceilings;
- evdev tests prove relative motion and logical multi-device buttons flush
  only at `SYN_REPORT`, while EOF, `SYN_DROPPED`, and an oversized partial
  report cannot strand a delivered button;
- an absolute device reaches the target as a PLACE where a relative one
  reaches it as a distance, a place beats a delta within one report, a value
  past the declared range is the edge it went past, each axis is scaled
  against its own range, and an axis a report leaves out is where that device
  last was — including on a FIRST report, where that is the position the
  kernel gave at open, on a frame carrying nothing but a BUTTON, and across
  the reset a dropped batch performs — where a device that can be re-asked is
  placed at where it went during the gap even if nothing follows the recovery,
  and one that cannot be asked keeps what it last said; the scene's half is
  proved separately,
  where the two
  ends of a range land exactly on the first and last pixel of the output, and
  the composed claim is proved over every column of six resolutions passed
  through a flooring coordinate conversion and required to come back as itself —
  which is the reachable-edge claim itself, and the one that would have gone
  unnoticed had either half been proved alone; the axis position and range
  are proved to be read from the first three of `input_absinfo`'s six words
  and the resolution from the sixth, adjacent `__s32`s an index cannot
  distinguish at runtime;
- a touchpad is classified from sysfs only as POINTER, not DIRECT, with a
  finger tool and no pen, and every missing or garbled bitmap leaves a
  tablet; its single-finger travel is a distance scaled by resolution or
  span with the remainder carried. Two fingers scroll on one axis without
  moving the pointer, a new contact and a hover move nothing, a clickpad
  press is delivered while contact keys are not, a short stationary tap
  clicks once, a palm or recent typing suppresses the contact, and
  a discard forgets contact keys and named axes so neither a lost key nor a
  newer snapshot moves the pointer;
- a batch of 32 pointer reports delivers 32 frames and takes one paint, a lone
  report is painted without waiting for a second, a record split across two
  reads is carried rather than parsed short, an interrupted read resumes, and a
  flush failure closes the device only after releasing its pressed buttons;
- a failed flush and a failed repaint both leave the paint owed, so the next
  flush retries it rather than closing the device on a stale screen;
- a run of banded paints resends the whole image on the 240th paint and no
  sooner,
  and a tiling command resends it immediately, so foreign pixels fbcon left on
  the device cannot outlive either bound;
- framebuffer tests pin the damaged band exactly: an unchanged scene writes
  nothing, a one-pixel pointer step writes td's own cursor's 13 rows, a diagonal
  step writes 14 — both figures are the FALLBACK cross's, and a client cursor
  is as tall as its image up to the maximum dimension, so the band is a
  property of what is being pointed with rather than of the compositor —
  a full-size output writes under 2% of its image, a banded sequence
  leaves the device byte-identical to one full write of the same scene, and a
  failed write resends everything even though the scene did not change;
- pointer wire tests cover checked fixed-point coordinates, event payloads,
  shared serials, version-gated frame and release, cursor roles, queue
  saturation, and leave/frame/delete ordering;
- a threaded server/client socket test binds keyboard and pointer, receives
  focus, motion and button delivery, releases the resources, and tears down
  the live registrations;
- software composition clips surfaces to tiles and never indexes outside a
  frame;
- the image contains all three binaries, the service order is checkable, and
  the compositor runs as uid 993 and its clients as uid 1000;
- existing serial boot checks remain green.

## 7. Testability contract for tiling

The keyboard-driven tiling shell is a pure policy layer. Workspaces own
split-container trees, and leaf containers own mapped XDG toplevels. Layout,
focus, move, split, fullscreen, presentation, and workspace operations are all
deterministic
state transitions over ordinary Rust data. They do not read devices, sockets,
clocks, or global process state. Geometry calculation consumes explicit
output dimensions and returns placements that tests inspect without a
framebuffer.

Linux evdev readers and Wayland connections will remain adapters around that
state machine. Parsed input events, generated serials, and elapsed time must
cross those adapters as explicit values. Tests use file-backed framebuffers,
byte-backed evdev records, Unix socket pairs, and injected serials or
deadlines. A concurrency test synchronizes the state it needs with messages or
socket events; elapsed sleeps and scheduler luck are not correctness
conditions.

Connection teardown is the existing example: the read side preserves a peer
reset as a distinct result while an orderly close remains a zero-length read.
Event writes record disconnected client state, and the dispatch loop consumes
all three outcomes without depending on which side of a socket race wins.

Layout notification follows the same rule. Runtime mutations publish only
when mapped-view geometry or state changes. The capacity-one channel
coalesces bursts without losing the latest snapshot, and a stop flag plus the
same wake channel terminates the configure worker without polling or sleeps.
The configure tracker is a pure state machine whose tests inject serials and
view states; socket tests cover only encoding and cross-thread delivery. The
keyboard state machine similarly consumes explicit focus, key, and modifier
values and returns routed events. It has no evdev, socket, file, clock, or
global serial access. Runtime tests cover focus routing and bounded queues;
protocol tests cover XKB descriptor and event encoding, while one narrow
threaded socket test proves registration, delivery, and teardown compose.

Every layout operation has table-driven model tests covering focus, geometry,
tree collapse, and conservation of mapped views. Each tested command sequence
checks the global invariants: one occurrence per mapped surface, live focus
and fullscreen references, and no degenerate split containers. Input parsing,
chord state, pointer coalescing, scene composition, and runtime repaint each
have a separate adapter test, so failures identify the seam they cross.
Protocol tests then prove that a Wayland commit maps pixels and that teardown
removes them. Target selftests cover the packaged binary and td-vmm covers only
the final device, service, and boot seams. This keeps policy failures
reproducible as fast host tests while retaining an end-to-end proof of the
shipped image.

The pointer state machine consumes explicit time, hover target, grabbed
target, and button values and returns per-client event frames. It has no
evdev, layout, socket, serial, file, or clock access. Scene hit testing maps
the current software-cursor position to those explicit targets. Runtime tests
compose both models with bounded subscriptions; socket tests cover only
encoding, registration, ordering, cursor roles, and teardown.

The demo UI follows the same split. Its model consumes typed keyboard updates
and complete pointer-frame slices, has no socket, descriptor, filesystem, or
clock access, and increments one checked revision per visible transition.
Bitmap painting consumes an explicit XRGB slice and dimensions and clips every
glyph. Model tests cover focus, held-state bounds, transactional rollback, and
revision exhaustion; raster tests pin deterministic pixels, clipping, glyph
coverage, the XRGB byte, and state-dependent pixels. Client adapter tests
separately cover exact and growth-raced keymap descriptors, split and
coalesced event framing, descriptor association and cleanup, event validation,
frame boundaries, and one-in-flight render coalescing. One real server/client
socket test composes keyboard and pointer delivery, a changed framebuffer,
wl_shm replacement, release, and callback completion.

The launcher follows the same boundary. Its pure model consumes typed actions,
owns the query and matching indices, and returns an optional launch request;
its renderer consumes an explicit frame slice, dimensions, and stride. Input
tests route parsed launcher chords and the complete accepted character set
through a recording target, while runtime tests prove overlay repaints do not
mutate the tiling tree. Process policy turns a launch request and explicit
paths into literal argv, with its active-child ceiling tested independently.
Every overlay pixel is clipped to the computed card rectangle, including on
an output too short for its normal layout. No launcher model or renderer reads
input devices, sockets, clocks, the filesystem, or ambient environment.

## 8. Limits of the UI stack

General Wayland toolkit compatibility is not claimed beyond the globals
[applications/wayland-gap.md](../applications/wayland-gap.md) lists. niri,
PipeWire, Xwayland and a C desktop stack are no part of td's UI.

The demo client has no `/bin` name, service or launcher role in the image;
its personality stays reachable in the compositor's store output for
lower-level protocol tests. The compositor keeps the pinned Unifont face,
its importer and the Unifont index over td-font's validated PSF2 face for
its chrome's fallback and its attention request.

td-term is its own program over the td-ui client toolkit, governed by
[td-term/DESIGN.md](../td-term/DESIGN.md).

## 14. Visual and end-to-end proof

The terminal's proof is [td-term/DESIGN.md](../td-term/DESIGN.md) §6.

- the control channel is proved through a real socket and a real runtime, not
  a parser and a mock: a request crosses the kernel, moves the session, and is
  read back through the same socket that ordered it, since what a caller can
  SEE is the whole of what this surface promises. The accept loop outlives the
  connection, so one caller's answer is not the end of the listener; a refusal
  crosses as a refusal and leaves the session where it was; a request with no
  terminating newline is one request; a flood longer than the limit is refused
  rather than buffered; stock peer admission is tested before a request can
  change the workspace, while development sockets retain mode 0600;
- every request the parser takes, the help text names, and every request the
  client can spell parses back to what wrote it — one list, walked in both
  directions, so the two halves of the protocol cannot drift;
- a client's own title cannot write a record of its own: the report's one
  attacker-chosen field is stripped of control characters, and the proof is
  that a title containing a newline and a well-formed `window` record leaves
  exactly one `window` line;
- the third name dispatches in the BUILT artifact, proved on the target by an
  argv no other personality accepts, since a name that merely executes would
  exit zero if it fell through to the compositor;
- the compositor STARTS the listener. Nothing else can see that: `td-ctl help`
  needs no session, the recipe compares an `exec=` string, and the crate's own
  socket tests build their own listener, so deleting the call left the feature
  dead in the image with every test green. It is pinned in the source;
- each policy's mode is asserted against literal 0600 or 0666, and the
  cross-UID policy separately requires the kernel human peer;
- the conversation's deadline ends a read that a partial line would not, and
  the same read waits when the deadline has time left, so what ended it was
  the bound and not the shape of the request;
- a run of failed accepts does not bury the caller after it, which is
  reachable at all because `accept` takes the connections rather than the
  listener;
- a title cannot forge a record for a reader that is not Rust: the line and
  paragraph separators, the bidirectional overrides and isolates, and the
  zero-width characters are each refused by name, while ordinary text in other
  scripts is not touched;
- the compositor's own failure crosses as `unavailable` and exits 1, an
  answer with no terminating newline is refused rather than read as a success,
  and an over-long request is answered with the limit it broke rather than
  dropped;
- every verb the PARSER takes is named by `USAGE`, read out of the parser's own
  source, since one list feeding the help text says nothing about the other
  direction — a verb added to the match and not to `USAGE` shipped
  undocumented before this;
- the shell is told where the socket is, which takes the `[wayland]` unit, the
  `[terminal]` unit beside it, and td-term's `session::environment` — td-ui's
  `pty::spawn` clears the environment, so the child gets exactly the list it
  is given and nothing inherited;
- `--control-socket` reaches the option it names, and the control socket is
  one of the four in the alias walk. Nothing else reaches either: dropping the
  endpoint from the walk, and storing a path the flag did not give, both left
  every other test in the crate green;
- the ANSWER is written under the deadline as well as the request read under
  it. The read half's absence hangs; the write half's was silent, and
  replacing the bounded loop with `write_all` passed;
- an answer already received survives the error that follows it, asked of the
  read directly because `td-ctl` renders its own request and so cannot send
  one that provokes the close; and
- a report body that stops mid-record is refused rather than read as a
  shorter report, which either the deadline or the socket's write timeout
  can leave behind;
- the `output` line's `windows=<n>` agrees with the records under it, which
  is what catches a body abandoned cleanly BETWEEN records — the case the
  terminator cannot see;
- an order aimed at a NAMED window moves that window and not the focused one,
  proved with two windows because with one they are the same act; an
  addressed `focus` shows the workspace the window is on, and an addressed
  `send` does not;
- an addressed `focus` on the workspace ALREADY in view moves the focus,
  which the first version of that test did not prove: it sent the window to
  an empty workspace first, and `Layout::map` focuses what it maps, so a bare
  workspace switch satisfied it and deleting the focus call left the suite
  green;
- a named window behind a FULLSCREEN one is revealed, not reported focused
  while it stays hidden — the refusal `Layout::focus_key` raises, discarded
  by a hand-composed focus that moved the view and answered `ok`;
- a window on screen that cannot be tiled is refused by name rather than
  called nonexistent, and is reported as `floating` before the caller asks,
  while a dialog that has been dismissed is absent rather than floating;
- a grouped parent's addressed `focus` reaches the child constrained above it,
  as a click on it does, and a split tile beside its child does not;
- an addressed `send` of a window with a parent is refused and names the
  family's ROOT, rather than answering `ok` for a move the family repair undid
  inside the same request; sending that window takes the family, and naming
  the immediate parent of a child two deep would hand back a second refusal;
- a family whose root is itself floating is refused in ONE answer that says
  so, rather than pointing at a window refused on other grounds;
- an addressed `send` to the workspace a window is already on is `ok`,
  including for a window that is family, where the refusal would otherwise
  answer first and call a state that holds an error;
- an addressed `move` on a family moves the window a pointer CLICK would have
  moved, which is the case that tells `reveal`'s choice apart from the focus
  the settle would have imposed anyway;
- a `layout` answer cut to its status line is refused, which the count alone
  cannot catch: it is byte for byte a successful order's answer, so the check
  is told which request was sent. An order carrying a report is refused the
  same way, and so is a report missing its workspace or open-with line;
- an app id carrying the text `title=` does not capture the title field from
  a reader that splits on the separator the record is written with;
- an app id lives and dies exactly as a title does, across all three
  teardowns and across a second client that keeps its own;
- a handle lives and dies exactly as a title does, across all three teardowns
  and across a second client that keeps its own, and survives BOTH an unmap
  and an ordinary repaint — the two commits that look new to the surface map
  and are the same window to a caller holding its name;
- a retired handle names neither the window it named nor the one that took
  the same Wayland key afterwards, for every addressed verb, with the
  replacement and a bystander left where they were;
- a commit the scene refuses mints nothing and spends nothing, so a name
  belongs to a window that took pixels and not to one that tried;
- an exhausted counter stops naming rather than repeat a name, and the
  unnamed window is left out of the report rather than reported under one;
- an id has ONE spelling: a leading `@`, digits, no sign, no padding, no
  second sigil, and no `@` that is not the first character; and
- the address this channel retired is refused as retired where an address
  could have been written, and nowhere else — a second argument, a
  `workspace` number, and a word that never looked like one keep their own
  complaints.

## 15. Control channel

A keyboard and a pointer are how a person drives this compositor. Section 15
is how a PROGRAM does. `td-ctl` is a third name for the compositor artifact,
selected by argv[0] beside `td-ui-demo`, and what it does is
write one line to a Unix socket and print what comes back.

The normal deployment channel orders the layout and, with the paired
authority, carries td-software's application requests ("Application
requests" below). `lock-state` answers `locked` or `unlocked`, whether
the lock surface (td-login/TOKEN-LOGIN.md, "Session lock") is up, on the
same admission as `layout`; a session that never locks answers
`unlocked`. The session's removable-media watcher reads it before it
mounts (td-disks/DESIGN.md, "Removable media"), and `td-ctl` accepts
only those two words. `resume-state` answers `resumes N frames M` on
the same admission: the suspends resume detection has seen in this
generation and the public paints submitted while the last one's lock
was owed ("Session lock and login-key entry" item 7), both zero outside
the paired profile; `td-ctl` accepts only that line.
`gpu-stats` is available while unlocked on an output with initialized
live compute, including after it disables itself. It reads the
[presentation counters](#presentation-counters) without starting a
diagnostic, taking the card or requesting a frame.
`dmabuf` answers, on the same admission, a count
line and one record per window in `layout`'s order: its handle, its
client's commits held on a fence and run of expired fences, whether its
own surface shows a client dmabuf, that dmabuf's landed copy's middle
pixel as `rrggbb` (`none` before a copy lands), and its app id, last and
cleaned as `layout` cleans it. It is the state the dmabuf boot check reads
("Private dmabuf snapshots"), so the check asks the compositor
what it holds rather than looking at the screen. A sampled pixel is a
window's content, which the control channel has no business telling, so
only the dmabuf test boot answers `dmabuf` — the compositor in its test
mode, naming vgem's node ("A dmabuf is imported"), set once at start;
every other boot refuses it as it refuses a verb it does not know, locked
or not. Disposable `headless`
sessions also offer separately enabled input and public capture, specified in
[AUTOMATION.md](AUTOMATION.md). Neither grant can be enabled by a request or
reach physical-origin trusted attention.

### Personal job notices

`job-failed NAME` and `job-clear NAME` use the same human-only admission
as `lock-state`. NAME follows [td-jobs](../td-jobs/DESIGN.md#one-file-per-job).
No command, log or error text is accepted. A failure shows `Job failed:`
and that name on the ordinary bar for its usual four seconds. While the
display sleeps, a resume lock is pending, the desktop is locked, secure
attention is active or another notice is visible, the compositor answers
`unavailable` so the service can try delivery later. A repeat of a visible
notice leaves its time alone. A clear removes only that job's notice.

### Why a socket and not a protocol

A caller here has no surface, no buffer and no registry. It is a one-shot that
asks a question or gives one order and exits, so a Wayland extension would be
a protocol binding for a client that does not otherwise exist, plus a registry
global, plus a version negotiation, to carry a line of text.

The separate socket also decides WHO can reach it, which an extension could
not. `td-jail` names the authorities it passes into a confined application one
at a time — Wayland, the session bus, PulseAudio — and this socket is not
among them, so an application cannot drive the session that confines it. An
extension on the public Wayland socket would be reachable by everything that
can open a window, and a confined Firefox could then read every window title
on the machine and move the windows of every other program.

### Off unless asked for

`--control-socket` is optional, and absent means no socket is bound and there
is nothing to reach. The way to turn the surface off is not to configure it,
which is the only kind of off that cannot be got wrong.

The shipped image asks for it, and reaching the SHELL takes three steps rather
than one, because inheritance does not do it. The `[wayland]` unit passes the
flag and exports `TD_CONTROL_SOCKET`; the `[terminal]` unit exports it too,
being a sibling service rather than a child of the compositor and so
inheriting nothing from it; and `pty::environment` carries it into the child,
since `pty::spawn` CLEARS the environment and sets exactly the list it is
given. Miss any one and `td-ctl` needs `--socket` on a machine that already
knows the path. All three name the same recipe constant, so a session cannot
advertise a socket it did not bind.

A bind that fails is FATAL, like the Wayland listeners and unlike the status
bar. The first draft reasoned from the bar — a session you can see beats one
that refused to start — and that was the wrong analogy: the bar is a
decoration, and this is an endpoint whose name the session hands to every
program it starts. `remove_stale` already clears a socket nobody answers, so
the only way past it is a path something LIVE owns; carrying on there would
advertise that path while somebody else answered on it, and a caller would be
told, with the session's authority, whatever the incumbent said.

### Access control

The stock control socket uses the shared session policy: mode 0666 beneath
compositor-owned directories, with exact human kernel credentials checked
before reading a command. The public and private Wayland listeners and
application readiness use that same policy. Bind/chmod timing grants no
protocol access to a peer that fails admission.

Direct development sockets remain mode 0600 in private runtime directories.
`socket::publish` is reserved for the human td-ui-demo client (td-term
publishes its own, [td-term/DESIGN.md](../td-term/DESIGN.md) §4);
compositor application evidence uses the policy-aware `publish_while`.

### Damage for compute output

The CPU swap chain and the two private compute slots accumulate the
same bounded damage regions independently. Each output reports every
change, including paints displayed by CPU fallback. Unknown contents
require a whole repaint. Compute takes the clipped bounding rectangle
once so overlapping damage never blends a layer twice. A submitted
slot starts accruing new damage immediately. Losing the submission or
abandoning the result invalidates that slot. A reset invalidates both.
Trusted drawing must be repaired before the slot is used again.
Bind a fixed pair of disjoint output mappings. The compute path
plans the selected slot's repair into caller scratch and encodes one
complete command buffer before invoking the sender. Only that sender
may upload commands and submit. The host model exercises client
leases. Live composition uses only stable copies.

The test-only compute submission path uses a fresh read fence from the server
for each leased linear input. A zero-timeout poll must report only
readability. A busy input keeps its last stable, privately staged
pixels or placeholder and leaves a repair pending. Each staged image
has its own blend mode. Placeholders are opaque. Refuse the frame
if even that image is unavailable. Hold both the descriptor owner
and the runtime lease through compute completion, including missed
deadlines. Once compute signals, an uncertain KMS outcome can retain
only the output. Ambiguous compute work stays pinned through the session or until
confirmed reset retirement. The owner must retain the corresponding
device mappings and private staging storage for the same duration.
Polling cannot prevent a subsequent client write or implicit wait.
Live imports still require a bounded submission path.

The host display test routes signalled compute jobs through the same
single KMS queue, cursor handling and frame cookies as CPU commits.
Its recording CRTC uses two private framebuffer IDs. Only the owning
compute output can retire a matching flip. The CPU shadows are invalid
while a compute frame is on glass. A fallback paints the entire CPU
frame and supersedes any outstanding compute result, even if that
result signals after the CPU flip retires.

On a compute commit error the test disables compute and returns
the reserved cookie, even with a staged cursor. It never retries that
commit without the image. A blocking modeset onto a fresh dumb buffer with the
cursor hidden displaces an uncertain or stalled compute flip. A failed
modeset can have changed scanout before readback failed. Keep the
replacement immutable across retries and reject stale completions.
If a reset invalidates the replacement, finish the displacement with
the cursor hidden and force a full repaint before exposing a shadow.
Reset retirement and resource recreation remain separate requirements.
Cursor changes travel with pending compute work. Over a healthy idle
compute front the test queues a cursor-only commit with no primary
properties. It retains the front slot for watchdog recovery. Only a
matching cookie and still-valid front allow completion or a blocking
restore of that same framebuffer and cursor. A reset requires fresh CPU
displacement instead. Cursor motion never retires a compute slot.

### Live composition

Admission is per GC IP. On an amdgpu card with a reset context,
require validated gfx1103, compute ring zero and compatible IB
alignment. The active mode must fit a 16 MiB page-rounded buffer.
Register a private pair as in the diagnostic, require both primary
tests, then map both and a shared staging object. Retain the separate
CPU swap chain. Setup failure leaves CPU rendering available.

Only a scene that allows clipped painting can split its paint.
Use the CPU painter's placement, coverage, clip expansion and layer
order. Clear the repair on the GPU unless an opaque client covers it.
Copy CPU-rasterized title bands from private staging, then fill border
strips on the GPU, unfocused before focused. Read a visible crop directly
from a completed private GPU snapshot at its original frame pitch, adding
its handle to the batch. Stage other crops from stable CPU snapshots.
The staging budget is two
page-rounded frames and 24 dispatches. If decorations prevent the batch
from fitting, discard the unsubmitted plan and retry once with CPU
background and decoration painting on the idle slot.
For opaque shared-memory crops at least 256 pixels wide, the first
pass can replace one solid horizontal band of at least 256 KiB with
a GPU fill. Verify every byte of that band in the private snapshot.
Scan at most two page-rounded frames of crops. Use the unsplit copy
on retry. This works on ordinary td-term and td-web buffers without
granting clients device access. Client-side rasterization stays on CPU.
The private staging object may retain packed pixels from shared-memory
and landed dmabuf snapshots between consecutive batches. Give each
private snapshot a process-unique version and replace it before
lending writable bytes, even on failed
refills. Exhaustion disables reuse for subsequent versions. Require
the same packed byte offset. For unchanged shared memory a contained
crop can use the earlier pitch and an adjusted source address, even
when fills move the dispatch index. Reserve the entire earlier crop
through the batch. Retry with compact packing if this prevents a fit.
For a dmabuf also require the same dispatch index and source crop.
An equal version needs no upload. For a dmabuf, remember the previous
version and the bounding rectangle of the last successful landing.
When that previous version is resident, repack just the intersection
of that rectangle with the crop. Clear this history before any writable
borrow. A failed read or a missed version requires a full crop upload.
Changing the client buffer alone leaves the private snapshot intact.
No client storage or fence enters staging.
Packing only advances, so earlier writes end before a retained crop.
Forget the previous table on a failed plan, strip-only write, whole
repair, CPU paint or device loss.
Clipped subsurfaces and popups participate in the same walk.
One ordered batch copies opaque layers and blends premultiplied ARGB.
The public status strip is an opaque final copy. Rasterize it into
packed staging with the same CPU painter. If the client layers leave
no room, draw the bar after the fence. A background fill alone can
repair an empty desktop, including a region vacated by the last window.
Cold slots take the same initial fill and public strip as a populated
desktop.
Charge status changes to the top rows of each slot. When those rows
are all the slot owes, stage just the strip with its clipped software
pointer. Leave the rest of that primary untouched. A cold slot or one
with older damage below the strip still needs the scene walk.
There is no client BO, fence, shader, address or command in the job.
An unreadable layer, exhausted budget, unsupported scene or empty
batch falls back to CPU. A CPU paint invalidates both compute repairs.

The paint polls only this private submission, using zero-timeout fence
queries and short sleeps for up to 4 ms after submission. This costs
runtime lock time. The budget cannot bound kernel execution or
scheduling delays. A late job retains the upload and its output. A later paint
can retire its fence but can never present it. After a timely signal
and clean context query, draw any remaining foreground including
the software pointer. Queue that framebuffer and any staged cursor
together. A matching flip establishes the completed front. Cursor motion alone
keeps the same primary. A stalled commit restores the signalled
framebuffer and cursor by modeset. A reset invalidates evidence and
requires CPU repaint, using a black replacement for a stalled stale
compute commit. Ambiguous failures disable compute through teardown.
If the kernel may have taken a flip, reserve its cookie and cursor,
paint an independent CPU replacement and invoke recovery immediately.
Only a confirmed modeset retires that replacement. A failed readback
keeps the exact replacement immutable across retries. An event for
the original flip cannot release it. Only an actual compute flip
completion can log `TD-GPU-LIVE Gfx1103 flip=ok`.
The first CPU paint after GPU display rebuilds the whole CPU target.
An asleep CRTC wakes on CPU storage. Private screens always use CPU
storage.

### Presentation counters

`td-ctl --socket /run/td-compositor/1000/td-control gpu-stats` answers
one decimal `name=value` per line in the fixed order in `gpu::Stats`.
The client checks every name, count and line ending. Subtract two
reports on the same compositor process for an interval. The counts
saturate and persist across display sleep and lock. Totals cover the
whole output, including CPU activity on private screens. They contain
no client identifiers, addresses or pixels.

- `disabled` is 0 or 1. `gpu_flips` and `cpu_flips` count matched
  primary flip events. Cursor-only commits, modesets, unchanged CPU
  frames and superseded or reset-invalidated GPU jobs earn no flip.
- `submitted` counts successful compute submissions. `queued` counts
  accepted GPU display requests. `fallback` counts live paint attempts
  routed to CPU, including unsupported scenes and disabled compute.
  A display wake bypasses live paint. `late` counts submissions that
  missed the fence deadline, even if already signalled when polled.
  `busy` counts later paints still waiting for one of those submissions.
- `upload_bytes` counts client pixels packed into staging in bytes.
  `shm_fill_bytes` counts bytes replaced by solid fills and
  `shm_reuse_bytes` and `dmabuf_reuse_bytes` count bytes reused in
  place for each kind of snapshot. `upload_us`
  includes the search and packing. All include work discarded before
  submission. `dmabuf_layers`
  counts staged and direct dmabuf crops. `direct_bytes` counts the latter
  in bytes. `submit_us` measures submission calls,
  `wait_us` the initial wait through the last fence check before
  queuing or falling back.
- `helper_jobs` counts dmabuf copy attempts, including failures.
  `helper_gpu` counts successful GPU jobs. A preliminary repair and
  any retry are part of one job.
  `helper_us` measures the helper call and `lock_us` the following
  wait to regain the runtime. `landed`, `read_bytes` and `read_us`
  count successful snapshot updates, memfd reads plus bytes the CPU
  restores from earlier snapshots, and landing time. `direct` counts snapshots
  landed in GPU storage. `gpu_repairs` counts those landed after a
  GPU repair. The repair's elapsed time is in `helper_us`.

Times are cumulative wall microseconds, truncated per measurement.
Workers can overlap. These are neither CPU times nor a video frame
counter. A paint can combine several copies or reuse an earlier one.

### Offscreen GPU diagnostic

`td-compositor gpu-selftest` is an alias for `td-ctl gpu-selftest`.
The verb takes no arguments. Only an unlocked paired session with an
amdgpu reset context can queue the test. Admission consumes the one
opportunity for that compositor process. A successful reply means the
worker started. The worker launches the immutable sibling
`td-gpu-selftest` with the environment cleared, a duplicate of the
authenticated card on stdin, a private stdout pipe and stderr in the
session log. The helper arms a parent death signal and confirms the
supervisor still holds the pipe before GPU access. It never accepts
a device, program or pixels from the
requester.

The supervisor holds no runtime lock while spawning or waiting. After
fifteen seconds it requests termination and reaps the child. This allows
time for 367 submissions and nine full readbacks while bounding a slow
run independently of the per-fence timeout. A blocked
kernel operation can delay that reap and retain the card. The fixed
[diagnostic](../td-gpu/DESIGN.md#offscreen-diagnostic) uses private
offscreen storage and reports its result in the log. It never paints,
flips, imports client buffers or changes the renderer selection.

After a successful helper exit the worker tests a separate pair of
private linear XRGB8888 framebuffers for compute output. It requests
write-combined GTT storage using the driven mode and CPU stride.
The worker neither maps these objects nor writes to them. Both registrations
stay live while each is tested as the primary plane's sole `FB_ID`
change with `TEST_ONLY`. The plane, property, dimensions and stride
come from the session modeset. The worker drops both before logging
success and unwinds on failure. This checks acceptance of the layout
without pinning the objects for a live flip or changing the display.
The test runs outside the runtime lock and can
fail independently, including when the output is asleep.

### One line in, one answer out

One connection carries one request and one answer, then closes. The request is
a line, bounded, ending at the first newline OR at end of input, so a caller
that writes and shuts down is answered exactly like one that terminates its
line. The answer is a status line followed by a body only a question has, and
the newline that ends it is REQUIRED: without that rule a truncated `ok` — a
compositor killed mid-write, or something else entirely on the path — reads as
a success carrying no report.

The compositor reads into a caller buffer with room for the longest
request (2,048 bytes for `grant` and `revoke`, 1,024 for other verbs)
and one byte to distinguish a newline from overflow. Parsing borrows
the line. If a diagnostic cannot reserve space, the compositor sends
`unavailable out of memory` without allocating and closes the connection
before dispatch. The next caller has a fresh allowance. Status framing
writes the existing report separately under the same deadline, after
the runtime lock has been released.

For `layout` and the test boot's `dmabuf`, the placement walk feeds
a fallible snapshot under that lock. The snapshot borrows window titles
and application ids while formatting the complete answer. If a snapshot
or report reservation fails, the compositor discards the partial body
and sends `unavailable out of memory` as its only status. The same
refusal applies to `lock-state`. No report imposes a new window limit.

The BODY is terminated on the same argument, one level down. Every record the
report writes ends in a newline, so a body that does not is one the compositor
abandoned part way through — which either the deadline or the socket's write
timeout can leave behind. A client that read it anyway would print a shorter
report and exit 0, with the missing windows indistinguishable from windows
that are not there. A truncation landing exactly on a record boundary is
caught by the window count and the records a report owes in place, and one
cut to its status line by `ask`, which knows a question was asked ("The
report").

THREE statuses, not two. `ok`, then `error <text>` for a request that was
wrong and `unavailable <text>` for a compositor that could not. They are apart
because the fixes are: one says correct the command, the other says look at
the session. A poisoned runtime and a paint that failed are the compositor's,
and reporting them as refusals sent a script to check its own spelling. The
status is a line of its own so a script can branch on it without reading the
report, and `td-ctl` turns it into an exit code: 0, 2 for a refusal, 1 for
`unavailable` and for never reaching a compositor at all.

Callers are answered one at a time. A control request is a line and an answer,
and the alternative is a thread per caller whose only purpose is to let two
callers reorder each other's orders. The runtime lock is taken for the command
and the report and released before the answer is written, so a caller that
stops reading cannot hold the session still.

Serial makes the BOUND load-bearing, and the bound is on the conversation, not
on a syscall. A socket timeout restarts with every `read`, so a caller
trickling one byte just inside it holds the thread for the request limit times
the timeout — with this loop serial, that is every other caller's wait as
well. An absolute deadline covers the read and the write together; the socket
timeouts stay, because they are what unblocks a single stalled syscall, and
the deadline is what bounds a caller whose every syscall returns promptly and
slowly. The answer is written by a loop of its own for the same reason:
`write_all` retries partial writes without a bound, so a caller reading one
byte at a time would keep every write fast and the whole answer endless.

### The vocabulary is the keyboard's

Every ordering request is one `layout::Command` the keyboard already sends:
`workspace` and `send` are `SwitchWorkspace` and `MoveToWorkspace`, `focus`
and `move` are `Focus` and `Move`, and `fullscreen`, `present` and `group` are
`ToggleFullscreen`, `SetPresentation` and `ToggleGrouped`. They go through
`Runtime::command`, the keyboard's own path, whole-output damage and all: a
scripted tiling command is the same gesture as the typed one and must not
repair the screen a different amount.

This is a way to SAY what the keyboard says, not a second vocabulary of things
to say. A control channel that could do what no key can would be a second
implementation of the layout to keep in step with the first.

### Naming a window

`focus`, `send` and `move` each take a second form that NAMES the window to
act on: `focus @12`, `send @12 4`, `move @12 left`. The id is the one `layout`
prints, so a caller feeds the report straight back in without transforming it.

The `@` is load-bearing, not decoration. `send <1-9>` already means "send the
FOCUSED window there", so a bare number would leave `send 7` ambiguous between
that and "send window 7", and resolving it by counting arguments would pick
one reading of a request the caller could not have known was ambiguous. With
the sigil the two forms are told apart by SHAPE, and a word that begins `@`
and is not a well-formed id is refused as a bad id rather than falling through
to the other form — otherwise `send @x 3` would complain about a workspace
number. The `@` must LEAD: a word holding one somewhere else is not an attempt
to name a window, so `move 1@2 left` is answered about the direction it fails
to be rather than about an id nobody wrote.

One spelling per window, which needs more than `u64::from_str` gives. That
accepts a leading `+` and any number of leading zeros, so `@5`, `@+5` and
`@005` would be three names for one window, each reached silently; `@@5` would
be a fourth. All of them are refused, and `@0` with them, since 0 names no
window and a malformed-id answer beats telling a caller its window is gone.
A caller assembling an id by pasting `@` onto a number is told, rather than
quietly agreeing to something it did not mean — and two callers comparing
notes cannot disagree about what they addressed.

The address this replaced answers for itself. `send 1:5 3` is refused as the
retired `client:object` form, naming the form and the shape that took over,
rather than as an unreadable workspace number — which would send a caller to
correct the one word in the line that was right.

This is the half the first increment left out, and it made the report half
useless. `layout` handed out an id per window and nothing consumed one, so a
program could read the whole arrangement and then still only act on whichever
window happened to be focused. "Put the browser on 3" meant counting `focus
right` presses off the report and hoping nothing moved in between — a race
against the person at the keyboard, in a channel built for programs.

It does not break the rule above, once the rule is read correctly. The claim
was never that a caller may only do what a KEY can do; it is that the channel
adds no arrangement behaviour of its own. Naming a window is the POINTER's
gesture — clicking one is exactly "focus this one" — so both halves already
exist and neither is reimplemented here. What no key can do is spell which
window it means, which is a limitation of the keyboard, not a property of the
layout.

An addressed `focus` or `move` SHOWS the window's workspace first.
`Layout::focus_key` only accepts a leaf of the shown workspace, so the
alternative is not "focus it where it is" but "refuse", and focus that leaves
the window invisible is not focus. A directional `move` goes the same way for
its own reason: a direction is defined against the arrangement on screen, and
applying one to a workspace nobody is looking at would rearrange what the
caller cannot see.

An addressed `send` does NOT move the view, which is the same rule the
unaddressed one already follows: sending a window somewhere is not a request
to look at where it went. It reaches `Layout::move_key_to_workspace`, which
the workspace strip's drag already uses, so a window can be moved off a
workspace nobody is looking at without that workspace being left inconsistent
— `unmap` clears its fullscreen and hands focus on.

A window the caller names that is not there is an `error` and not an
`unavailable`: a stale id is the caller's to fix, and reporting it as the
compositor's failure would send a script to inspect a session that is working.
`Layout::is_arranged` is what answers, rather than `workspace_of` alone —
`homes` deliberately remembers an unmapped window so a client that maps again
lands where it was, so it answers for windows that are in no tree.

A window that IS there and cannot be arranged gets its own refusal, naming the
reason: a portal dialog is drawn, routed input and listed by `layout`, and
`Layout::float` takes it out of the tiling tree, so every addressed order
refuses it. Answered as "no window", the caller was told an id the report had
just handed it was imaginary — the one refusal it cannot act on, because there
is nothing to spell differently. Which windows those are is in the report as
well, so a caller can see it coming rather than discover it by being refused.

An order aimed at a window that is FAMILY reaches the family, and the report
says which windows those are. The compositor keeps a parent and its
constrained children on one workspace, and keeps the topmost overlapping child
above the ancestor it shares, and those two rules are older than this channel:
`focus_surface`, where a pointer click lands, follows the same chain through
`topmost_parented`, and `enforce_parent_layout` runs inside every `settle`. So
naming a grouped parent focuses the child on top of it, exactly as clicking
the parent does — and where the two do not overlap, which is every ordinary
split tile, nothing is followed and the window named is the window focused.

`send` is the one that had to change rather than be documented. The repair
puts a mapped child back on its parent's workspace, so an addressed `send` of
a child made the move and unmade it inside one request while answering `ok`.
It is refused now, and the refusal names the family's ROOT, because that is
the window the caller should move: sending it takes the family, by the same
repair. The root rather than the immediate parent, because the parent of a
child two deep is refused for the same reason its child was, and a remedy
that hands back a second dead end is not one. A root that is ITSELF
unarrangeable gets its own answer for the same reason: a portal dialog can be
a parent, and pointing at one would send the caller to a window refused on
different grounds, so the refusal says the family cannot move at all. A root
the report could not NAME is neither refusal but an `unavailable`: a retained
relation's parent is a mapped toplevel and every mapped toplevel has a handle,
so reaching that arm means those two records disagree, which is the
compositor's to report and not the caller's to respell.

The alternative — moving the family when the caller named one member — does
more than was asked, and the alternative to that, letting the child go alone,
is a compositor rule this channel does not get to suspend.

Asking for the workspace a window is already on is answered before any of
that, and is `ok`. A caller that asks for a state and finds it has succeeded,
and a family shares a workspace, so asked the other way round a script that
reached a state and then confirmed it was told its own success was an error.

`parent=<@id>` is in the report for that reason, empty when there is
none. Without it a caller could see neither the relationship nor a reason for
the answer it got, which is the same argument `floating` is here on. It is
filled by `Runtime::control_snapshot_in`, because the scene holds the
arrangement and the runtime holds the relationships. One lock covers
both, so they describe one instant.

The id is a HANDLE the compositor mints, not the window's Wayland identity.
It is minted the first time a toplevel takes pixels, counts up from 1, and is
never reissued, so a handle whose window is gone resolves to nothing rather
than to whatever came after it. A number nobody has been given yet is a
different thing from a number given back: `@99` in a session that has minted
twelve windows is refused today and may name a window later, and that is the
promise kept rather than broken — a handle never comes BACK.

The counter is checked, not saturating, and that choice is the guarantee.
Saturating at `u64::MAX` would hand one name to every window minted after it,
so two live windows would answer to one address and a stale one would reach
whichever the map ordered first. Running out mints NOTHING instead: the window
is unnamed, the report leaves it out, and no caller can address it. That is
the same trade this channel makes everywhere else — a missing record beats a
wrong one. `Scene::control_snapshot_in` omits a window it cannot name.

That closes the residual the first increment recorded and could not. `object`
is a Wayland object id, and a client may reuse one once it has destroyed the
surface holding it, so an id read from an old report could in principle come
to name a DIFFERENT window of the same client — undetectable from inside the
compositor, which keys its own scene by that pair and has no birth serial to
compare. A handle has no such case to detect. Addressing was cut over rather
than extended: there is one way to name a window, and the recycling-prone one
is not it.

A handle survives what the WINDOW survives, which is not what the surface
entry survives. An unmap drops the scene's entry while the window goes on
existing — it is remembered by `homes` so a client that maps again lands where
it was — so minting on "the scene had not seen this key" would rename a window
behind a caller holding its name, which is the exact failure the scheme exists
to prevent. It is minted on first sight of the key instead, and a hidden
window that comes back is still `@12`.

It dies with the window, at the same three moments a title does: the toplevel
is destroyed, the surface is destroyed, or the client departs. The first is
the one that matters most and the one an unmap alone must not trigger — a
second toplevel created on the same `wl_surface` is a different window, and
inheriting the dead one's name would be the recycled-id confusion one level
up. Zero is never minted, so a reader that defaults an absent number gets one
that resolves to nothing rather than to the first window of the session.

The Wayland pair is still reported, as `object=<client>:<object>`, and is not
an address — nothing accepts it. It is there for a person correlating this
report with a protocol log or with a client's own view of itself, which is
what it was good for once addressing stopped using it.

A name that survives its window is also what the launcher increment needs: a
caller that asks for a window to be CREATED has no id to be told until it
exists, and a name minted once is one that can be handed back afterwards
without a race against whatever the client did to its object ids in between.

`send` moves the focused window and leaves the view where it was, which is
what the keyboard's `MoveToWorkspace` has always done. It is the one answer in
the vocabulary a caller might expect the other way round, so the help text
says which it is and a test pins it.

The image's first scripted callers use that vocabulary and nothing finer. The
`[applications-workspace]` unit switches to the applications' workspace
before any of them starts, `[shell-workspace]` switches back to the first
once all are decided, and Firefox maps only after that: a new window goes to
the active workspace, so mail, news, web and pdf share the second and the first
stays the shell's and Firefox's, whose tiles the physical-input oracle binds.
This is placement by the map rule, not by focus or identity: the windows do not
exist when `[applications-workspace]` runs, so there is no id yet to address a
`send` to, and naming them afterwards would mean a unit's shell parsing the
`layout` report for ids, which is exactly the finer vocabulary this paragraph
opens by keeping out; the unaddressed `send` would have moved whichever window
was focused when the unit ran, the shell's if the client had just exited; and a
switch moves nothing. What remains is a keystroke at the console inside that
bracket, which would switch the view and land a window elsewhere; the autotest's
`[placement-evidence]` unit reads the `layout` report (the first workspace
active, the first and the applications' occupied and no other, one window record
on the first by its own fields) and reports that itself rather than leaving it
to a later phase's geometry.

### The report

`layout` is the only question. It answers with one record per line and
`key=value` fields in a fixed order: an `output` line, a `workspace` line
naming the active workspace and the occupied ones, an `open-with` line, and
a `window` line each. Occupancy is derived where the on-screen strip derives
it, so the numbers a person reads off the bar and the numbers a program reads
off this cannot disagree.

The `open-with` line is on every report, `open-with shown=<yes|no>
rows=<names> settled=<yes|no>`: whether the open-with card is up, the
handlers it offers in row order, comma-joined, and whether a key or press
would be taken now, its settling quiet past ("Open with"). The rows are the
compositor's own handler names, or `session` for a session's card; the file,
the link and the caller the card shows are
not reported. It is how a boot oracle knows the card is up and when its
press would pick, which it reads here rather than off the screen's pixels,
and reading it starts no wait. `td-ctl` requires it in its place after the
`workspace` line, as it requires that one: a report cut before it says
nothing of the card, and is not read as one without a card.

Read the first line of `td-ctl --socket /run/td-compositor/1000/td-control layout`
twice while moving the pointer under load. Subtract the counts on the
same compositor process. They saturate and survive display sleep and
clock resets. The maximum covers the whole run.

- `cursor_deadlines` gives five comma-separated counts of watchdog
  ticks that took a due cursor deadline, in disjoint ranges of delay
  from that deadline. In microseconds the ranges are 0–499, 500–999,
  1000–1999, 2000–2999 and 3000 or more. `cursor_max_us` is the largest
  delay in whole microseconds. The tick includes time waiting for the
  runtime lock. A frame that took the change before the tick, or an
  immediate commit, gives no tick sample.
- `cursor_moves` counts hardware cursor moves with a prediction and
  a valid flip completion reporting a nonzero sequence. `cursor_late`
  counts how many of those completed one or more vblanks after the
  predicted one, allowing for counter wrap. Coalesced motion keeps
  only the last staged move. Its prediction stays with it even if
  another flip is in flight, the commit must retry, or a client frame
  carries it. A late move alone does not identify a late watchdog.
  A driver reporting sequence zero has no phase and gives neither
  tick nor move samples.

The `output` line carries `windows=<n>`, the number of `window` records below
it. That closes the truncation limit the first increment named and left
standing: the status line's terminator catches an answer that stops
mid-record, but one abandoned cleanly BETWEEN records read as a complete,
shorter report, with the missing windows indistinguishable from windows that
are not there. The degenerate case was an `ok` with no records at all. A count
leading the body is what a reader checks it against, and it costs one field.

`td-ctl` checks it, which is what makes it load-bearing rather than
decorative: `split_answer` refuses an `ok` body whose `windows=` disagrees
with the `window` lines under it, and refuses one that carries no count at
all. Emitting a number nobody reads would have left the hole open while the
design recorded it as closed. It is read off the `output` line rather than
recounted from the records for the obvious reason — a count derived from what
arrived agrees with what arrived however much was lost.

The check is told WHICH REQUEST was sent, which the count cannot supply for
itself. A `layout` truncated to its status line is `ok\n` — byte for byte what
a successful order answers — so judged on shape alone the emptiest truncation
of all passed as a working compositor with nothing on screen. `ask` knows what
it asked, so it says; a question's answer must carry a report and an order's
must not, and each is refused when it carries the other.

A report owes all four of its record kinds, in order: the `output` line
first, because it carries the count everything else is checked against, then
the `workspace` line, then the `open-with` line, then the windows. The bar's
line is derived from the same arrangement the windows are, so a body without
it is not a shorter report but a broken one; the `open-with` line is on every
report, up or not, so a body cut before it says nothing of the card rather
than that none is up. They are the two records the count is structurally
unable to notice missing.

The cost is that a `td-ctl` carrying these checks refuses a `layout` from a
compositor older than the count, or older than the `open-with` line. They are
one binary, so that pairing takes a session still running an executable the
store has replaced, and the refusal says the body declares no window count,
or carries no workspace or open-with line, rather than failing quietly. Worth
naming because these are where the two halves of this protocol can disagree
about what an answer looks like. An older `td-ctl` reads a newer report: it
checks the workspace line and counts the window records, and the
`open-with` line is neither.

Every window carries a rectangle, including one on a workspace nobody is
looking at, where it is where the window WOULD be: a hidden workspace is laid
out for the same output as the shown one, so the answer exists and refusing to
give it would be a second rule to explain. `visible` is what says which.

`fullscreen` is asked of the LAYOUT and not of `ViewLayout`, whose own flag
means "draw this undecorated now" and is therefore false for every window
nobody is looking at. Reported from that one, a hidden fullscreen window came
back as an ordinary tile whose rectangle covered its whole workspace and
overlapped its neighbours' with nothing in the record to explain it.

`floating` says the window is ON SCREEN and outside the tiling tree, which
today means exactly a portal dialog. Both halves are asked: `unmap` leaves
portal membership alone, so answering from membership said "floating" about a
dismissed dialog that is in no report and on no screen, sending a caller to
look for a window to close. It is here because the addressed orders
refuse one, and a report that lists a window while every order aimed at it is
refused owes the caller the reason. It is a property of the arrangement, not
of the client: `Layout::float` is what put the window there, and the report
answers from the same set the refusal does, so the two cannot drift into
disagreeing about which windows are arrangeable.

`title` is last on its line and runs to the end of it, because a title has
spaces in it and a field that could eat the next one would have to be quoted.
It is also the one field a CLIENT chooses, and therefore the only way into
this report from outside: a title carrying a newline would otherwise print a
`window` record of the client's own writing. Control characters are replaced
rather than dropped — a title of nothing but tabs is still a title that is
there, which is not the same answer as a client that set none — and the length
is bounded.

Control characters are not the whole of it, which the first draft assumed.
`char::is_control` is category Cc and stops there, and two more kinds matter.
U+2028 and U+2029 END A LINE for readers that are not `str::lines` — Python's
`splitlines` among them, and a program in Python is exactly the reader this
report is for — so a title carrying one forges a record there while looking
harmless here. And the bidirectional controls and zero-width characters change
how a line READS without changing what it holds, which is the objection the
carriage return already answers. Those are named as a list rather than a
category test: this crate has no Unicode tables and will not grow one for a
label field, and ordinary text in every script has to survive, so an ASCII
allowlist would be a worse answer than a named set.

`app_id` IS reported, which is a change: the compositor used to keep a
client's app id only long enough to compare it with the boot observer's
expected one, deliberately retaining no client text of that kind. It is
retained now, on exactly `title`'s terms and for exactly `title`'s lifetime —
bounded on arrival, dropped by the same three teardowns, and empty meaning
absent.

The reason is addressing. An id is stable while a window lives, and since
handles it is stable for longer than that, but it is still a number the
compositor made up: it means nothing to a person, differs every boot, and
differs between two runs of the same session, so a caller told to move "the
browser" has nothing to match on. `app_id` is the only name a client offers
that a caller could know in advance. Retaining it is
a real widening — a second client-chosen string held for the life of the
window — and it is worth it because without one the addressed forms above can
only be used on windows the caller already watched appear.

It is sanitised harder than `title`, for a reason of position rather than of
content. A title is LAST on its line and runs to the end of it, so it may keep
its spaces; every field before it has to be a single token or the fields after
it stop being where a reader expects. So whitespace is replaced as well as
everything `reportable` refuses. A real app id is reverse-DNS and has none;
this is for the client that sends one anyway.

What sanitising deliberately does NOT do is forbid `=`. It is ordinary in no
app id and harmful in none, and refusing it would mangle a legitimate value to
protect a reader that is reading wrong. A record's fields are separated by
spaces, so a reader takes `" title="`, with its leading space, exactly as the
line is written; one that hunts for the first `title=` anywhere finds a value
a client put inside its own field. That is a reader bug and not a hole — the
client can only write within the field it owns, which is the guarantee the
sanitising actually makes — but the trap is easy enough to fall into that a
test pins the honest reader's answer rather than leaving it to this
paragraph.

Retention does NOT change what the boot observer does: that comparison reads
the argument rather than what is stored, and is untouched. The one ordering
subtlety is that retention happens BEFORE the observer's early return. The
observer returns immediately when no application is configured, which is every
ordinary session, so retaining below it would have stored an app id only on
the boot-observer path and left the report empty exactly where a caller uses
it.

### Application requests

td-software (td-software/DESIGN.md) asks for an application's cache and
operations here, and the compositor forwards each over its private channel
to root td-authd as request `24` (td-authd/DESIGN.md, "Application
requests"). The six requests each name one application in the registry
grammar, one to 64 lowercase letters, digits, `.`, `_` and `-`, first a
letter:

- `status NAME`: root's last read of the application's status and what
  root is running on it;
- `install NAME` and `update NAME`: have root run the application's
  check, which install and update both are, and the only way an
  application is installed or updated;
- `remove NAME` and `delete-data NAME`: have root remove its payload,
  keeping its data, or delete the data of a removed application;
- `launch NAME`: what the card's application entry does, for an
  application of the launcher table: raise its mapped window, or, when
  root's installed set says it is installed, ask root with `0d NAME` to
  start its unit and show the launch on the bar. A launch never
  installs (td-software/DESIGN.md §4.1): with no window, one root says
  is not installed is an `error`, `NAME is not installed; install it in
  td-software`, and before root's first answer, when the card shows no
  application either, or while root's row for it says not installed but
  may change, as just after an install, an `unavailable` to ask again
  shortly; either asks root's installed set again. On a live boot it
  goes to root, which refuses it. A name outside the table is
  refused as having no launcher entry. Behind the lock surface, where
  the card cannot be pressed, it is an `error`. Its `ok` is the press
  handled: a window raised, `0d` queued for the worker, or a launch
  already pending joined; an `0d` the worker's queue could not take is
  an `unavailable`.

`status`, `install`, `update` and `remove` also accept a declared runtime's
td name. Root selects `runtime-cache` for those names, which are reserved
against application registry names; `delete-data` refuses for runtimes,
and runtimes have no launcher entry. The wire framing is unchanged.

The compositor validates the name and names nothing else; root, not the
compositor, holds the account, the program and the deployment check. An
operation is answered `ok` once root has started it: it runs on as root's
own process, so the answer says nothing of how it ends, and a caller asks
`status` to learn. A second operation on a name while one runs, or while
root's last read of its status shows another writer at work, is an
`error`, as is a live session's request; root's want of a recent read to
start one on, or of room among the names it follows, is an
`unavailable` to ask again shortly. A status answers `ok` and a body
of three lines and then td-app's record as root relayed it:

```text
operation=none|install|update|remove|delete-data
last=none|VERB<TAB>ok|VERB<TAB>failed<TAB>REASON
record=unread|current|older|failed
```

`operation` is what root runs on the name now, `last` the last operation
that ended and its refusal, and `record` whether a record follows and
whether it was read after that operation ended (`current`) or before
(`older`, while a new read runs). The compositor checks root's answer's
shape, the record only as newline-ended printable lines; td-software
parses the record itself. A malformed answer ends the paired generation,
as every malformed private-channel answer does. `td-ctl status NAME`
prints that body, read to at most 8 KiB.

The control thread does not hold the runtime lock while it waits. It
hands the request to the authority worker through a capacity-one queue
of its own, so a full queue is an `unavailable`; the worker takes one
such request a turn, after the physical queue's, so a program on the
control socket cannot hold the slot that secret attempts and keyboard
launches need. It waits for the worker's answer for at most three
seconds, inside the conversation's five, less half a second to write
it. A request the wait gave up on may still have reached root,
which is why an operation's outcome is read from `status` and never
inferred from the conversation. `launch` takes the runtime lock as the
card's press does. Without the paired authority, as in a direct
development session, every application request is an `error`.

The control thread reserves names and grant paths before queuing
them. It formats a cache status or grant listing in the same
request's allowance before sending any bytes. A failed reservation
discards the partial answer and returns `unavailable out of memory`.
The acknowledgements for started operations, launches and completed
grant changes are static, so acknowledging success cannot run out
of reply storage.

The control socket admits only the human's kernel credentials, so any
program running as the human can make these requests, and the
repository user accepted that in exchange for no secure prompt
(td-software/DESIGN.md §3, §7): such a program can start a download,
remove an application's payload or delete an application's data, never
reach the human's files, a system location or another account. td-ui's
confirmation dialog in td-software guards against a slip, not against
that program.

### Grant requests

The human lists, adds and revokes the directories of the home an
application's or a sandbox's account is granted, and sets a sandbox's
network (WORKLOADS.md, "Grants"), here, and the compositor forwards each
over its private channel as request `2c` (td-authd/DESIGN.md, "Grant
requests"). `KIND` is `application` or `sandbox`:

- `grants KIND NAME`: the account's directory rows, `ok` and, for a
  sandbox, a first `network<TAB>off|host` line, then one
  `ro|rw<TAB>DIRECTORY` line each, in the table's order;
- `grant KIND NAME ro|rw DIRECTORY`: add the row, or change its access,
  `ok` and `added`, `changed` or `unchanged`;
- `revoke KIND NAME DIRECTORY`: remove it, `ok` and `revoked`;
- `network sandbox NAME off|host`: give the sandbox no network or the
  host's, `ok` and `changed` or `unchanged`. An application's network is
  its declaration's: `network application` is refused by name.

`DIRECTORY` is the rest of the line after the single space that ends
the access or the name, spaces and all, one to 1024 bytes, relative to
the home, with no control character: one is refused before anything is
sent, td-ctl's own parse included, so a newline cannot end the
directory early. A line that begins `grant ` or `revoke ` may therefore
be up to 2048 bytes; every other request keeps the socket's 1024.
`workspace` is refused by name: a workspace takes its views from its
launches' plans, never grant rows (WORKLOADS.md, "Grants"). The
compositor checks the grammar and bounds alone, and that a listing's
network byte is the one its kind has; the
path's rules, the account's admission (an application's declaration, a
sandbox's ledger row) and the source's checks are root's, whose refusal
is an `error` carrying its reason. A grant changes what the account's
next launch publishes, never a running jail. A sandbox's next launch
through root applies its directory grants and network policy
(WORKLOADS.md, "Launch path").

They travel the application requests' capacity-one queue, one a turn
after the physical queue, and wait for the worker's answer at most four
seconds, root's three-second bound on the table's writer and a margin,
inside the conversation's five less half a second. A listing longer
than one frame is paged: the worker asks from the next row until it
holds the count root stated, and a page whose count, network or listing
digest differs from the first's is an `unavailable` to ask again. The worker
carries physical requests over the same wire, so a listing asks no
further page once four seconds have passed since its first, when its
caller has stopped waiting, and is an `unavailable` too: with the page
then in flight, at most about seven seconds of root's writer runs a
secret attempt or keyboard launch can wait behind (td-authd/DESIGN.md,
"Grant requests"). Root's writer not running, or not
answering within its bound, is an `unavailable`: the table may have
changed, and a listing says. A live session's request is an `error`,
and without the paired authority every grant request is one too.
`td-ctl` prints the body, read to at most 40 KiB, with any control
character, or one that reorders or hides text, in a listed directory
shown as `?`, as td-software shows it: only a row root's validator
refuses, held inert, can carry one. It refuses a sandbox's listing
without its network line first, and an application's with one. A grant
is not elevation: it delegates the human's authority over the human's
own files and network, so it takes the human's credentials at this
socket and no secure attention, and any program running as the human
can make one (td-login/THREAT-MODEL.md).

### What it deliberately is not

It does not subscribe, so there is no event stream to keep in sync and no
second consumer of layout changes to keep the first honest about; a caller
that wants to know when something changed asks again. It does not close or
kill windows: a control channel that could remove a client's window would be
an authority over other programs rather than over the arrangement of them.
The one way it starts a program is `launch`, above, which is the card's own
activation of a launcher table application.

It does not let a caller name a window by anything the CALLER chose. The two
names it accepts are the compositor's own handle and, for matching, the id the
client gave itself; there is no label a caller can attach to a window and use
later. That matters for the one case this channel is worst at — launching
several identical terminals and telling them apart afterwards — which no field
in the report answers today.

## Private terminal authority client prerequisite

`--terminal-authority stdin` selects the root-created private channel in place
of `--terminal-client PATH`. Exactly one is required. Authority mode's card is
the launcher table's; an application's entry activates its existing Wayland
surface and never invokes a program. When it finds no surface it asks the
authority, with request `0d` and the application's name, to have root start
the application's supervised unit, named after it
(`applications/updates.md#flathub-applications`), answered at once and
leaving no handle; the compositor never sends the retired `0e`. The
card's Install row asks with `22` and the name for td-software opened at
that application, and `23` for root's installed set. While the bar shows
a launch from the card, the worker asks `0f` with the name the launch
started for the unit's state on each turn of its loop, at most every 250
ms, and root starts at most one status read a second whatever the rate.
The image selects this client through the paired service at UID 993. The
direct launcher remains available for host development.

The authority card also offers `td-term (sandbox)`, searchable by sandbox,
private home or terminal. Selecting it opens a filterable card of sandbox
profiles. The authority worker asks `31` for their workload UID offsets and
resolves their names from the ledger. Choosing a row sends `27` and its
two-byte big-endian offset. Root starts the human terminal running
`/bin/td-sandbox shell NAME` through the normal readiness and handle path.
Direct host mode omits the sandbox card.

The person's own entries are listed with `37` when the card's runtime starts
and once for each opening of the card. The card opens at once with the names it
had. Root answers `b7 00` while the person's program still reads the file, and
the worker asks again every 20 ms until the listing or `ff 02` comes, serving
everything else in between; it then puts the rows on the open card itself,
without waiting for the status tick, and the selected row stays selected. An
entry is started with `38` and its name, and the row of a wrong line with a
bare `38`; both leave a handle like any other program. td-term tells the person
in a window what became of an entry's program. What it cannot tell is on the
bar: an entry that was not started, and a poll's `82 02` for one, which is
td-term's own failure.

Before opening the framebuffer or starting any worker, the client verifies one
thread, identical service uid/gid columns in 1..=999, and only inherited fd
0/1/2. It checks their existence before descriptor enumeration can reuse a
missing standard fd. The root authority verifies the exact configured
compositor identity against the enrolled session. Both ends complete the
kernel sender-pinning greeting before this process starts a worker or could
delegate an endpoint. The application protocol then completes its version and
session-admission handshake before graphical startup proceeds.

One worker owns the channel and every process handle. Input submits ordinary
terminal launches and an application's supervised start, the
private VM bridge may submit a fixed task-terminal launch, and physical
input submits secret attempts through a capacity-one nonblocking queue; an
already-pending request is a reported refusal, never an input-thread wait.
The control socket's thread submits td-software's application requests
(`24`, §15 "Application requests") through a second capacity-one queue,
which the worker takes from once a turn after the first, so control work
never fills the slot physical input needs. An application request
carries a one-slot reply the worker answers once, without waiting,
whether or not the control thread still listens.
The worker serializes starts and polls one retained handle per loop iteration.
It waits at most 250 ms for a new request before polling; sustained launches
can poll sooner, and each wire exchange spends its bounded deadline.
With no handle the regular `1f` menu query is the heartbeat. Root also
advances launch housekeeping on that query. Sixteen retained handles bound
its table. Completed handles retire exactly once, reused/nonmonotonic handles
and malformed responses fail the generation, and capacity/spawn failures are
reported without retry. A send failure may follow delivery and is never
permission to repeat a launch. Losing the worker or either channel peer exits
the compositor unsuccessfully so paired supervision replaces the generation.

The original stdin remains open and private for the compositor's lifetime.
Authority-mode launch requests never reach CommandSpawner; all ordinary
terminal processes are created by the root authority through td-login. The
task variant is a distinct paired-protocol request and carries no directory bytes.
After td-login drops credentials, the authority's terminal-exec stage resolves
the validated primary account and selects `/home/NAME/src/td-vm/work`. The
compositor neither reads nor removes human-owned readiness paths. It observes
new terminals as ordinary Wayland surfaces. The paired secret extension
carries only typed operation descriptions and acknowledgements; no master or
credential bytes enter the compositor. Before graphical startup opens input
or accepts clients, preparation clears old volatile releases and must finish
within five seconds. The worker polls an active secret operation at most
250 ms apart, including during terminal traffic.

The client compiles the exact td-authd channel/sys sources under its private
authority module. Their fixed syscall/descriptor contract is
`unsafe/td-authd.md`; `unsafe/td-compositor.md` explicitly includes those two shared
function-scoped allowances. Safe client code owns the queue and handle
policy; the existing Wayland/PTY transport receives no authority
descriptors. Host and target-producer tests exercise wire refusal,
bounded lifecycle and a sender moved to a worker after the greeting.
Linux attaches `task_tgid(current)` credentials, so moving the channel
to another thread retains the pinned process; a forked child remains a
different sender and is refused. This is tested, not inferred from
numeric PID equality.

The launcher table is consumed by Runtime::set_launcher_table for the scene
card. LiveInputTarget handles a table application's activation before calling
the terminal backend; the backend's non-terminal refusal guards accidental
use.
Direct backend construction only validates options and allocates empty state.

The target-recipe feature selects paths generated only in the target build
sandbox, as in td-jail. Host tests and clippy use default features and all
host targets; --all-features is not a supported host source layout. A separate
staged-layout compilation and the target producer test the generated paths.
The producer compiles the session tests from the real main crate and runs
authority, secret-client and physical-selection cases. Source confinement
and the large render/terminal specification fixtures remain host tests;
they are not staged into this target session fixture.

Worker failure always ends the paired generation, including loss of the input
owner during startup. That failure can race the main thread's more specific
startup diagnostic; preserving the paired lifetime takes precedence. It never
turns an uncertain request into a retry or leaves a live unauthenticated UI.

## Dedicated compositor socket ownership

The stock session launches the compositor at service UID/GID 993 through
its private td-authd pair. td-seatd gives that identity mode-0600 framebuffer
and evdev nodes, and creates `/run/td-compositor/1000` mode 0755 below a
root-owned parent. Human runtime `/run/user/1000` remains mode 0700.
A human-identity boot probe requires permission denial opening every input
node and the framebuffer. No existing descriptor survives deployment reboot.

Authority-mode public Wayland admits kernel peer UID 1000, the live
installer wizard's service UID 990 (td-install/INSTALLER.md "Live
startup") and the exact application UIDs in the root-owned immutable
deployment policy, loaded once at startup before accepting clients. The
wizard is a display client like an application, never the human. Its
account exists on installed systems too, where nothing runs as it: only
root can enter a service account, so admitting it on every boot keeps the
compositor free of boot-profile parsing and grants no one else anything.
Control and application-readiness sockets admit only kernel peer UID
1000. Socket
mode 0666 permits cross-UID connection, while the peer check supplies
session admission. The private portal listener instead admits only the
dedicated portal UID 991; it does not apply human-session admission
first. The portal keeps its dialog buffers in its own 0700 runtime and
transfers descriptors directly. The physical attention screen below
supplies immutable enrollment and unlock presentations before token I/O. Host-development direct mode retains its
private socket permissions.

In authority mode the advisory application-exit socket in the same
directory accepts only application peers from the deployment policy.
The kernel peer UID selects the application name and the launcher table
supplies its display name when present. Only one byte followed by EOF
within bounded reads is understood (M for memory limit, C for crash,
K for killed, F for failure). No text, command or identifier crosses
this socket. One worker reads reports before taking the runtime lock.
The unlocked bar shows the notice as for a hotplug event. Delivery is
best effort and confers no authority.

The session policy is the only additional caller of the existing
peer-UID wrapper. Public Wayland uses application-session admission;
control and readiness use human-session admission. Neither accepts a
caller-supplied identity, and missing, unreadable or malformed
deployment policy refuses compositor startup. No new raw syscall is
introduced.

The physical-input boot also runs `probe-terminal-authority` as the human
after initial application placement. It arms only with the exact
`td.firefox-input=1` kernel token. The host supplies Super+T, waits for a new
focused terminal window and its generation-specific private readiness socket
(the real td-term first-frame/PTY readiness), then supplies Control+D. The
probe requires the new window and socket to disappear while baseline windows
remain before publishing `TD-TERMINAL-AUTHORITY-OK`. Three exact console
markers, a kernel record on a line's end aside, gate the host stages.
Each guest stage has 30 seconds and the
oneshot has a 90-second backstop, including Unix connect stalls. This is a
controlled stock-image integration regression, not adversarial process
attestation or secure attention. Normal boots skip it without synthetic input.

The human seat-access evidence checks actual read denial on the framebuffer,
the card when present, and current input nodes. It does not require
late-arriving nodes to have already received the compositor's ownership; a
root-owned unreadable node still satisfies the privacy check. Initial seat assignment retains its
separate ownership/readiness probe. This does not add compositor hotplug.

Public Wayland, private portal, control and readiness sockets reject other
UIDs with EOF before protocol I/O. Each Wayland listener reports its first
rejection and at most one aggregate diagnostic per minute, including the
latest error and the count since its previous report. Control and readiness
peer refusals remain silent. Admission failures cannot produce an unbounded
Wayland log stream. The controlled terminal probe deliberately rejects
unexpected extra toplevel windows or launches, preserving the initial browser
fixture.
Native popups are not toplevel rows in the control layout.

The terminal creates its shared-memory buffers in the parent of its own
readiness socket. That writable client directory is independent of the
compositor-owned display socket directory; startup and resize use the same
client directory. A bare readiness filename without a directory is refused.

## Physical secure attention

**The menu's rows.** Below the title, in this order: `U: UPDATE FROM
TRUSTED MAIN`, `V: CREDENTIAL STORE`, `W`, `I`, `K`, `L: LOCK SCREEN  D:
DISPLAY OFF` (one row), `B`, `H`, `S`, the power row and `ESC TO
RETURN`. The menu draws only rows that apply,
packed 36 pixels apart from 312 on 1280x800 (title at 276): `W` while a
credential write waits, `I` while an installation waits, `B` while the
selectors name a previous system, and `H` while a settings change waits,
a request went unapproved or the intake refuses. The others always
show. The first three come from the `af FLAGS` suffix of root's
five-byte `1f` answer (td-authd/DESIGN.md, "Elevation operations").
The worker asks once each turn and validates the `9f QUEUE COUNT`
prefix and suffix together before publishing. Until its first answer,
and in the direct profile, `W`, `I` and `B` show. The menu reads the
answer as it opens and keeps it for that lifetime. Only the drawing follows it: a
hidden row's key still asks root, which says when nothing waits, so an
answer a turn behind hides a row but never refuses a request that just
arrived. With every row shown the twelve are 410 pixels tall at double
scale, start at 176 on 800x600 and close to a 17-pixel pitch from 0 on
320x200. A malformed `af` suffix or any flag outside bits 0 to 2 ends
the paired generation.

**The update key.** A fresh physical `U` on the menu, under the menu's
rules, selects trusted main's update with no prompt and no Enter
(`td-update/ADMIN.md`, "The attention menu's U"; principle 7's fourth
exception), but only as an approving Enter would: stamped at least
`APPROVAL_SETTLE` (500 ms) after the menu's own paint completed on
glass, with no Ctrl, Alt or Super held. Opening the menu records that
paint's presentation (`Runtime::attention_menu_shown`, the first paint
showing it); a target without one never offers `U`. An earlier `U` ends
the lifetime as an unbound key does, so neither habit (`U` was the
store's unlock) nor a `u` in flight with the chord starts a build the
person did not see offered. The private client claims the lifetime's
commit before it sends anything, so an Escape that wins sends nothing,
then sends root's `2e 00` as a fixed slice and, from the authority
worker's ordinary turns, `2e 01` until root says how it ended, never
starting again: `ae 04` shows `UPDATE FROM MAIN STARTED` with `IT
INSTALLS FOR THE NEXT BOOT` and `TD-ADMIN STATUS FOLLOWS IT`, `ae 03`
`UPDATE NOT SUBMITTED` with `TD-ADMIN STATUS SAYS WHAT RUNS` (a
failure, a timeout or another job running), `ae 01` the busy notice and
`ae 02` the elevation table's refusal. After 20 seconds without an end
the client stops asking and shows `UPDATE NOT SUBMITTED`; any other
reply fails the authority channel, as an invalid reply to any request
does. `U` is modhex, so beside the exclusion of a security key's own
keyboard, every letter, digit, `-` or space the menu does not bind ends
the lifetime unchosen with `NOT A MENU CHOICE - REOPEN TO TRY AGAIN`: a
password typed past a failed exclusion is spent on its first character.
Keys that type nothing, such as Tab, stay inert. `D` ends the lifetime
as Escape does and sleeps the display once the screen has closed
("Display sleep"), so a password's later characters select nothing
either. Every other attention screen pads to the title
and six rows and draws its last at 528. Places an increment below gives
for the menu's rows were that increment's; these are current.

**The credential store screen.** A fresh physical `V`, under the menu's
rules, opens `CREDENTIAL STORE` as `K` and `S` open theirs:
`U: UNLOCK  T: RECOVERY TOKEN`, `E: ENROLL TWO TOKENS - HAVE BOTH
READY` (the chrome face has no parenthesis, which the menu once drew as
a box) and `X: ENROLL WITHOUT RECOVERY - LOSS IS FINAL`. There, and
only there, `U` selects primary-token unlock, `T` recovery-token unlock,
`E` enrollment with a second recovery token and `X` explicitly
unrecoverable enrollment; no key is read before the screen's paint is
on glass, the menu's own letters select nothing on it, and Escape ends
the lifetime as anywhere. Each selection's request, prompts and notices
are as before; a successful enrollment says `STORE ENROLLED - REOPEN
AND PRESS V THEN U`. `V`, `U`, `T` and `E` are modhex, and the exclusion
of a security key's own keyboard applies to them and `X` as to every
selection. `W` stays on the menu: it reviews a queued write rather than
managing the store.

The menu offers `R: REBOOT`,
`P: POWER OFF` and `Z: SLEEP`. Restart and power off open named confirmations with an unsaved-work notice; only
fresh Enter timestamped after
that prompt reached the display selects the lifetime's operation. A per-prompt
completion receipt retains that cutoff across later paints, so buffered
pre-presentation input cannot confirm. Escape drains and cancels as
usual. Held/repeat input, excluded token keyboards, and synthetic input
cannot confirm. The private client sends the fixed console-power request to
td-authd (its DESIGN.md, "Physical console power") and reports acceptance,
busy, or failure. It does not run a power applet or expose the supervisor's
control socket. These choices work without token enrollment on installed
systems and live media. They do not authorize another privileged operation.
The power row follows the storage row ("The menu's rows").

Sleep uses its own confirmation without the unsaved-work warning. A fresh
Enter after that frame selects the single operation. The authority worker
claims its commit before preparing sleep; Escape winning first sends nothing.
The initiating seat must still own that attempt and have a known login state.
For enrolled/unavailable sessions it calls the existing live lock entry,
drains attention and held input, and waits up to the presentation deadline
for a new lock frame with attention closed. A draining attention frame is not
a lock receipt. No seat or runtime lock is held while waiting for input or
KMS completion. During both waits the worker exchanges the existing `03`
heartbeat every 250 ms, within the authority channel deadline. A local
preparation timeout sends no suspend request and preserves the locked session. Preparation failure sends no suspend request and leaves the
session locked. The serialized authority worker cannot process a newly queued
unlock while preparing or polling suspend.

The worker sends td-authd's `25` with whether it obtained that receipt and
polls `26`, bounded to 65 seconds of monotonic awake time. No failure retries
the entry request. Explicit busy/failure replies are recoverable operation outcomes; transport
and malformed-protocol failures retain the authority worker's fatal policy.
Enrolled sessions remain locked through kernel resume or failure; unenrolled sessions show the completion/failure on attention if that
lifetime is still open. The existing resume detector remains a backstop for
externally initiated sleeps. The kernel's native display driver owns hardware
save/restore; KMS descriptors and client processes remain open. No sleep is
initiated automatically on lid close in this increment: it retains its lock
behavior. Hardware acceptance requires testing the panel, input, Wi-Fi and
hardware sleep residency on the T14s itself; host tests cannot establish it.

The trusted input boundary includes every evdev device admitted, at startup
or by the hotplug poll ("Input hotplug"), including USB HID
keyboards and pointers. USB provenance is not device attestation. A
composite token's separate OTP keyboard interface is an input device and can
type into the focused application, though not into secure attention ("A
security key's own keyboard" below); the FIDO hidraw interface is separate,
remains root-only, and supplies no keyboard events itself. A malicious
admitted keyboard can synthesize the attention chord. This profile trusts
attached input hardware and root's device provisioning; it provides no
defense against a malicious keyboard or USB peripheral that presents as one.
Token presence is never inferred from keyboard events.

Seat assignment runs at boot and, through `td-seatd watch`, for each event
node that appears later ("Input hotplug"); until the watcher
assigns it, about one poll period, a late node is root-owned and
inaccessible to UID 993. Compositor startup skips permission-denied,
missing, or removed-device nodes with one diagnostic per node. Other open
errors fail startup, and an empty accessible roster, counting the nodes it
leaves to the poll, still fails; it never changes permissions or admits an
inaccessible device. All admitted handles are opened before any reader
starts. Each reader, a lid switch's included, has a roster entry naming its
descriptor's inode and a device id unique for the generation, which no later
device is given. A reader that ends performs its release, then its id leaves
the seat's sets and its entry the roster; an end other than its device's
loss (end of file or `ENODEV`, which is not reported as an error), and a
loss whose release then fails, also retires the inode, for the poll "Input
hotplug" specifies; a lost node is gone, so retiring it costs
nothing. The running compositor's hotplug poll admits each node root has
assigned that no reader holds, so a keyboard or pointer attached later, a
replacement included, is usable without a restart. The nonempty roster check
does not prove that a usable keyboard remains or that the attention chord is
reachable; removing the last keyboard denies that input path until another
is attached. Startup input counts are not an authentication-readiness claim.

Only the root-paired stock compositor profile reserves Ctrl+Alt+Esc and
Ctrl+Alt+Delete, with either Delete key (the main one or the keypad's),
the attention chord either way; what is said of the Escape press that
opens it holds for a Delete press, while Escape alone cancels an open
screen. The press opens an opaque, built-in screen with no pending
authorization request. The kernel also maps both Ctrl+Alt+Delete chords
to Ctrl-Alt-Del, and the desktop image's td-svc ignores them while this
compositor's unit runs (td-svc/DESIGN.md §9), so the same press restarts
nothing; restarting is the screen's own `R`, which asks first. The evdev
adapter alone can construct the private origin witness
required by Runtime's transition method. Control, Wayland and portal clients
have no transition request, and ordinary key/pointer APIs suppress input
while the screen is active. Direct development mode leaves the chord alone.

Opening withdraws keyboard focus, clears held-key and modifier snapshots
with a new monotonic revision, cancels compositor drags, and withdraws
pointer focus and grabs. Subsequent application commits cannot reacquire
focus. Entry drops a client's implicit pointer grab with Leave, without
synthesizing button releases. Real releases during attention stay private;
a client that ignores Leave may retain its own drag state on return. The
compositor clears its held-button state at this boundary.
The input adapter captures all devices and suppresses other chords,
modifiers, repeats and pointer reports. A fresh physical Escape press requests
cancellation; capture persists until all held keys/buttons and pending
pointer reports drain, including reports from another device between their
button events and SYN_REPORT. Device loss clears that device's held state
but cannot itself cancel the screen. Focus or repaint failure retains
capture; it never restores ordinary routing after an uncertain transition.

Scene::render_display alone includes the private screen. The output backend
uses it instead of ordinary scene rendering, covering the entire output and
all client cursors. Scene::render and render_omitting exclude those private
pixels; a screenshot/recording path must use that public rendering, as
Print's `render_screenshot` does ("Screenshots").
The application pixel-evidence oracle returns zero while attention is up,
so it cannot attribute private screen pixels to an application. The
lock surface ("The lock surface" below) is a private screen in each of
these respects.

A fresh physical U selects trusted main's update ("The update key"
above). V opens the credential store's screen, whose U, T, E and
X select primary unlock, recovery unlock, enrollment with a second
recovery token and explicit unrecoverability ("The credential store
screen" above); W selects the ready credential write queued through
`td-secret set`; I selects a queued system
installation, K opens the key-management screen ("Login-key
operations" below), L locks the session ("Session lock and login-key
entry" below, item 5), and S opens the storage screen ("Storage
operations" below). Only one operation is selected per successfully
opened and closed attention lifetime. Held keys, repeats and a second
device pressing an already-held logical key cannot select an operation; a key held only by
a security key's own keyboard does not count as held (below). Ordinary
control, Wayland and portal input APIs cannot construct that physical
selection. The screen accepts no credential bytes but a login-key PIN
step's, in the PIN field ("The PIN field" below). For a write, root
returns the complete canonical target and role, which must be a Set
operation for the configured owner. The client presents that exact
description and requires the same presentation and commit receipts as
unlock. No ready write produces a notice, never a retry or an automatic
enrollment/unlock. Success displays CREDENTIAL STORED.

**A security key's own keyboard.** A composite key's OTP interface, touched
by accident, types modhex letters (among them `e`, `i`, `r` and `u`) and
Enter, which could otherwise pick an operation or confirm one. So at
startup the paired profile finds each admitted node's USB device: it
canonicalizes `/sys/class/input/eventN/device` and walks up to the nearest
ancestor carrying both `idVendor` and `busnum`, so a hub above the device
is never reached, stopping at `/sys/devices` or after 32 levels. If any of
that device's interfaces (`1-2:1.1` under `1-2`) has a HID child whose
`report_descriptor` declares the FIDO usage page 0xf1d0, the node is
excluded from secure-attention selection and confirmation, and startup
logs it once. The descriptor is read up to the kernel's 4096-byte
`HID_MAX_DESCRIPTOR_SIZE` and walked item by item. A Usage Page short item
with one, two or four data bytes whose whole value is 0xf1d0 declares it,
as does a four-byte (extended) Usage, Usage Minimum or Usage Maximum whose
high half names the page (HID 1.11 section 6.2.2.8). Every prefix from
0xf0 to 0xff frames a long item, as the kernel's item reader frames it;
the kernel then refuses the descriptor, while this walk skips the item and
reads on, which can only exclude more. A truncated item, which the kernel
also refuses, or an oversized read declares nothing. Symlinks (`driver`,
`port`) are not followed and a directory of more than
256 entries is not read. Report descriptors are world-readable in sysfs,
so this is plain file reads and no new syscall.

An excluded device's keys never select (U, R, E, X, W, I, K, B, and the
key-management screen's 1, 2, A, D, digits and Enter) and never confirm
(Enter, "Elevation consent" below), and are not counted as a prompt's
first press. Its
held keys neither stop another keyboard's fresh press of the same key
nor count as modifiers while attention is up. Its presses
and releases are still tracked, so the release drain waits for them, and
its Escape still cancels, so no capture outlives the person's way out.
The chord itself is read as before. Outside attention it is an ordinary
keyboard. A keyboard that itself carries a FIDO interface is excluded
whole, and another keyboard must select.

The residual is a trusted-device one. A node whose USB ancestry cannot be
read, or that has no USB device above it (PS/2, UHID, virtio), is admitted
as before. A classic Bluetooth keyboard behind a USB adapter resolves to the
adapter, which has no FIDO interface, so it is admitted too; a BLE keyboard
(connected through UHID) or one behind a UART or SDIO adapter has no USB
device above it; a FIDO token reached over Bluetooth is admitted either way.
So is a key whose descriptor is unreadable, oversized, malformed or empty
once its USB device reads complete, or once the 5 s completeness bound has
passed ("Probe completeness" under "Input hotplug"), and one whose
FIDO function is not a HID interface of the same USB device. UHID devices
have no USB parent, so no guest can show the exclusion; host tests over
hand-built sysfs trees are its present evidence, and the hardware record
TOKEN-LOGIN.md's "Evidence" requires, not yet made, is still owed. A key
inserted later is classified as one present at startup is, once its USB
device reads complete or the 5 s bound has passed ("Probe completeness").

The device dispatcher treats a secret selection as work even when that
key produces no ordinary key, modifier or pointer delivery. Its device-event
regression exercises all six selections through the complete adapter,
including refusal outside attention and one selection per lifetime, and
the key-management screen's through `read_device`, including refusal from
a security key's own keyboard.
The `native-secret` desktop case in `td-secret/DESIGN.md`
executes this dispatcher with a UHID keyboard and the real paired authority,
framebuffer presentation, token workers and public credential client.

Enrollment first asks root for admitted read-only protector state. Only file
or legacy TPM state permits enrollment; token state displays a fresh-unlock
instruction. Successful enrollment remains locked. Every reported enrollment
failure triggers a fresh state query, because publication can precede a lost
reply; the client never automatically repeats enrollment. An unavailable
query or malformed channel response never licenses enrollment. Query state
is advisory and root independently validates the store before each operation.

A complete immutable prompt must be confirmed presented before each token
creation/proof or unlock assertion; `Submission::Queued` is not a receipt.
The receipt is the prompt's OWN paint reaching the screen:
- Presentation is prepared under the runtime lock, naming the first
  successful paint from then on.
- It then waits outside that lock on a separate presentation clock, because
  completions are delivered under the runtime lock.
- A flip already in flight when the prompt is prepared is not the prompt's,
  so its completion does not count.
- The wait is bounded by `ATTENTION_PRESENTATION_DEADLINE`: two flips' worth
  of the watchdog's bound, and never past the attempt's own deadline. A
  recovery's blocking modeset commit can outlast it, and the prompt is then
  withdrawn although it may be about to land. That fails closed.
- The receipt itself re-checks that the prompt's epoch is on glass, so
  skipping the wait cannot make one.
- A prompt that does not land in time is withdrawn, as a failed paint's is.
- After the wait, the prompt must still be the request on screen, and the
  completion time is read then. Input stamped before the prompt was on glass
  therefore cannot answer it.
The request fixes owner, nonce, platform and recovery policy throughout the
operation. The two-token path presents creation and proof for each token;
the unrecoverable path ends after primary proof. Both tokens must be ready
before starting. Every prompt includes the remaining overall budget when
shown (120 seconds; a login operation's own ceiling, below), without
renewing that deadline. This is a time snapshot,
not a live countdown. Hardware timing remains unverified by host/VM fixtures.

The physical attempt records cancellation atomically before waiting for the
runtime lock. Presentation checks its lifetime before and after painting,
and holds no runtime lock while it waits for the paint to land;
commit competes with cancellation in one atomic state transition. The
winning execution decision is recorded before sending root the commit, so a
lost reply cannot trigger a retry. Cancellation after that decision cannot
promise the operation was not performed. Closing suppresses late status
painting, and only successful input drain and attention close release the
selection slot. A failed initial status repaint retains that consumed slot
and input capture without dispatching the request or ending the device
reader; Escape remains available. Worker failure ends the paired generation;
root reaps its
child before clearing the runtime release. Runtime locks never span channel
I/O. Root retains its independent deadlines and exact step checks.

`applications/updates.md#the-credential-manager` requires a token
assertion bound to each secret request. The trusted keyboard selects the
operation. A Firefox instance with direct access to the same key can
independently solicit a touch. Ordinary elevation and hardware PIN
policy retain their separate contracts in
`applications/privilege-separation.md#elevation` and
td-install/ENCRYPTION.md.

Trusted evdev clients explicitly select `CLOCK_MONOTONIC` before reading.
After cancellation has drained known held input, the runtime repaints the
ordinary screen, restores focus, retries pending application readiness, and
samples the same clock. Seat bookkeeping keeps that nonwrapping cutoff.
Every device rejects events at or before it before any recovery or input
state mutation, including records delayed in a returned batch or still in a
kernel queue. Each device discards through its first `SYN_REPORT` under a
new cutoff, even if the whole report has a newer timestamp: the input core
can buffer a value before close and timestamp its report only when it
flushes afterward. This conservatively drops the first wholly fresh report
from an idle device as well. One rule says which close keeps that discard.
A close a key started keeps it: the key's release report absorbs it on the
keyboard that closed. Those are Escape's; the menu's `L`, when it locks for
an enrolled or unavailable account; and `Super+l`'s, which the open screen
reads as its own key: on the menu as `L`, so it locks and closes as `L`
does, and on any other screen, or for an unenrolled account, it closes
nothing. A close no key started has nothing to absorb it, so the discard
would take the person's next key; it settles by time instead. There are
three such closes: a login unlock's after root's `06` ("The lock surface"),
a device-bound installation's after its notice ("Physical installation
confirmation"), and a lid close's or a resume's lock (`lock_for_suspend`,
items 6 and 7 of "Session lock and login-key entry"), whose next key may be
the unlock chord. A resume found by a reader's batch locks before that
batch is routed, so the batch's own reports, stamped before the cutoff, are
discarded as stale, a chord in them too; the next batch is taken once past
the window. A close's kind is fixed when its drain starts: a drain that
waits for held keys or buttons, or ends when a device is unplugged, closes
as it began. So a lid or resume lock that arrives while Escape's drain
waits on a held key stays a key close, and another device's first report
after it is still discarded; one that arrives during an unlock's drain
still says `TD-ATTENTION-UNLOCK-CLOSE`. Nothing else closes the screen: it
has no timeout, no client can reach it, the compositor handles no VT
switch, and a compositor restart starts a new generation with no screen
open. Settling, a report stamped at or before the cutoff plus 100 ms is
discarded, and the first one after it is taken. A driver flushes a report
in the call that began it, far inside that window. So a key pressed within
100 ms of such a close is discarded, by design: its press never reaches the
session, and its release, if later, is taken by the seat but not forwarded.
The close is said on standard error, which reaches the console, as
`TD-ATTENTION-UNLOCK-CLOSE` for an unlock, `TD-ATTENTION-SELF-CLOSE` for an
installation or `TD-ATTENTION-SUSPEND-CLOSE` for a lid or resume lock, with
the cutoff and the window's end, and the first report taken past the window
says `TD-ATTENTION-SETTLED` with that cutoff and the count of reports the
window dropped: times and a count only, never a key, since the next keys
may be td-setup's recovery-key acknowledgement, the unlock chord, or whatever
the person types into the session just unlocked. Later stale records are
discarded through their report boundary; they cannot restore
modifiers or pointer buttons. At each discarded report boundary, a tablet
re-reads EVIOCGABS and refreshes its held position, including when
quarantine swallowed a SYN_DROPPED marker; a touchpad instead forgets its
contact keys and named axes, so a finger held across the quarantine moves
nothing until it is lifted (section 2). A buttonless position update
reaches ordinary routing only while attention is closed; a reopened screen
suppresses it. Later button-only reports therefore use the current device
position. No rejected key, button, wheel or relative-motion change is
replayed by recovery. Evdev timestamps classify kernel reports, not
electrical actuation time; deeper driver and hardware buffering remains a
trusted-device limitation. The bindings lock covers this filter, pointer
accumulation, and delivery. A failed transition restores input capture and
attempts a full private repaint; every recovery failure is included in its
returned diagnostic.

Cancellation displays `RELEASE KEYS AND BUTTONS` until every admitted held
key, button and partial pointer report drains. Device removal performs both
keyboard and pointer cleanup before checking that condition. A stuck device
can keep input captured; there is no timeout that silently returns input to
applications. The closes no key started drain the same way and settle as
above: a login unlock's after root's `06` ("The lock surface") and a
committed device-bound disk installation's after its notice ("Physical
installation confirmation"), which one shared seat path
(`Seat::close_itself`) makes, and a lid or resume lock's. If the
installation's drain fails, the screen stays open as it was, and Escape
still closes it. Unplugging the device drains its bookkeeping, and the
hotplug poll admits a replacement without a restart. Direct-profile readers
retain their per-device partial-report fast path; they never claim secure
attention or use the trusted timestamp cutoff.

### Input hotplug

This subsection specifies how keyboards and pointers attached after
boot become usable and how their removal is handled. A late keyboard has
parity with a boot-time one, and root assigns late nodes through the
`[seat-watch]` unit. The keyboard hotplug boot test is pending.

**What changes and what does not.** Assignment stays root's decision: a
node is usable only once root has made it the compositor's, and the
compositor never changes an owner or a mode. The compositor admits a
late node with the startup classification (lid switch, tablet or
touchpad axes, a security key's own keyboard) and the same readers, the
timestamp cutoff, the resume guard and the release drain included. It
departs from startup in four places, each stated below: a node whose USB
device has not finished probing waits ("Probe completeness"); a device
recorded while attention is open reads in that lifetime as an excluded
one ("Secure attention"); a late device adopts the cutoff in force when
it is opened rather than discarding its first report for it; and a
failure on one late node drops or retires that node instead of ending
the compositor, since a running session must not die for one device.
Token presence is inferred neither from keyboard events nor from a
device's arrival or departure: the compositor's sysfs reads can only
exclude a device from secure attention, and token workers find tokens
through td-fido's hidraw transport (`td-secret/DESIGN.md`, "USB token
transport"). Of the compositor's nodes, only `/dev/input/event*` are
assigned late. Framebuffer, card, backlight and VM-port assignment stay
boot snapshots. Playback nodes are
assigned late to the audio account by the same watcher with the same
rules ("Playback nodes" below;
`applications/audio.md#the-daemon-and-its-account`), and no node moves
between accounts: section 1's absent live seat reassignment stays
absent.

**Root: `td-seatd watch`.** The root daemon unit `[seat-watch]`
(`type=daemon`, `after=seat`, `requires=seat`, `restart=always`, its own
log), runs `td-seatd watch` with the oneshot's exact account arguments
and validation. The [T14s power worker](../KERNEL-POWER.md) shares
the daemon lifetime. Its sysfs operations run independently of the
assignment loop. The `[seat]` oneshot stays, since the runtime
directories and every `requires=seat` edge depend on its completion, and
it still fails when `/dev/input` holds no event node at boot: hotplug
does not rescue such a boot. Every 250 ms the watcher reads `/dev/input`
and handles at most 2048 entries in read order (the input core allots at
most 1024 character devices); a larger directory is reported once per
transition. For each `eventN` entry whose `lstat` is not already a
character device owned by the compositor UID and GID with mode 0600, it
performs the boot node assignment, one function shared with `assign`:
`lstat`, refuse a symlink or anything but a character device of major 13
(`INPUT_MAJOR`), `lchown` to the compositor, `chmod` 0600 and verify.
The major check is new for boot too and is the one tightening there; the
existing scratch-tree tests' regular-file mode (`require_char: false`)
skips it, and a test names that seam.

This keeps section 1's path-based assignment and its check/use window
rather than opening each node. The window has no attacker: only the
kernel creates entries in root-owned `/dev/input`, every evdev node it
creates there is one this policy assigns, and a node it removes and
recreates in the window is such a node too. Opening each node as root
instead would make an evdev client, wake the device, and can block in a
driver's open, stalling a single-threaded loop, for no check the path
form lacks. td-seatd stays `#![forbid(unsafe_code)]`: `read_dir`,
`symlink_metadata`, `lchown` and `set_permissions` are `std`, so no
syscall joins `UNSAFE.md`.

The watcher also looks at the 256 `/dev/hidrawN` names each tick. A
physical USB device that presents the FIDO report profile is given to the
browser key group, mode 0660, by descriptor (WORKLOADS.md, "Browser
hardware security keys"). It tries a new node for two seconds, since one
can appear before its sysfs entries, then leaves it alone until another
inode has its name. Every other hidraw node stays root's.

Input assignment makes no per-device distinction: every evdev node is the
compositor's, as at boot, and it reads no sysfs. Classification stays in
the compositor. Removal needs nothing from root: devtmpfs deletes the
node, and a node recreated under the same name is root:root mode 0600
until assigned. A node that fails assignment is reported once per inode
and retried each tick without another report; the reported set is
pruned, after each complete listing, to inodes still present. A node
that is gone, or already assigned, when its assignment fails is no
failure. A successful assignment is reported once per inode, the
root-side record of a late node's ownership. A failed directory read and
an overflow are each reported when the listing first turns to it, and
retried. Neither ends the daemon; an argument error exits nonzero before
the loop. Boot evidence keeps its snapshot meaning: `probe` and
`probe-access` check the nodes present when they run, `probe` with the
same major check, and a node mid-assignment is refused to the human
either way.

**Playback nodes.** Each tick, after `/dev/input`, the watcher gives
`/dev/snd` the same treatment for the audio account, with its own
reported sets and listing state: each `pcmC<card>D<device>p` entry that
is not already a character device of ALSA's major 116 owned by `audio`
with mode 0600 receives the boot playback assignment, one function
shared with `assign` and `exec-audio`. A separate scan does the same
for the capture suffix `c` with its own bound of 64 nodes. A capture
assignment failure leaves playback available.
It handles at most 1024 entries (ALSA allots 256 minors) and the
boot scan's limit of 64 playback nodes; where the boot scan refuses a
larger directory, the watcher handles the first 64 in read order,
reporting either cap once per transition. As for input, a cut listing
prunes nothing, so while it stays cut a reused inode can go unreported.
Each card's control node, `controlC<card>`, is a class of its own beside
the playback nodes, with its own reported sets and listing state and a
cap of ALSA's 32 cards: the audio account sets its card's output stage
through it (`applications/audio.md#reaching-the-hardware`, "The card's
mixer"), so it is assigned at boot, at each audio start and by the
watcher alike. Capture, timer and sequencer nodes are never touched. A
missing `/dev/snd` is a complete, empty listing, not a failure: devtmpfs
creates it with the first sound card and removes it with the last. The
check/use window argument above holds for root-owned `/dev/snd`
unchanged.

Polling is chosen over the alternatives, as td-disks' media watcher
chose it. A `NETLINK_KOBJECT_UEVENT` listener (td-profiler's
`UeventSocket`, `unsafe/td-profiler.md`) or inotify on `/dev/input` would wake
only on change, but either is a new raw-syscall surface in a crate that
forbids `unsafe`, and a netlink listener still needs a rescan after
`ENOBUFS`; polling is that rescan alone. The kernel's usermode uevent
helper needs `CONFIG_UEVENT_HELPER` and forks a root process per uevent.
Folding assignment into td-disks' `[media]` daemon would give one root
daemon two unrelated authorities. td-authd could instead take a typed
request from its paired compositor to assign one named node, which the
owner declined (Q2 below). Polling costs each of the two pollers four
wakeups a second for the whole session, with a directory read and an
`lstat` per entry, which an idle laptop pays in residency.

**Compositor: the hotplug poll.** Once startup has started its readers,
one `input-hotplug` thread reads `/dev/input` every 250 ms under the
same 2048-entry rule, in both profiles. The roster becomes shared state:
each live reader, lid readers included, has an entry of its name, its
inode and a device id. Device ids are unique for the generation and
never reused, so held-key, pointer, exclusion and lifetime bookkeeping
keyed by a retired id never names a later device. A reader that ends
performs the existing release first (`release_device`: keyboard and
pointer cleanup, then the drain check). If it ended by device loss (end
of file or `ENODEV`), it then removes its entry and its id from every
set, freeing the name. Any other end (a parse error, an overrun batch, a
failed delivery), and a loss whose release then fails, also removes the
entry but retires the inode, under the same hold of the roster lock, so
the poll cannot reopen the name in between and a live device that failed
is not reopened every tick; it returns once its node is recreated. The
retired and remembered sets live under the roster lock beside the
entries, and every inode recorded is the opened descriptor's (`fstat`),
not the directory listing's, except a failed open's, which is the
listing's and is pruned with it. The roster lock and the bindings lock
are never held together.

The poll reuses the directory list, sorted inodes, candidate records
and a path buffer. Before pruning or opening anything it reserves room
for all listed nodes to wait, become unadmitted lids or retire, and
for every live reader to retire. Each startup reader also has retirement
space before it starts, so a failed reader can leave the roster without
allocating an inode record. Failed scan reservations leave the previous
records intact and the poll retries next tick. A reader path that cannot
be retained leaves just that candidate waiting.

A name with no live entry, whose inode is neither retired nor a
remembered unadmitted lid switch, is a candidate. Per candidate the
thread keeps state across ticks and never sleeps on one. Where startup's
decision admits no lid, a candidate sysfs reads as a lid switch is
remembered by its listed inode and never opened, as startup never opens
one. Each tick, in order:

1. Notes the bindings' cutoff generation, under the bindings lock, then
   opens it with `File::open`. `EACCES` means root has not assigned it
   yet: it stays a candidate and is reported once if still refused 5 s
   after first sight. `ENOENT`, `ENODEV` and `ENXIO` (an open racing
   removal) drop it silently. `EMFILE`, `ENFILE` and `ENOMEM`, the
   process short of descriptors or memory, leave it a candidate,
   reported once. Any other error is reported once and retires the inode
   until the node is recreated.
2. Classifies it from sysfs, after the open: lid switch, probe
   completeness ("Probe completeness" below) in the paired profile,
   whose exclusion it protects, the tablet or touchpad kind after
   `EVIOCGABS`, and in the paired profile the security-key walk, each as
   startup does. A node that reads as an unadmitted lid switch only now
   (startup's `lid_admitted` decision is the late one too) is closed and
   its descriptor's inode remembered. A device that reads incomplete is
   closed and stays a candidate, to the 5 s bound.
3. In the paired profile, for every device but a lid switch, selects
   `CLOCK_MONOTONIC` with `EVIOCSCLOCKID`. It comes after step 2 on
   purpose: evdev refuses an ioctl on a disconnected device with
   `ENODEV`, a disconnected device never comes back, and the minor is
   freed only after the device is marked dead, so success proves the
   device was live throughout, and a live device's `eventN` name is its
   own. Every sysfs read of step 2, completeness included, therefore
   described this descriptor's device. `ENODEV` drops the candidate,
   `EINTR` closes it and leaves it a candidate, and any other refusal
   retires the inode. At startup a refusal stays fatal; the implementing
   landing amends `unsafe/td-compositor.md`'s "Refusal is fatal before
   that reader starts" accordingly, with no request, operand or caller
   module changed. Selecting the clock flushes a non-empty client queue
   and queues `SYN_DROPPED` (`evdev_set_clk_type`), which the reader's
   dropped-report path discards through the next `SYN_REPORT`: keys
   typed between the open and the selection are lost, not delivered
   late.
4. Reserves space for the seat slot and roster entry under separate
   locks. If either reservation fails the candidate waits for the next
   poll, without publishing a device or consuming an id. The poller is
   the only thread that adds readers. It inserts the roster entry, then,
   under the bindings lock, records the device's state including its
   exclusion and its lifetime status ("Secure attention" below). If the
   cutoff generation is the one step 1 noted, it adopts that cutoff as
   its own timeline's; if a close has set a new one since, its timeline
   is left stale, so it discards its first report under the new cutoff
   as every device does. Only then is its reader spawned (`read_lid` for
   an admitted lid switch, `read_device` otherwise), so no event is
   routed before its record exists, and its `TD-INPUT-ADDED` is said
   before it starts. A failed spawn undoes both, says its removal,
   closes the handle and retires the inode.

A lid switch's classification has no liveness proof, since startup
selects no clock for it, and none is needed for safety: a reused name
can only make a keyboard read as a lid and ignored until removal, or a
lid read as an ordinary device, whose switch events no reader acts on.

At most 64 readers are live, lid readers included: startup's count
toward the bound but are never refused by it. A candidate beyond it is
reported once per inode and reconsidered when a reader retires. The
retired and remembered inode sets are pruned each tick to inodes still
present, so the directory rule bounds them. A failed directory read is
reported once per transition and retried. A poisoned lock ends the
hotplug thread with a diagnostic, as it ends a reader: hotplug then
stops for that generation, saying so, while existing readers continue.

Startup reserves device lists as they grow. A refusal fails startup
before any reader starts, so td-svc can retry the whole generation.
Startup keeps its order. It opens every admitted handle before any
reader starts and skips a refused node, which the poll now retries. One
change: a startup node whose USB device reads incomplete is closed and
left to the poll as a candidate, so a key plugged in just before a
generation starts, which a generation restart can now meet, waits as a
late one does. The empty-roster refusal counts such candidates and still
fails startup when there are none; td-svc's restart retries.

**Probe completeness.** A composite USB device's interfaces probe one
after another, so a security key's OTP keyboard can reach `/dev/input`
before its FIDO interface's HID device has a report descriptor, and the
startup walk would then admit it to secure attention. A node whose USB
device the startup walk finds is therefore classified only once that
device reads complete: its `bNumInterfaces`, which the kernel prints as
`%2d` and is read with surrounding whitespace trimmed, is 1 to 32 and
equals the number of its interface directories, and every interface
whose `bInterfaceClass` (`%02x`) is `03` has a HID child with a
non-empty `report_descriptor`, each read under the startup walk's
bounds. Host fixtures write the kernel's formats. A node with no USB
device above it has nothing to wait for. A device still incomplete 5 s
after first sight is classified as it then reads, as startup classifies
today, and reported once. Failing open there keeps startup's residual
rather than adding one; failing closed would deny secure attention to
any keyboard whose HID-class interface never gets a HID child (one bound
by a non-HID driver, such as an Apple trackpad's `bcm5974`, or ignored by
a HID quirk), which is the lockout option (B) would have had (Q1 below).
Such a device always pays the 5 s wait and its report.

**Secure attention.** Under the owner's answer (Q1, parity), a late
device is one secure attention reads, excluded as at startup when it
shares a USB device with a FIDO interface, with one addition. A device
whose record (step 4) is made while an attention lifetime is open or
draining reads, for that lifetime, as an excluded device does: its keys
never select, never confirm and are not a prompt's first press; its held
keys neither block another keyboard's fresh press nor count as
modifiers; its presses and releases are tracked, so the drain waits for
them; and its Escape cancels. From the next lifetime on it reads as any
other device. So nothing attached while a prompt is on screen can answer
it. A device recorded before a lifetime opens reads fully in it, which
is what lets a keyboard re-enumerated by a resume, or a replacement
keyboard, open the lock surface's unlock.

Device loss keeps its meaning: it clears that device's held state and
cannot itself cancel the screen. Removing the last keyboard still denies
the chord, until another is admitted, now without a restart. The resume
guard runs before each batch of a late reader as for a startup one. The
first-report discard absorbs a report straddling a close. A device
attached after that close holds none from before it, since evdev queues
to a client only reports flushed after it attached, and a driver
flushes a report in the call that began it (above). That is why step 4
adopts only the cutoff it noted before the open; a later cutoff
resets the device as it resets every device.

**Announcement.** In the paired profile each late admission and each
removal of a keyboard or a pointer is said on standard error as
`TD-INPUT-ADDED` or `TD-INPUT-REMOVED`, with the node, the device id,
`kind=keyboard` or `kind=pointer`, `attention=read` or
`attention=excluded` (the security-key exclusion's verdict, which a
removal repeats), and last the sysfs `name`, never a key. A startup
device's removal is said as a late one's is. Kind is read from
`capabilities/key` with the lid classifier's plain file read: a device
declaring `KEY_ENTER` is a keyboard, one declaring `BTN_LEFT` but not
`KEY_ENTER` a pointer, and a device declaring neither is silent. The
name is the device's own choice, so it is printed quoted, at most 64
bytes, with every byte outside printable ASCII and every quote or
backslash escaped, and cannot forge a field. Under that answer the
runtime also shows a short status notice, `KEYBOARD ADDED` or `POINTER
ADDED`, while the session is unlocked and attention is closed, on the
bar as a screenshot's outcome is. It is advisory: nothing claims the
person sees it.

**What is not claimed.** A late device is trusted exactly as a startup
device is: USB provenance is not attestation, and this is no defense
against a malicious keyboard or a peripheral presenting as one. What
hotplug changes is when such a device can be attached: at any time,
rather than before the compositor starts. TOKEN-LOGIN.md's Scope already
leaves malicious input devices out. A virtual device root creates after
boot (UHID or uinput, both root-only) has no USB parent and becomes an
admitted keyboard, as one created before startup is today; root is
trusted. Latency is best effort, about two poll periods. No claim is
made that a keyboard is attached, or that the chord is reachable, at any
moment; hotplug makes no authentication-readiness claim. The
security-key exclusion keeps every startup residual, plus the 5 s bound
above. hidraw nodes never reach the compositor: the same root watcher
gives a FIDO one to the browsers
(`applications/private-home-frontend.md#using-a-website-passkey-in-firefox`).

**Evidence owed.** td-seatd host tests over scratch trees: a late node
is assigned, an assigned one is left alone, a recreated inode is
assigned again, a failure is reported once and does not end the loop,
and the regular-file seam is the only path that skips the major check.
Compositor host tests over hand-built `/dev/input` and sysfs trees: a
refused node admitted once it opens; a removed node retired with its id
never reused; a reader ended by a parse error not reopened until its
node is recreated; lid readers held in the roster and an unadmitted lid
remembered; the 64-reader bound; an OTP interface probed before its
FIDO interface still excluded, at startup and late; the in-lifetime rule
through `read_device`, the late device's Escape cancelling included; a
cutoff taken between open and record leaving the device to discard; and
the announcement's escaping. The planned guest test needs a hotpluggable
keyboard. It must add one after boot, type into the terminal, remove
and re-add it, and open attention from it; UHID devices have no USB
parent, so the exclusion itself stays a host test. The implementing
landing adds to TOKEN-LOGIN.md's "Evidence" the hardware record of a
suspend and resume that re-enumerates a composite key, whose OTP
keyboard must come back excluded.

**Decisions.** Two questions here were the repository owner's, not an
implementer's, and the owner has answered both.

*Q1: may a keyboard attached after boot operate secure attention?*
Answered: yes, option (A), parity. A late keyboard reads in secure
attention exactly as a boot-time one does, with the security-key
exclusion; it is announced, and the in-lifetime rule above applies: a
device recorded while an attention lifetime is open or draining reads,
for that lifetime, as an excluded device, so Escape cancels and nothing
it presses selects or confirms. A resumed, replugged or replacement
keyboard can therefore unlock and approve. The facts the decision
weighed:

- Much of attention needs only a keyboard. Restart, power off and sleep
  take `R`, `P` or `Z` and a fresh Enter. Rollback, a queued update and
  a queued hostname change take `B`, `I` or `H` and Enter ("Elevation
  consent"); a queued update is one UID 1000 can choose. The storage
  screen's `U` and `C` take a letter and Enter, and `P` with the TPM
  shape and no recovery keys takes letters, a digit, Enter and a new
  PIN ("The upgrade"). Where disk proofs apply, the typed disk recovery
  key, knowledge rather than a token, authorizes a login-key
  enrollment or addition (with its new keys) or a removal, and the
  storage screen's `A` (with its key), `R`, `N`, `T` and `E`; only `X`
  needs a disk security key ("Storage operations").
  Every unlock and every credential write needs a token assertion, and
  `L` only locks.
- None of the keyboard-only operations is reachable from a locked
  session: on the lock surface no menu letter selects, and the chord
  opens only the token-gated unlock ("The lock surface"). They are
  reachable from an unlocked session, and a walk-up attacker at an
  unlocked session is out of scope by decision
  (`applications/privilege-separation.md#elevation`'s threat table). An
  unenrolled machine is never locked, except that an unenrolled
  protected machine answers unavailable: outside an admitted boot's
  first session it locks with no unlock, where nothing selects either.
- Attaching before boot gives the same parity, but on an enrolled
  machine that route is visible: a forced restart loses work and starts
  locked, needing the owner's key. A hot attach is silent and acts in
  the current session.
- Any rule but (E)'s that treats late devices differently is laundered
  by a generation restart (a crash, an authority restart, td-svc's
  `restart=always`), which admits every assigned node as a startup
  device. Holding a difference across generations needs a record that
  outlives them, such as td-seatd publishing the boot-time set under
  `/run` for the compositor to read. That is more root code and state.
- td-disks' nearest precedent, media inserted at the lock screen never
  mounting until replugged (`td-disks/DESIGN.md`), does not transfer: a
  resume locks first and a USB keyboard can re-enumerate after that, so
  "attached while locked, excluded" is a lockout.

What parity accepts: a device attached unseen to an unlocked session
can, while it stays, do what the built-in keyboard can, including
approving an update UID 1000 queued; one attached at the lock screen
gains that once the owner unlocks. The owner accepts both. The profile
already trusts attached input hardware, and the delta is a silent attach
while the attacker is at the machine, which the threat table leaves out
for an unlocked session; a device left at the lock screen that acts on
its own is the malicious input device TOKEN-LOGIN.md's Scope leaves out.
The options not taken:

- (B) Ordinary input only, held across generations: a late keyboard
  types into the session but reads in attention as an excluded device.
  Where the only keyboard is USB, a resume that re-enumerates it, or a
  replug, leaves the lock surface unanswerable until reboot: a lockout
  on an enrolled machine. It still types as UID 1000 into an unlocked
  session.
- (C) Parity after an already-admitted keyboard consents, held across
  generations: it closes the unseen-device case only where another
  keyboard exists, and is (B)'s lockout where none does.
- (D) No late keyboards: hotplug admits pointers only, and the goal is
  not met for keyboards.
- (E) Unlock first: a late keyboard may always use the chord's
  token-gated unlock and Escape, and gains the keyboard-only operations
  once a token unlock completes after its admission, and at once on an
  unenrolled machine. A restart on an enrolled machine starts locked, so
  a restart does not launder it. It avoids the lockout, but withholds
  the operations only from a device attached to an unlocked session,
  already out of scope; one attached at the lock screen gains them at
  the owner's next unlock.

*Q2: is a new long-running root service acceptable?* Answered: yes,
option (i), the `[seat-watch]` unit running `td-seatd watch` ("Root"
above): safe `std`, no new syscall, no sysfs reads or per-device
policy for input, at the cost of a root poller. The options not taken:

- (ii) td-authd, the existing paired root authority, taking a typed
  request from the compositor to assign one named `/dev/input/eventN`.
  Root would still decide, apply the same fixed policy and gain nothing
  from a compromised compositor, which owns every evdev node anyway. It
  needs no new daemon, but adds a request to the authority protocol
  and its review, assigns only while a paired generation is connected,
  and leaves the direct profile without late nodes.
- (iii) A uevent listener, which needs a new unsafe surface.
- (iv) The kernel's usermode helper, or folding assignment into
  td-disks' root daemon, each weighed under "Root" above.
- (v) No hotplug: the goal is not met.

### Physical installation confirmation

I selects the update queued by `./update` on an installed system, under
"Elevation consent" below. A live boot answers no installation ready:
the trusted ISO wizard now confirms erase or preserving reinstall directly
on its final review (`td-install/INSTALLER.md`). It does not occupy the
attention operation slot or hide the recovery-key page. The disk summary
codec and renderer remain reserved internal values; td-authd no longer
issues them. They grant no live-media execution authority.

### Elevation consent

This holds for `deploy-rollback` and `set-hostname`: `B` and
`H`, their menu rows, the confirmation below, root's refusals and the
success screens; and for an update (`deploy-publish`), which `I`
selects ("Physical installation confirmation" above).
`applications/privilege-separation.md#the-v1-operations` says what the
operations are and why; td-authd/DESIGN.md, "Elevation operations",
gives the protocol. This section alone says which input confirms.

A fresh physical `B` on the attention menu asks root for a rollback
(`1d`), and a fresh physical `H` selects the queued settings request
(`1e`), each under the menu's rules for a selection: one per
attention lifetime, never from a held key or a repeat. Both letters are
modhex, so the exclusion of a security key's own keyboard above extends
to them. On the lock surface neither selects, as no menu letter does.
The menu shows `B: ROLL BACK TO THE PREVIOUS SYSTEM` below `L`'s row and
the `H` row below that, each only where it applies ("The menu's rows"
gives the order and the rule). The `H` row is root's last `1f` answer
(td-authd/DESIGN.md, "Elevation operations"), which the authority worker
asks for on each turn of its loop and the menu reads as it opens,
keeping it for that lifetime: `H: REVIEW SETTINGS`, or `H: NO SETTINGS
WAITING` only while the count `1f` carries is not zero, each followed by
` - N DENIED` while it is not (td-authd/DESIGN.md, "Elevation operations", says which
requests it counts), or `H: REFUSED - SETTINGS BACKOFF UNUSABLE` while
root cannot read or write the backoff; with nothing waiting, nothing
denied and a working intake there is no row. The settings intake queues a
hostname, time, extra-volume, admin-key, publisher, local
admin-update or raw disk write request; the prompt's first line names which. Any other `1f`
answer ends the paired generation; the direct profile, which has no
authority, shows no `H` row. The row is a notice: `H` asks root
whatever it says, or whether it shows, and root decides. Root's description must be the
selected operation for owner 1000; another elevation, another operation
or another owner ends the paired generation, as a changed secret request
does.

Root's refusal of `1d`, `9d` and one byte before any description, shows
its notice and presents nothing: `00` `PREVIOUS REQUEST IS STILL
FINISHING`, `01` `REFUSED BY THE ELEVATION TABLE` and `02` `NO PREVIOUS
SYSTEM TO ROLL BACK TO`. `9d` with another byte, or answering another
selection, ends the paired generation. Root's refusal of `1e`, `9e`
and one byte, does the same: `00` `NO SETTINGS CHANGE IS READY`, which
covers nothing queued, a busy slot and a request that failed before its
description, and `01` `REFUSED BY THE ELEVATION TABLE`; `9e` with
another byte, or answering another selection, ends the paired
generation. After a rollback's commit, root's success (`06`) shows
`ROLLED BACK - RESTART TO BOOT IT` until Escape, and after a hostname
change's, `HOSTNAME SAVED` above `A RESTART COMPLETES THE CHANGE`; the
failure (`07`) of either shows `REQUEST FAILED`. Nothing restarts the
machine.

The prompt shows the description's rows and then `ENTER: APPROVE` and
`ESC: CANCEL`. Confirmation generalises "Physical installation
confirmation" above. The completed presentation carries a
CLOCK_MONOTONIC sample taken after successful full-frame submission, and
only the evdev adapter can offer the selected Attempt a press. A press
counts when it is a key press, not a repeat or release, on a device
secure attention reads, of a key no such device already holds, stamped
strictly later than that sample, while the exact request is still
visible outside drain and the attention lifetime remains, and it is not
the press that made the selection. Modifier keys themselves (Shift,
Control, Alt, Super) are not counted, nor are the brightness keys and
codes outside the keymap, which secure attention never reads; every
other key counts, Caps Lock and Num Lock included. The first counted
press decides:
`KEY_ENTER` with no Control, Alt or Super held, stamped at least 500 ms
(`APPROVAL_SETTLE`) after the sample, approves, and the existing atomic
cancellation/commit transition then consumes the confirmation before
sending the exact commit, root's description, as for an installation.
Any other first counted press ends the request unapproved, as Escape
does: another key, keypad Enter, an Enter inside the 500 ms, or an Enter
with Control, Alt or Super held. The attempt cancels with root (`15`)
and the screen drains, showing `RELEASE KEYS AND BUTTONS` until the key
is released. Escape and a modifier pressed alone are not that first
press: Escape cancels as it always does. Presses from two keyboards are
taken in the order their reports are read, so the first counted press is
the first delivered, with one exception: until the commit, or for a
login disclosure step until the next step is presented, a key other than
Enter stamped before the approving Enter, read after it from another
keyboard, withdraws the approval and ends the request the same way. A
receipt already sent is then abandoned with `15`, as Escape abandons
one. The commit and
that withdrawal take the attempt from active by one atomic transition
each, so exactly one of them happens. Otherwise, once the first counted
press has decided, later presses neither approve nor end the request.

The settle discards an Enter already in flight when the prompt appears;
it does not answer a habituated Enter on a prompt the person opened
(`applications/privilege-separation.md#the-v1-operations`, Consent). The
first-press rule is what keeps a security key's OTP interface from
approving where its exclusion fails: it types modhex letters before its
Enter, and its first letter ends the request. Nothing else approves or
ends the request: a press stamped before presentation or held from
before it, repeats and held logical keys, and injected, automation,
control, Wayland and bridge input. A security key's own keyboard neither
approves nor counts, though its Escape still cancels. A replaced or
hidden prompt confirms nothing.

Host tests drive a rollback's, a hostname change's and an update's
prompt against a scripted authority to its one commit and its success
screen, an Enter inside the settle and a letter first each ending it, an
earlier-stamped letter read after the approving Enter withdrawing it
before the commit and not after, a disk installation's Enter confirming, through each `9d` and `9e` answer
above and request 19's `99 02`, and the `1f` decoder, the `H` row's
forms and the menu taking the answer held as it opens; device-dispatcher
tests cover `B`'s and `H`'s selection, the first-press rule, the drain
after a press that ends the request, a security key's own keyboard and
the lock surface. Source pins hold what they cannot: that no test-only
switch decides `B` or `H`, that only the evdev target offers the
attempt a press, and that the rule above is the only approval.
`native-deploy-rollback` reads a booted system's rollback and hostname
prompts and the `H` row off the screen and shows that injected input
and a non-Enter key first commit nothing and that production's control
socket refuses key requests outright (td-authd/DESIGN.md, "Elevation
operations"); `native-update` approves an update with Enter
(td-update/DESIGN.md). Both press Enter about 700 ms after the prompt
is on glass, to allow the 500 ms settle. Host tests exercise the timing boundary.

The login-key disclosures, enrollment's and the one-key and
remove-every-key removal disclosures (TOKEN-LOGIN.md increment 5's A4),
take the same Enter, live since that increment's A5 admits a write. It
is pressed on the operation's first step, which carries the disclosure,
under the rules above while no PIN field is open, and confirms that
step's presentation receipt rather than a commit: the client presents
the step at root's first `04`, sends nothing while root's later `04`
polls find it unapproved, and sends the receipt, the exact description,
at the first poll after the approving Enter. A PIN field's own Enter
submits the field and never counts as approval. A press that ends the
request acts as on an elevation's prompt, cancelling with `15` and
draining; every other login step's receipt still follows its
presentation. A live boot's whole-disk installation keeps its fresh
Enter.

A disclosure prompt is taller than any other login prompt authorized
by an enrolled key. With its
time line a one-key enrollment's is 18 rows and a removal of seven of
eight keys 16, so at the prompt's doubled scale they are shown whole
from 768 rows of output (1024x768 and 1366x768 among them; a disk
proof's or an upgrade's prompt may instead fall back to the single
scale there, "Storage operations") and, at the
single scale below 800x600, at 640x480; on an 800x600 output the
one-key enrollment's refuses as any prompt that cannot hold its rows
does, and the operation fails before any token I/O, while a two-key
enrollment's, 14 rows, fits. Any login step whose prompt an output
cannot hold whole ends the operation with `THIS SCREEN IS TOO SMALL /
FOR THIS PROMPT` rather than the generic failure. A disclosure's Enter
confirms only its own prompt: the next step's presentation clears the
confirmation. Device-dispatcher tests approve a two-key enrollment's
disclosure through `read_device`, with a letter first, a digit, keypad
Enter and Enter under Control ending it with a drain, and Shift alone,
a repeat, an Enter another read keyboard holds and a security key's own
keyboard counting nothing. Every dispatcher press is stamped far past
the settle; the settle itself is held by the client's host tests, and
the withdrawal by an earlier-stamped key by its host test of an update's
prompt. Login disclosures reach the same `approve()`; no host test
withdraws one. Host tests also drive each
disclosure's receipt against a scripted authority, and the whole status
sequence of every operation approves with Enter.

### Login-key operations

TOKEN-LOGIN.md's key management starts on the attention menu, live
since its increment 5's A5. A fresh physical K, before the lifetime's
operation, opens the key-management screen: `1` enrolls one key, `2`
two, `A` adds a key and `D` removes keys. On that screen the menu's own
letters select nothing, and Escape still cancels. Each choice is the
lifetime's one operation, read under the menu's rules (a fresh press,
from a device secure attention reads, of a key no other such device
holds), so a security key's own keyboard neither opens the screen nor
chooses on it. A screen that fails to paint consumes the lifetime
instead: a choice the person cannot see is no choice. Nor is one on a
screen still on its way: each key-management screen names the paint that
shows it, the first from its setting, as a prompt's presentation does,
and a press on it chooses nothing until that paint is on glass. With a
flip in flight the repaint is only owed, so `K` then `1` faster than the
flip selects nothing; the same `1` once the screen is shown selects.
Unlike a prompt's confirmation, the gate is read when a press is
processed, not against its timestamp: where a paint presents
synchronously (fbdev), a `1` queued in the same read as `K` selects.
That is typeahead from a device secure attention reads, not an unseen
screen.

`D` needs the enrolled key list, which td-authd's `1a` answer supplies
(`td-authd/DESIGN.md`, amendment 1; TOKEN-LOGIN.md increment 4's C3).
The list is the last `1a` answer's, which the authority worker keeps in
a handle the input bindings read when `D` is pressed; without one `D`
sends nothing and ends the choice, showing `NO LOGIN KEYS ENROLLED` when
that answer was unenrolled, or its cause's rows when unavailable, and
`LOGIN KEY STATE NOT KNOWN` only with no answer at all: the direct
profile, which has no authority, since the paired profile always has
one once connected. With a list, the screen shows
`REMOVE: PRESS 1 TO N THEN ENTER` and the chosen positions; digit 1 to N
toggles that position, and Enter selects the nonempty set in position
order, each slot with its listed fingerprint. Device-dispatcher tests
read lists and states through root's `9a` bytes.

The private client sends the choice as `1b`: `07` unlock, `08 01` or
`08 02` first enrollment, `09` addition, or `0a`, a count and that many
position-and-fingerprint slots for a removal, exactly as td-authd's
`login::Selection` decodes it. Root starts every one (TOKEN-LOGIN.md
increment 5's A5): `9b 01` keeps the nonce, any other answer, the
earlier refusal `9b 00` included, is a protocol violation, and no
description exists until the worker's baseline (`91 0b`). The client
checks root's descriptions without the record or the device:

- the first must pass consent's `login_start` and keep the `1b` nonce,
  owner and account 1000, the selected operation with its key count or
  removal slots, and its ceiling; it may arrive while root waits for the
  worker (`03`), to present (`04`) or with an end;
- each later change is admitted only after its predecessor's
  presentation receipt and only through `login_successor`, with `04`,
  an end, or `03`: root that read the next invitation and then stopped,
  at its deadline or on a cancellation, describes that step while it
  reaps the worker. Presenting it still needs `04` and committing it a
  receipt, so admitting it under `03` lets nothing through;
- a disclosure step's receipt (TOKEN-LOGIN.md increment 5's A4) is
  sent only once its Enter approves ("Elevation consent"); every
  other step's receipt follows its presentation;
- in an addition, the new key's prove, repeat and probe never name the
  key the authorize step named: a rule spanning more than one step,
  which consent leaves to its reader;
- the commit (`05`) is legal only for a presented step that
  `login_successor` admitted as `Last`, and success (`06`) only after
  it.

A refusal ends the paired generation, as a secret operation's changed
request does. Root's `0c` for the presented step that asks for a PIN
opens the PIN field (below), and a PIN step's successor (under `04`,
`03` or an end) or its commit is admitted only after this client sent
that step's `1c`: root moves past a PIN step only once it has the PIN.
A `0c` after the `1c`, for a step that asks none or for one not yet
presented is a violation. An end
(`0d`, `0e`) carries a typed
kind and detail, shown as TOKEN-LOGIN.md's "Failure texts" says. The
client accepts exactly the ends root's supervisor can produce where it
stands, and anything else is a violation: kind and detail outside that
table; an uncertain end before a write's acknowledged commit or a
certain one after it; kind `0e` under `0d`; `80` before its own `15`;
`81`, `82` or `83` other than for an addition, a first enrollment or a
removal, or once a description exists; no description once one was
given; and after the commit any step but the committed one. Escape's
cancellation shows nothing new, since the screen is closing. The
client's own says why and withdraws the prompt: `TIMED OUT` once the
attempt's deadline has passed (it always passes before root's), `THE
OPERATION FAILED` when a presentation failed.

Attention-screen rows are the chrome font's, 5x7 from 24 pixels in,
doubled only on an output of at least 800x600 as a prompt's Unifont
is, and 18 scaled pixels apart. The first row keeps its long-standing
place, `(height - 248) / 2`, wherever the whole block, the last row's
foot included, fits below it, so the boot oracles' rows do not move (on
1280x800 the title at 276 and the notice at 312); only an
output too short for that moves the block up, as little as makes it
fit. Rows that cannot all fit at that pitch even from the top close up
to the output's height, never closer than the glyph's height and one
scaled pixel: only the menu with a failed revocation's notice on 320x200
needs it ("Session lock and login-key entry", the revocation). A row
wider than the output's columns, its width less 48 over the scaled
advance, wraps at a space; a row that fits is drawn as it is.

The attempt's lifetime is td-authd's ceiling for the selected operation
(`login_ceiling`, td-authd/DESIGN.md amendment 6: 120 seconds per key
ceremony, plus the reading allowance for an operation that discloses),
fixed at the selection and never renewed. A removal's selection carries
the count it leaves of the list it was chosen from, which fixes its
ceiling, and root's description must agree. A prompt's time line
accepts at most its own request's ceiling, so only a two-ceremony or
disclosing login prompt may show more than 120 seconds.

Host tests drive every operation's whole status sequence against a
scripted authority, each PIN step's `0c`, the person's typing and its
`1c` included; a changed nonce or kind; skipped, repeated and
unpresented steps; the authorizing key's reuse; a commit before the last
step; cancellation at each stage, the PIN field's among them; a
successor root read as it stopped; every end kind and its text; exactly
root's reachable ends, at every point of every operation; the client's
own cancellation's text; and the ceilings.
Device-dispatcher tests cover the screen's choices through `read_device`,
one operation per lifetime, their refusal outside attention and from
a security key's own keyboard, and none before the screen is on glass.

#### The PIN field

TOKEN-LOGIN.md's PIN entry. Every login operation's PIN steps reach
it: an enrollment's, an addition's and a removal's from the `K` screen,
and an unlock's, whose `1b` only the lock surface's chord sends, only
while the login state is enrolled ("The lock surface" below).

It opens when root answers a poll with `0c` for the current step, which
must ask for a PIN (consent's `asks_pin`) and have this client's
presentation receipt, and only once. First the client checks its own
process as td-secret's login worker checks itself
(`store::require_protected_memory`), by mounting td-secret's memory rule
(td-secret/DESIGN.md): `/proc/swaps` lists no swap on storage (zram
without a writeback device keeps its pages in memory), or is absent
because swap is compiled out, and `/proc/self/limits` gives a zero
core-dump soft limit. All are bounded safe `std` reads of `/proc` and
`/sys/block`; no syscall is added. A refusal cancels (`15`) and shows
`PIN ENTRY NEEDS NO
SWAP AND NO CORE DUMPS`; no field opens.

The field is drawn beneath the presented step's prompt, which stays on
the screen pixel for pixel as presented, every row of it (the operation,
the key's fingerprint, its remaining attempts, the time line), so the
person sees what the PIN is for while typing it; the prompt also stays
the retained request its successor must follow. The prompt's rows are
centred and never move: a row gap below the last of them, in the
prompt's font and scale, comes `ENTER THE PIN FOR THIS KEY`, then a row
gap and one row of square masks, three prompt pixels a side at a
four-pixel advance, so all 63 fit one row from 320 pixels wide; a row
gap's margin stays below. `TOUCH YOUR KEY` later takes the first row's
place. The scene holds only the count, never a byte, so no glyph of a
typed character can be drawn. A new prompt, a notice, draining or
closing replaces it.

Where the band the prompt leaves free beneath it cannot hold the field
whole, 31 pixels at the prompt's single scale and 62 at its double, the
field is never squeezed, scrolled or drawn over the prompt. Instead a
PIN step's prompt is refused when it is prepared, as one too tall for
the output is: the step is never presented, so the client cancels with
`THE OPERATION FAILED` before any receipt, and root never reaches its
`0c`, so no PIN reaches the key (the worker has already read its
retries to describe the step). Opening the field checks the band
again as a backstop. No PIN step's prompt fits 320x200 at all, so none
is shown there; at 320x240 and 1280x800 every PIN step shown holds the
field; at 800x600 the five tallest, removals of five keys or more, are
refused at presentation, and the widest login prompt is shown at
1024x768.

Keys reach it only from the evdev adapter, as a selection does, and only
after the lifetime's operation was chosen, so the press that chose types
nothing: a fresh press, from a device secure attention reads, of a key no
other such device holds. Repeats never type, a security key's own
keyboard types, erases and submits nothing and its Shift is no Shift
(its Escape still cancels), and automation, control, Wayland and bridge
input cannot reach it. The keymap is `us`: printable ASCII only, Space
included, at Shift's level while a read device holds Shift; the keypad
types its NumLock character whatever Shift and NumLock say; Caps Lock is
ignored, and under Control, Alt or Super nothing types, erases or
submits. Backspace erases one byte; Enter (either) submits once the
field holds at least four bytes, and before that does nothing; a 64th
byte refuses, and every other key is ignored. Escape cancels the whole
operation. Keys pressed before the field opens are dropped, not held for
it: the person types once its screen asks.

The field takes keys only once its own paint is on glass, as a prompt's
confirmation does. Opening it answers with that paint's
`NoticePresentation`; the worker waits for it on the
`PresentationClock`, outside the runtime lock and bounded as a prompt's
presentation is, and then, only while that field is still on the
screen, the runtime reads the monotonic time it completed. Until then no
key types, whatever its time; afterwards a press types only when its
evdev timestamp is after that completion, so a press queued before the
field opened, or delivered late in a batch, is dropped. A wait that
fails or a field withdrawn meanwhile closes it, and a paint that fails
as it opens or after a key takes it off the screen and closes it.

The PIN lives in the attempt's fixed 64-byte buffer, zeroed with
`fill(0)` and `black_box`, td-authd's `Cleared` idiom, with no
`unsafe`. It is never put in a `String` or `Vec`, and the key type's
`Debug` hides its byte. The buffer is zeroed as the PIN is copied out,
on Escape, on the client's own cancellation, at the attempt's deadline,
at any end root reports, on a violation, when the send fails and when it
is dropped. The authority worker takes a submitted PIN at its next poll,
within its 250 ms tick: it writes `1c`, the step's canonical description
and the PIN into a fixed request buffer and zeroes the field as it
copies. The channel's `Exchange` sends and receives separately, so the
request is zeroed as soon as its write returns, whether it succeeded or
not, before root's `9c` is awaited, and again when dropped. Both the
input thread and the authority worker take the field's lock before the
runtime's, and nothing takes them the other way.

The take and cancellation race on the attempt's one state. The take
moves it from active to sending in a single compare-exchange, and
Escape's mark is one atomic change of the same state, so exactly one
comes first. A cancellation first leaves nothing copied. One after the
take is checked again immediately before the write: the request is
zeroed unsent, and the next poll cancels (`15`); the deadline passing
there does the same and times out. The residual is a cancellation after
that check: the PIN was committed to the write, and root gets the `15`
next, exactly as for an Escape just after the send. Root drops a PIN
whose operation was cancelled; the key may still have been asked for it
once.

Root answers `9c 00`, and the field gives way to `TOUCH YOUR KEY`, or
`9c 01`: its operation had ended or its deadline passed, the PIN was
dropped, and the end follows. Anything else is a violation. A wrong PIN
is the worker's typed failure, so root ends the operation with kind
`01` and the screen shows `WRONG PIN`; nothing retries, and another
attempt is a new operation from a new chord. The field shares the
attempt's lifetime, the operation's ceiling: its deadline zeroes the
field, cancels and shows `TIMED OUT`, and a key after it types nothing.
A paint that fails to open the field or show the touch request cancels
with `THE OPERATION FAILED`; one that fails after a key zeroes the field
and cancels the attempt, which shows nothing more.

Host tests cover the `0c`, typing, `1c` and touch sequence and its exact
bytes; no PIN taken or sent before root's `0c`; a successor or commit
before the `1c`, and a second `0c` or another answer to it, refused;
`9c 01`; a wrong PIN; the deadline while typing; the memory check's
refusal and its parser; the buffer zero after every way out, a dropped
buffer and request observed through a test-only drop hook; the request
zero between the scripted wire's write and its read; Escape and the
deadline between the take and the write, sending nothing, and Escape
after the write, followed by `15`; a field whose paint is queued behind
a flip taking no key until it lands, then a late batch typing only its
press after the landing; a failed paint closing the field; a PIN step
too tall for its field never presented; the field's bounds; two PINs of
one length painting the same pixels; and the presented prompt's pixels
on glass unchanged by the field and by typing. Paint tests take every
PIN step consent accepts, each at its widest: none fits 320x200; at
320x240 and 1280x800 every one shown holds the field, its prompt rows
and their row gap are the presented prompt's bytes, and the whole frame
equals an independent drawing of the prompt, the field's row and masks
alone, for every length and the touch row, inside a row gap's margin.
They also cover the refusal at preparation where the band is too small,
the five at 800x600, the paint's backstop, a step that asks no PIN, and
a 64th mask. Device-dispatcher tests
drive the keymap, Shift, the keypad, Space, Backspace, Enter, Escape,
repeats, a second keyboard's held key, the bounds and Enter while too
short through `read_device`, and a security key's own keyboard typing
nothing but cancelling.

### Storage operations

The parts are the storage screen; the selector update
(`LoginSelection::SelectorUpdate`, polled as a login operation is, with
its own end table; `td-install/encryption/protected-selector-update.md`);
the disk proofs (`LoginSelection::Proven`) and the recovery-key profile;
the upgrade and its cancellation (`LoginSelection::Upgrade` and
`UpgradeCancel`, each with its own end table;
`td-install/encryption/protected-reencrypting-upgrade.md`); and the six
protector-management operations (`LoginSelection::Protector`, the `A`,
`R`, `X`, `N`, `T` and `E` rows and their screens;
`td-install/encryption/protected-protector-management.md`).
td-authd/DESIGN.md amendment 10 gives the wire, and those parts the
operations. Until the protected tier's activation
(`td-install/encryption/increments.md`, item 9), root refuses every
storage operation in a production build and decodes no disk proof
there, so the storage screen ends at `NOT AVAILABLE IN THIS BUILD`, and
the client sends no disk proof: `secret_client::DISK_PROOFS` is
`cfg!(test)`, as td-authd's `storage::OPERATIONS` is, a source test
pins the two to the same value, and activation lifts both together.

**The storage screen.** The attention menu gains `S: DISK ENCRYPTION`
below `H`'s row, so every row above keeps its place and only `ESC TO
RETURN` moves down (on 1280x800 `S` at 636 and `ESC TO RETURN` at
672; the twelve-row menu, 410 pixels at double scale, still starts at
176 on 800x600; `rows_top`'s fit rule, which keeps the output's last
line clear, moves rows up only where they must, and on 320x200 the
twelve single-scale rows close up to a 17-pixel pitch from 0). `S` is
not modhex, but the exclusion of a security key's own keyboard applies
to it as to every selection. A fresh physical `S`,
under the menu's rules and before the lifetime's operation, opens the
storage screen, which names its paint as the key-management screen
does and chooses nothing until that paint is on glass. Its rows are
`DISK ENCRYPTION`, then one row per operation, in operation-byte
order: `U: UPDATE THE BOOT SELECTOR`, `P: PROTECT THE DISK`, `C:
CANCEL PROTECTING THE DISK`, `A: ADD A DISK SECURITY KEY`, `R: REMOVE A
DISK SECURITY KEY`, `X: REMOVE THE RECOVERY KEY`, `N: CHANGE THE DISK
PIN`, `T: CLEAR THE TPM` and `E: RE-ENROLL A NEW TPM`. On that screen
the menu's letters select nothing and Escape still cancels. A choice is
the lifetime's one operation, read under the menu's rules, so a security
key's own keyboard neither opens the screen nor chooses on it; on the
lock surface `S` selects nothing, as no menu letter does.

`U` sends `20 01`. Root's `a0 00` shows `NOT AVAILABLE IN THIS BUILD`;
`a0 01` keeps the nonce, and the client then polls as for a login
operation: `91 0b` until the worker's baseline, then root's tag 16
description, which must keep the nonce and owner 1000 and carry the
selected operation; any other description, a second one or one before
the nonce is a violation that ends the paired generation. Root's `04`
presents it, its `ENTER: APPROVE` row replacing the generic Escape row;
it is approved under "Elevation consent"'s rules, and the receipt, the
exact description, is sent only after the approving Enter. Root's `05`
then asks for the commit, which the client sends at once, since the
Enter was the consent; a `05` before the receipt is a violation. A press
that ends the request ends it as on an elevation's prompt. Success (`06`) shows `BOOT SELECTOR UPDATED` and
the form's row: `THE NEXT BOOT ASKS FOR THE DISK PIN` (staged), `THE
NEXT BOOT NEEDS THE RECOVERY KEY` (direct, device-bound) or nothing more
(direct, FIDO2 primary). An end shows its kind's text:

| Kind | Shows |
| --- | --- |
| `20` VOLUME | `NO ENCRYPTED TD VOLUME` |
| `21` STATE | `THE DISK CANNOT DO THIS NOW` |
| `22` NOT CURRENT | `RESTART INTO THE CURRENT SYSTEM` / `BEFORE UPDATING THE SELECTOR` |
| `23` DEPLOYMENT | `THE SYSTEM BOOT FILES DO NOT` / `MATCH ITS MANIFEST` |
| `24` ESP | `THE EFI PARTITION IS FOREIGN` / `OR HAS TOO LITTLE SPACE` |
| `28` CHANGED | `THE DISK CHANGED; NOTHING WRITTEN` |
| `08`, `0f`, `10` | `TIMED OUT`, `THE OPERATION FAILED` |
| `0e` uncertain | `RESULT UNCERTAIN` |
| `80` cancelled | nothing |

A selector update's ends are exactly these, `0e` and `28` only after
the acknowledged commit, and `20` to `22` only before any description;
any other is a violation. The attempt's lifetime is the operation's
ceiling, 240 seconds, and its prompt's time line shows it.

**The upgrade.** `P` does not select yet: it opens the shape screen,
named by its own paint and read under the same rules, its title `PROTECT
THE DISK WITH:` and six rows, `T: TPM AND PIN - THE DEFAULT`, `K:
SECURITY KEYS ONLY`, then the trade-offs ENCRYPTION.md's phase 1 has the
FIDO2 choice disclose, each under its shape's name: `KEYS: AN ALTERED
BOOT CAN TAKE`, `THE DISK FROM ONE KEY USE`, `TPM: A FIRMWARE GUESS
COUNT` and `CAN ROLL BACK WITH ITS FLASH`. A choice opens the count
screen, `NEW RECOVERY SECURITY KEYS:` with `0: NONE`, `1: ONE` and `2:
TWO` for the TPM shape, or `NEW PRIMARY SECURITY KEYS:` with `1: ONE`
and `2: TWO` for the FIDO2 shape, then `MORE CAN BE ADDED ONCE
PROTECTED`. Every row is within the screen font's glyphs, which hold no
apostrophe, comma or parenthesis. The digit sends `20 02 S N` and is the
lifetime's one operation; Escape on either screen closes attention as on
the storage screen and cancels nothing at root, since nothing was sent.
`C`, `T` and `K` are modhex letters, which the exclusion of a security
key's own keyboard covers as it covers `B` and `H`. `a0 00` and `a0 01`
are the selector update's. Root's first description, tag 17's review,
must keep the nonce, owner and account 1000 and the chosen shape and
count; it is presented with the approval rows as tag 16's is, and its
receipt sent only after the approving Enter. Every tag 17 prompt
that cannot hold its rows, and a PIN step's field, at the doubled scale
is prepared at the single scale, as a disk proof's is
(`Prepared::with_time` learns tag 17 beside `login_proof`), and only
then. At double scale an output holds 18 rows at 768 lines, 19 at 800
and 14 at 600, and the deployment ID's row is one row from 1280 pixels
wide and two at 1024: the TPM review, 16 or 17 rows, stays doubled at
1366x768, 1280x800 and 1024x768 and falls back at 800x600; the FIDO2
review, four rows taller, falls back at all four; a key step's prompt,
as tall as a first enrollment's, the count's row in place of its
account's, is measured by the same rule with its field. Each later
description is admitted through consent's successor rule for tag 17 and
presented as a first enrollment's key step is ("Login-key operations"):
the PIN field opens on root's `0c` for a create, prove or repeat step,
and a successor or the commit follows only that step's `1c`. Root's `05`
after the last step's receipt asks for the commit, which the client
sends at once. Success shows `THE NEXT BOOT PROTECTS THE DISK` and `HAVE
THE RECOVERY KEY READY`. Its ends add to the table above:

| Kind | Shows |
| --- | --- |
| `22` NOT CURRENT | `RESTART INTO THE CURRENT SYSTEM` / `BEFORE PROTECTING THE DISK` |
| `27` TPM | `NO USABLE TPM:` then `NONE FOUND` (`01`), `NO SHA-256 PCR BANK` (`02`) or `ITS LOCKOUT IS ALREADY SET` (`03`), then `CHOOSE SECURITY KEYS ONLY` |
| `87` | `NEEDS AN ENROLLED LOGIN KEY` |
| `01` to `03`, `05` to `07`, `11` | a new key's, as TOKEN-LOGIN.md's "Failure texts" show a first enrollment's |
| `0e` uncertain | `RESULT UNCERTAIN` and `THE NEXT BOOT MAY NEED` / `THE RECOVERY KEY` |

The TPM shape's refusal is how the screen says why the shape is not
offered: the storage worker alone reads the TPM, so the person, told
why, chooses the FIDO2 shape in a new attention. An upgrade's ends are
`87`, `22`, and `20` and `21` from the baseline, only before any
description; `20`, `21`, `23`, `24`, a definite `28` and, for the TPM
shape alone, `27` only after the review's description and before its
receipt; a new key's `01` to `03`, `05` to `07` and `11` only after its
connect step; `0e` and `28` after the acknowledged commit; and the
selector update's `08`, `0f`, `10` and `80` where they can stand; any
other is a violation. The attempt's lifetime is the ceiling the count
gives, 240, 360 or 480 seconds.

**The cancellation.** `C` sends `20 03`, the lifetime's one operation,
whose tag 18 description is presented, keyed and committed as tag 16's
is. Success shows `DISK PROTECTION CANCELLED`, `THE NEXT BOOT MAY
NEED` and `THE RECOVERY KEY`. Its ends are `20` at any point before the
commit, `21` before its receipt, a definite `28` after its description
and before its receipt, `08`, `0f`, `10`, `80`, and `0e` and `28` after
the acknowledged commit, with the selector update's texts; its lifetime
is 240 seconds.

**Protector management.** The storage screen's protector rows open
their own screens, each named by its paint and read under the same
rules. Only a
screen's last choice sends the selection, which is the lifetime's one
operation; Escape before it closes attention and cancels nothing at
root, since nothing was sent. Every letter on these screens is read as
every selection is, under the exclusion of a security key's own
keyboard.

| Row | Operation | Opens | Sends |
| --- | --- | --- | --- |
| `A` | add a key | the role screen, then the authorization screen | `20 04 P R` |
| `R` | remove a key | the authorization screen | `20 05 P` |
| `X` | remove the recovery key | nothing: only a disk security key authorizes it | `20 06` at once |
| `N` | request a PIN change | the authorization screen | `20 07 P` |
| `T` | request a TPM clear | the authorization screen | `20 08 P` |
| `E` | request a re-enrollment | the authorization screen | `20 09 P` |

The role screen's rows are `ADD A DISK SECURITY KEY AS:`, `P: A PRIMARY
KEY THAT UNLOCKS`, `AND LOGS IN AT BOOT`, `R: A RECOVERY KEY THAT ONLY`,
`UNLOCKS THE DISK` and `TPM DISKS TAKE RECOVERY KEYS ONLY`. The
authorization screen is a disk proof's without `K`: `AUTHORIZE WITH:`,
`R: THE DISK RECOVERY KEY` and `S: A DISK SECURITY KEY`.

`a0 00` and `a0 01` are the selector update's. The descriptions:

- Root's first description must keep the nonce, owner and account 1000,
  and carry the selection's operation, proof and role. Each later one
  is admitted through consent's successor rule for its tag.
- Each prompt is prepared as a disk proof's: at the single scale where
  the doubled cannot hold its rows and field (`Prepared::with_time`
  learns tags 19 to 24 beside `login_proof`). At the four oracle
  outputs every prompt stays doubled, four tokens and a field included,
  except one. A TPM clear's security-key PIN step falls back at
  800x600, with or without a pending request.
- A proof step is presented as a disk proof's, and a new key's step as
  an upgrade's. Tag 21's identify step awaits approval as a login
  disclosure step does, its receipt sent only after the approving Enter.
- A removal's choose step opens a one-digit field on root's `0c`. Its
  row is `TYPE A NUMBER FROM THE LIST`; once sent, `KEY CHOSEN`. A
  digit naming a removable token, by consent's `Removal::removable` over
  the description, is sent as `1c` at once; any other key is ignored,
  and Escape cancels. The next description must carry that digit as its
  chosen position, or the generation ends, as for a nonce not kept.
- Root's `05` after the last step's receipt asks for the commit, which
  the client sends at once.

Success shows `DISK SECURITY KEY ADDED`, `DISK SECURITY KEY REMOVED` or
`DISK RECOVERY KEY REMOVED`; for a request, `PIN CHANGE REQUESTED`, `TPM
CLEAR REQUESTED` or `TPM RE-ENROLLMENT REQUESTED`, then the request's
next-boot rows as its description shows them. The ends add to the kind
tables above:

| Kind | Shows |
| --- | --- |
| `21` detail `01` | `THE DISK TAKES NO MORE KEYS` / `IN THAT ROLE` |
| `21` detail `02` | `EVERY PROTECTOR LEFT IS NEEDED` / `TO KEEP THE DISK OPENABLE` |
| `21` detail `03` | `THE DISK HAS NO TPM PROTECTOR` / `FOR THIS REQUEST` |
| `04` detail `01` | `THAT IS THE KEY BEING REMOVED` / `AUTHORIZE WITH ANOTHER KEY` |
| `04`, `25`, `26` and a proof's `01` to `08` | a disk proof's, as TOKEN-LOGIN.md's "Failure texts" show them |
| `01` to `03`, `05` to `07`, `11` | a new key's, as an upgrade's |
| `0e` uncertain, for an addition | `RESULT UNCERTAIN` and `THE NEW KEY MAY OPEN THE DISK` / `EVEN IF IT IS NOT LISTED` |

`21` with detail `00` keeps the selector update's text. A kind that is
both a proof's and a new key's shows the same text at either.

Where each end may stand; any other is a violation:

- `21` from the baseline, with no detail or the selection's own
  (`01` for an addition, `02` for either removal, `03` for a
  request): only before any description;
- `20`: before the commit;
- a definite `28`: from the first description on;
- the proof's `01` to `07` and `26`, a recovery-key proof's `25` and a
  removal's `04` detail `01`: from the proof's first step to the
  commit, never at the choose step;
- an addition's new-key kinds, `11` among them: from its connect step
  to the commit;
- `0e`: after the acknowledged commit;
- the selector update's `08`, `0f`, `10` and `80`: where they can stand.

The attempt's lifetime is amendment 10's ceiling: 360 seconds for an
addition or either removal, and 240 for a request.

Host tests drive each operation's whole status sequence, the choose
digit among its secrets. They cover each end where root can send it and
where it cannot; another operation's, role's or proof's first
description; a step past another position; and the authorizing key's
reuse. They also cover the choose profile, every prompt at the four
oracle outputs, and the screens through `read_device`: before they
are on glass and from a security key's own keyboard.

**Disk proofs.** On the key-management screen, while the last `1a`
answer's protected byte reads `01`, a choice of `1`, `2` or `A`, or a
removal's Enter, does not select yet: the screen shows `AUTHORIZE
WITH:`, then `R: THE DISK RECOVERY KEY`, `S: A DISK SECURITY KEY` and,
for an addition or removal, `K: AN ENROLLED LOGIN KEY`, named by its
own paint and read under the same rules. `R` and `S` send `1b 0b 01`
or `1b 0b 02` and the operation's selection, and `K` the ordinary
`1b`. The operation is the lifetime's one selection only once this
choice is made; Escape before it cancels nothing at root, since nothing
was sent. A build without `DISK_PROOFS` ignores the byte, so its
choices select at once as before and the authorization screen never
shows; root's byte reads `01` before item 9 only where reading the
marker failed, which ends a first enrollment with `84` as before. While the byte reads `00` the screen is as before, and a
first enrollment's `1b` meets root's `84` on a protected machine whose
marker appeared since. The client checks a disk proof's descriptions
as a login operation's ("Login-key operations"), through consent's
start and successor rules for tags 13 to 15: the proof's steps first,
the chosen proof in every step, and no identify or authorize. A
removal's commit follows its last proof step. Root's `86` shows `THIS
MACHINE HAS NO DISK PROOF`, and the storage worker's ends the rows
TOKEN-LOGIN.md's "Enrollment, addition and removal" adds to its
"Failure texts". The ceilings are amendment 10's. Root's `86` and the
volume's `21` come only before any description, `20` at any point, `25`
only after a recovery-key step's description and `26` and `28` only
after a description, `28` definite; a proof's enrollment never ends
`84`. Any other end is a violation.

A disk proof's prompt is taller than its operation's: it adds the
proof's row, and a recovery-key enrollment or one-key removal discloses
on the step that also opens the field. So a disk proof's prompt that
cannot hold its rows and its field at the doubled scale is prepared at
the single scale instead, and only then (`Prepared::with_time`); one
the single scale cannot hold either is refused as too small, and no
prompt but a disk proof's and an upgrade's (tag 17, "The upgrade"
above) ever falls back. At 768 rows of output a one-key
enrollment's first proof step, either proof, and a recovery-key removal
leaving one key fall back; at 1280x800 the one-key recovery-key
enrollment's still does, needing 875 rows doubled; every other proof
step stays doubled. The prompt is the whole trusted screen at either
scale: the field goes beneath it in the prompt's font, masks only, and
a single-scale prompt's band and refusal are the PIN field's.

**The recovery-key profile.** Root's `0c` for a recovery-key step opens
the PIN field in its recovery-key profile; everything "The PIN field"
says holds but the following. Its row is `TYPE THE DISK RECOVERY KEY`.
It types only digits: a number-row digit, at either Shift level, and a
keypad digit whatever NumLock says, as the PIN profile types the keypad.
Attention reads no lock key, so a NumLock state from before it cannot
decide what the field takes. Every other key, Space and a
hyphen included, is ignored rather than typed, so the field holds the
48 passphrase digits td-protector's codec admits without separators
(td-protector/DESIGN.md, "Recovery key"). Backspace erases one digit;
Enter submits only at exactly 48 digits and does nothing before; a
49th digit is refused. Its masks are drawn in eight groups of six, one
mask advance apart, 220 prompt pixels in all, so the row fits from 320
pixels wide; the band and its refusal are the PIN field's. After `9c
00` the field gives way to `CHECKING THE RECOVERY KEY` rather than the
touch request. The 64-byte buffer, its zeroing, the `1c` write and the
take's race are the PIN field's; the 48 digits are `1c`'s secret bytes.
The client never parses or checks the key: the storage worker does,
and a codec refusal ends the operation as `25`, a keyslot that refuses
it as `26`. A disk authorize step opens the field in its ordinary PIN
profile and then shows `TOUCH YOUR KEY`, as a login authorize step
does.

Host tests drive a selector update's whole status sequence to each
form's success and every end in the table (the upgrade's and the
cancellation's, each shape and count's whole
sequence, the shape and count screens, every end where root can and
cannot send it, and the tag 17 fallback at 1024x768 and 800x600),
an Enter before presentation or inside the settle and a letter first,
the storage screen's choices and their
refusal outside attention, before the screen is on glass and from a
security key's own keyboard, the protected byte's choices and their
absence, `R` and `S` in a build without disk proofs, each disk proof's
whole sequence for all three operations at 1024x768, its ends where
root can and cannot send them, the recovery-key profile's keys, bounds,
masks and zeroing, the single-scale fallback at 1024x768 and 1280x800
with its masked field, and an ordinary prompt's refusal rather than
fallback (verified red).

### The lock surface

TOKEN-LOGIN.md's lock surface and login unlock. Production's first lock
is the generation's first paint (TOKEN-LOGIN.md increment 4's C7):
`Runtime::first_paint`, which `run_compositor` calls in place of its
first repaint, after the authority's Prepare and first `1a` and before
any input reader, overlay or client, locks in the paired profile when
that connect-time answer is enrolled or unavailable, any cause
(`Answer::locks`). The launcher keeps that answer apart from the handle
the worker updates (`Launcher::connected`), so a later poll's answer
gives the rows but never the decision: an unreadable state at connect
starts locked even if a poll reads it unenrolled before the first paint,
as D14 keeps such a session locked. Unenrolled, the live medium's every
answer, starts unlocked, and the direct development profile has no
authority and never locks. Every generation, a restarted compositor's
included, therefore starts locked on that rule, and no client pixel of
that generation precedes the lock surface on glass, with one exception:
the verified account handoff
(`td-install/encryption/protected-account-handoff.md`), the
connect-time answer's admission byte (`td-authd/DESIGN.md`, amendment
9). `01` makes that first paint the session instead, for that
generation alone, whatever the answer's state, and the source pin names
it as the one condition under which an enrolled or unavailable answer
does not lock the first paint. Only the generation's first answer may
carry it: the worker's `LoginPoll` ends the generation on a `01` in any
later one. The same amendment's cause `0d`, an unenrolled protected
machine, is an unavailable answer and locks; its rows say `NO LOGIN
KEYS ENROLLED`, `BOOT WITH THE DISK PIN OR A`, `PRIMARY DISK KEY TO
UNLOCK` (`secret_client::unavailable_rows`), which `K`'s `D` and the
lock surface's unlock chord show as their refusal too.
Under fbdev the
previous generation's last frame stays in `/dev/fb0` across a restart
until the first paint replaces it; it discloses nothing that generation
had not already shown. The scene's lock state is private to it, and
production's `Scene::unlock` only clears it. A source pin holds what the
compiler cannot: `Scene::lock` is the one write of `true`, `Scene::new`
starts unlocked, nothing borrows the state mutably, and every other
write of a `locked` field in any source writes `false`; `Scene::lock`
has two callers, `first_paint` under that condition and the live
`Runtime::lock_session`, which needs the paired profile and any
attention lifetime already draining; its one caller is the evdev
target, with the adapter's origin witness, reached only from the evdev
adapter's `lock_session`, which needs the paired profile and is reached
only from the key decision the bindings make for `Super+l` and the
menu's `L` (item 5 below), and from the suspend entry, which needs the
paired profile and an enrolled or unavailable last answer and is
reached only from a lid switch's close and an owed resume lock (items
6 and 7 below); and `first_paint` has the one caller above.
The adapter's entry ends an open attention lifetime first through the
target's drain, Escape's, so before an operation's commit its attempt
is cancelled, after it the screen drains and shows no result, and a
login unlock's lifetime stays locked; attention then closes onto the
lock surface once held input is released. Neither entry lets a failure
undo the lock: the adapter's locks even when the drain's paint failed,
and the runtime's sets the lock state before anything that can fail and
then tries every withdrawal whatever failed before it, a refused paint
being owed, so an error
reaches the input reader, whose cleanup closes attention, only with the
session locked and no client focused. A lock also clears a
draining unlock's success notice, so `SESSION UNLOCKED` never shows over
a relocked session. Like opening attention the
entries close the launcher and sheet, and their key capture in the
bindings with them, cancel a drag, withdraw keyboard focus and grabs,
and paint the whole output, answering with that paint's
`NoticePresentation`: while a draining attention screen still covers
the lock, that paint is the attention screen's.

While locked the scene's private screen is the lock surface, beneath
any attention screen: display rendering alone draws it, in the
attention screen's chrome, background and row place, as
TOKEN-LOGIN.md's lock rows ("Session lock"): the last `1a` answer's
hostname and username, then `LOCKED` and the state's rows (item 5's
"Rows" below). The scene keeps the rows, and the authority worker,
holding no lock, hands each later answer to the runtime
(`runtime::watch_login`), which repaints a lock surface on glass when
they change; an answer never locks or unlocks. No client pixel,
cursor, title or workspace bar is drawn, and a client's commit changes
nothing on glass.

Physical key, modifier and pointer routing stays on the lock surface. The
VM bridge refuses its snapshot and the application pixel-evidence oracle
reads zero. The native SSH viewer can obtain ordinary application focus
after the lock frame has reached the physical output. Its connection,
input and render contract is in `REMOTE-DESKTOP.md`. The evdev adapter runs no
ordinary binding on the lock surface (terminal, launcher, sheet, workspaces and tiling).
Input automation, public capture and observation, and clipboard
control already refuse the paired profile, the only one that locks. The
control socket refuses `gpu-stats` and `gpu-selftest` while locked.
It still answers layout and tiling requests including workspace,
focus, move, fullscreen, `send` to a workspace, `present` and `group`,
and focus, send and move of a named window. None of them delivers input or a pixel,
but a session process can choose which window has focus once the
session unlocks, and read window titles and the arrangement behind the
lock.

On the lock surface the chord, Ctrl+Alt+Esc or Ctrl+Alt+Delete, is the
selection: it opens attention
straight into a login unlock, the lifetime's one operation, and the
private client sends `1b 07`, while the last `1a` answer is enrolled.
Unavailable, the chord's attention screen shows the cause's two rows,
and unenrolled `NO LOGIN KEYS ENROLLED`; nothing is sent and nothing
more is selected in that lifetime, Escape returns to the lock surface,
and a state that could not be read resolves through the worker's
polling, after which the chord's unlock returns. A session whose state
turns unenrolled while locked so stays locked for its generation. The
attention screen opened there shows `PREPARING REQUEST`, never the
menu, and the menu's and key-management screen's keys select nothing.
The chord is read under the selection's rules: its Escape or Delete a
fresh press, and Control and Alt held, each on a device secure attention
reads, so a security key's own keyboard's chord leaves the lock
surface as it was; its Escape still cancels an unlock another keyboard
opened. One attention lifetime carries the
whole chained unlock, each step admitted and presented as "Login-key
operations" says, the PIN field included.

Root's `06` for the committed last step of that unlock, and nothing
else, leaves the lock surface. Every attempt holds the evdev adapter's
seat (`input::Seat`), weakly. On `06` the authority worker, holding no
lock, calls it; it takes the input bindings, then the input target,
then through it the attempt's field and the runtime, every input
reader's order, so nothing inverts. Under the bindings lock it requires
that this attempt is still the open lifetime's, that attention is
open, and that the unlock was committed with no cancellation since; it
then leaves the lock state and drains attention as Escape does, through
the runtime's drain and not the target's, which would cancel the
attempt that succeeded. The screen keeps `SESSION UNLOCKED` above
`RELEASE KEYS AND BUTTONS`, without Escape's `CANCELLING REQUEST`,
until every held key and button is released; attention then closes,
and the ordinary screen, focus and cutoff return as for any close. No
key started that close, so it settles by time ("Physical secure
attention"): the first key the person types after the unlock reaches
the session once it is stamped past the window.
An Escape that came first, even after the commit, ends the lifetime
still locked whatever root then reports. A `06` out of order, before
the commit, for another step or nonce, or as a new lifetime's first
status is a protocol violation that ends the paired generation without
leaving the lock surface. The next generation starts locked again on
the first paint's rule. A failure shows its text on the attention
screen, still locked; Escape returns to the lock surface
and a new chord opens a new lifetime. This build's root answers an unlock
`NO LOGIN KEYS ENROLLED`, or `LOGIN KEY STATE UNAVAILABLE: DIRECTORY
DAMAGED` while the directory is missing, before any description.

Host and device-dispatcher tests drive the lock surface over a
committed client window: the frame on glass equals an independent
drawing of the lock surface, no client pixel and none after a commit;
no focus, key, modifier or pointer reaches a client; no binding runs;
the chord's unlock with no menu, one per lifetime and a new one after
Escape; a security key's own keyboard refused; the whole chained unlock
through the device dispatcher, its PIN typed on the keyboard, to `06`,
unlocked with the window on glass and focused; a `06` with a key held,
drained under its success notice until the release; the first key after
an unlock reaching the session from either keyboard, a key straddling
its settle window dropped whole, Escape's close still discarding another
device's first report, a lid or resume lock over an open screen
settling, a report inside its window dropped and counted, so the chord
that follows unlocks at once, a resume's triggering batch dropped as
stale and the next batch's chord taken whole, and a lid or resume lock
during Escape's held drain staying a key close; locking with the
launcher or sheet open, their capture closed; a failure's text, still
locked; Escape before and after the commit, still locked; and forged and
out-of-order `06`s. Host tests of the locked start cover the decision
for each state, unenrolled, no answer and the direct profile;
every frame a recording output is handed, the first being the lock
surface; relock in each generation after an unlock; the rows' exact
places and a 63-byte hostname's wrap at 1280x800, 800x600 and 320x200;
the rows following later answers, never locking or unlocking; the
chord on each unavailable cause, its rows and nothing sent, then its
unlock once the state reads enrolled; a state turned unenrolled while
locked; and the pin. Host tests of the live entries cover `Super+l`
on each state, with no answer, from either Super and in the direct
profile; its precedence over the open sheet and launcher, through the
device dispatcher, and that no client receives its `l`; the menu's `L`
on each state, and its refusal on the key-management screen, after the
lifetime's operation, in the lock surface's unlock and from a security
key's own keyboard; `Super+l` read as the menu's `L` and locking nothing
once an operation is chosen; a lock before an unlock's commit, which
cancels it, and after it with a key held, which drains under Escape's
screen and leaves root's success unshown and the session locked; the
adapter's entry refusing the direct profile; and the sheet's row in the
paired profile alone. Host tests of a lid close and a resume
replay `SW_LID` reports and clock gaps through the adapter: a close on
each state and in the direct profile, an opened lid and another switch
locking nothing; the lid's admission on the answer at connect and its
sysfs classification; its keys, buttons and motion reaching no binding,
pointer or client; gaps of 1.5, 2 and just over 2 seconds, time awake,
discarded, exhausted and unreadable samples and the state rule; a batch
whose key reaches the lock surface after a suspend and the window after
a short one; a client's repaint held until the lock; a new window's
focus, a key, a modifier, a button and motion withheld while the lock
is owed; a device lost at a resume releasing its held key and button
only once the lock is made; a refused lock staying owed and retaken
while the reader reads on; the monitor checking at once, locking when
its half-second period ends with no input or repaint and when a held
repaint wakes it, and its lock with every reader gone, none of these
timed, since a loaded host can delay any thread for seconds; and both
triggers during an unlock and a removal, before and after the commit.
The desktop guest is increment 4's
`login-desktop`; no oracle on the stock, unenrolled image reaches the
locked path.

### Session lock and login-key entry

[td-login/TOKEN-LOGIN.md](../td-login/TOKEN-LOGIN.md) owns the login-key
tier, including when the session locks and what clients receive while it is
locked ("Session lock"). "Login-key operations" and "The lock surface" above
hold the screens; this section holds what enters them. A security key's own
keyboard ("Physical secure attention") is excluded from every selection,
confirmation and field below.

1. **One operation per lifetime.** The key-management screen selects one,
   and the lock surface's chord opens a login unlock with no selection at
   all. A disclosure's Enter ("Elevation consent") confirms its operation
   at its first step.
2. **The PIN field** ("The PIN field" above).
   "The screen accepts no credential bytes" has
   one exception. The field opens only after the current step has its
   presentation receipt and root has asked for that step's PIN. It reads
   only fresh physical evdev key presses from admitted devices that secure
   attention reads, never a security key's own keyboard, injected,
   automation, control or bridge input, held keys or repeats.
   Keys map through the `us` keymap; Shift is honoured as the level
   modifier inside the field, while Control, Alt, Super, Caps Lock and
   chords are ignored. Echo is one mask dot per byte; Backspace edits,
   Enter submits, Escape cancels, a 64th byte refuses, and nothing pastes.
   A security key's own keyboard types nothing into the field and cannot
   submit it, but its Escape cancels the step, as it cancels attention:
   cancelling is a denial, not a grant. A static password typed in scancode
   mode can include Escape, so a touch can end a step the person meant to
   finish, never complete one.
   The PIN reaches root through the paired client in a clearing owner and
   is never painted, logged or retained after sending.
3. **Successors.** "Unlock has no successor" holds for
   the application-store unlock only ("Immutable prompt presentation").
4. **Lifetime.** A login operation's attention lifetime
   is td-authd's ceiling for it, never renewed.
5. **Lock state.** The compositor learns the login state as
   td-authd/DESIGN.md's login-state amendment specifies. What a locked
   session shows and delivers, and what a lock does to an open
   attention lifetime, are TOKEN-LOGIN.md's ("Session lock"). A lock is
   complete only when its own paint has a presentation receipt under the
   rules below. Its entry points, all in the paired profile only:
   - **The state at connect.** `Launcher::connect` sends `1a` right
     after Prepare's answer, before the first repaint, and an enrolled
     or unavailable answer locks then. It sends `1a` again after every
     login operation's end and every 250 ms while the answer reads could
     not be read or its revocation byte reads pending (`01`): the authority
     worker asks after the secret client reports a login operation's end,
     whatever the end, and waits for work no longer than the next poll. The
     answer feeds `D`
     and the lock. It admits exactly `9a`'s shape
     (`td-authd/DESIGN.md`, "Login-key operation supervision"), with
     the username under td-authd's `primary_account` rule and the
     hostname empty or under td-firstboot's `Hostname::parse`, both
     compiled from those files behind the `auth/` `cfg_attr` pair and
     kept for the rows; any other answer, a revocation byte past `03`,
     an admission byte past `01` or a `01` after the generation's first
     answer included, ends the paired generation. `Scene::lock` has two
     callers, which the source pin of "The lock surface" holds: the
     generation's first paint, and `Runtime::lock_session`, which
     `Super+l`, `L`, a lid close and a resume reach. Every generation
     therefore starts locked when the state is enrolled or unavailable. A
     `1a` answer never locks an unlocked
     session (TOKEN-LOGIN.md, "Session lock").
   - **The revocation** (`td-authd/DESIGN.md` amendment 7). The answer
     keeps its revocation byte, `00` settled, `01` pending, `02` failed and
     restarting, `03` held. `02` shows `A CONSOLE SESSION COULD
     NOT BE CLOSED: RESTARTING` and `03` `SESSION REVOCATION FAILED AFTER
     A RESTART`: on the lock surface as its last row, below the state's,
     and on the attention screen below its padded rows and above its
     last, so no row the boot oracles read moves, and once only where
     the screen's own notice already says it. A later answer that
     changes the notice repaints whichever is on glass, never over a
     presented prompt. While the last answer reads `02` the worker sends
     no request that takes root's operation slot, which root then
     refuses as a protocol violation: neither a selection's first
     request nor a continuation, an enrollment's begin after its
     inspection or the new inspection after a failed enrollment. The
     worker gives the secret client each answer's byte before it starts
     or ticks anything, and the lifetime shows the restart notice
     instead (`Notice::Restarting`) and selects nothing more. An answer
     read `01` up to 250 ms before a
     selection whose request reaches root after the failure still ends
     the generation, as amendment 7 states for any such request; the
     next generation's check repeats the cutover.
   - **Rows.** Above the state's rows the lock surface
     draws the `1a` answer's hostname, then its username, both uppercase
     in the chrome font; with a one-row hostname, on 1280x800 the
     hostname is at 276, the username at 312, `LOCKED` at 348 and the
     next row at 384. An empty hostname draws no row. A hostname holds no
     space, so where it is wider than the output's columns the existing
     `wrap` breaks it at the column, as it breaks any row with no space
     to break at (a 63-byte name on 800x600, 62 columns, is two rows
     from 176, and on 320x200, 45 columns, two rows from 0); every other
     row fits 45 columns whole. The attention screen's rows do not move.
   - **`Super+l`.** It is in the binding list, and
     the help sheet has its row (`SUPER+L`, `LOCK SCREEN`, below the other
     chords), in the paired profile only. It is checked before the
     launcher's and help sheet's key capture, so it closes either and
     locks; always consumed, press and release, reaching no client, it
     locks while the last `1a` answer is enrolled or unavailable and
     does nothing while it is unenrolled, an open overlay included. On
     the lock surface it is consumed and the session stays locked. While
     attention is up the attention screen reads every key, so it is no
     binding there: on the menu, under the menu's rules, it is `L`, and
     once the lifetime's operation is chosen it selects nothing. The
     direct development profile leaves `Super+l` unchanged, the
     client's, and its sheet does not list it.
   - **`L`.** On the attention menu alone, `L: LOCK SCREEN` sits below
     `K` (on 1280x800 `L` at 528; `B`'s row, below it, at
     564, `H`'s, below that, at 600, and `ESC TO RETURN` at 636,
     "Elevation consent"). Every other attention screen
     keeps its rows, its last at 528, and the rows the boot oracles read
     (276, 312, 456) do not move. The eleven-row menu is 374 pixels tall
     at double scale and keeps the menu's long-standing top, 276 on
     1280x800 and 176 on 800x600;
     `rows_top`'s fit rule moves it up only on an output too short for
     that, as 320x200, where it starts at 0. Read under the menu's
     rules, `L` is the lifetime's one selection, never on the
     key-management screen, after another selection, in the lock
     surface's unlock or from a security key's own keyboard: while the
     last `1a` answer is enrolled or unavailable it ends attention into
     the lock, draining under Escape's screen until held keys are
     released, with nothing sent to root; unenrolled it shows `NO LOGIN
     KEYS ENROLLED`, sends nothing and selects nothing more.
   - **On the lock surface** the chord sends no `1b` unless the state
     is enrolled: unavailable shows its cause's rows, and unenrolled
     `NO LOGIN KEYS ENROLLED`, until Escape.
   - **A lock during an open lifetime** is TOKEN-LOGIN.md's: a
     pre-commit cancellation (`15`), a drain without the result after a
     commit, or Escape within a login unlock. It is made in the
     evdev adapter's entry, which ends the lifetime through Escape's
     drain and locks whether or not that drain's paint succeeded ("The
     lock surface" above). `L` reaches it with no operation chosen, and
     `Super+l` while attention is up only as the menu's `L`; a lid close
     and a resume are what reach it with one open, through the
     suspend entry, so an unlock, enrollment, addition or removal is
     cancelled before its commit and drains without its result after
     it.
   - **Request 19's refusal.** `99 01`,
     answered to the installation review's `19` before any description,
     shows `UPDATE CANNOT READ LOGIN KEYS` on the attention screen, as
     `99 00` shows its no-installation notice, and presents nothing
     (`td-authd/DESIGN.md`, amendment 8). The row is 29 columns, within
     the 45 the narrowest output gives a chrome row; `99 01` answering
     any other selection is a protocol violation, as any unknown start
     answer is.

   On an unenrolled account a lid close or resume does nothing, since
   neither is read (items 6 and 7). The live medium's root answers
   unenrolled, so it never locks.
6. **Lid switch.** When the connect-time `1a`
   state is enrolled or unavailable, the startup roster admits the ACPI
   lid switch's evdev node, a switch-only device reporting `SW_LID`; on
   an unenrolled account, with no answer and in the direct profile it is
   not admitted. Its close event locks while the last `1a` state is
   enrolled or unavailable; nothing else is read from it. Since
   admission is decided at connect, a generation that starts unenrolled
   reads no lid, a late one included, until the next generation. The
   node is classified from sysfs, as a touchpad is, with no new ioctl:
   its `capabilities/ev` declares `EV_SW` and no type but `EV_SYN`
   beside it, and its `capabilities/sw` declares `SW_LID`; anything
   unreadable is no lid. A node reporting `SW_LID` beside keys or axes
   is therefore no lid switch and is read as before, its `SW_LID`
   ignored. A lid switch never reaches the ordinary readers: admitted,
   its own reader acts on a close (`SW_LID` 1) and on nothing else; not
   admitted, it is not opened, but for a node that reads as one only
   after the hotplug poll opened it, which is closed at once ("Input
   hotplug" step 2). A lid switch that cannot be opened is
   reported and left out. A close lost to a dropped batch is not
   recovered (the switch state is not re-queried, which would be a new
   ioctl); resume detection still sees the suspend it would have
   preceded.
7. **Resume.** The kernel does not repeat an unchanged switch state, so
   a lid close cannot be relied on to precede every suspend. The compositor
   detects resume itself, sampling only while the last `1a` state is
   enrolled or unavailable: it compares how far the boot-time clock in
   `/proc/uptime`, which counts suspended time, and `std::time::Instant`
   have advanced since its last check. Each sample reads `/proc/uptime`
   between two `Instant` reads and is discarded when those differ by more
   than 100 ms. A gap of more than two seconds locks. The check runs before
   each input batch is routed, before each repaint and at least once a
   second, so no client receives input after resume before the lock. A
   discarded sample does not let the gated batch or repaint proceed: the
   sample is retaken until one is accepted or sixteen in a row have been
   discarded. Sixteen discards in a row, like an unreadable
   `/proc/uptime`, make the check unverifiable. With a baseline, an
   unverifiable check locks as a gap does, once, and drops the baseline;
   with none, it owes nothing and the batch or repaint proceeds, and the
   next accepted sample starts a new baseline without a comparison. Both
   reads are safe `std`, with no new syscall; `/proc/uptime` stays open
   and is read again from offset zero, so a check opens no descriptor.

   The monitor checks at once and then every 500 ms,
   for the whole generation: it holds the input seat itself, so the lock
   is made even once every reader has ended, as a USB-only seat's may at
   a resume. The evdev adapter checks before routing each batch and
   before a reader's teardown releases what its device held, so a lost
   device's held key or button is released only once the lock is made,
   and locks there. A lock is made through the same suspend entry as the
   lid's. It stays owed until the session is locked or the last state no
   longer locks: a lock refused before the lock state was set is logged
   and retaken by the next check, and the reader reads on. While a lock is
   owed and the screen is not already private, the runtime withholds
   every client's paint, focus and input: a repaint, a focus change (the
   keyboard's and the pointer's enter, leave and motion, a commit that
   maps a window or changes an input region included) and a key,
   modifier or pointer report are each deferred or dropped, and a
   deferred repaint wakes the monitor to make the lock, since the
   runtime's lock order keeps it from taking the input bindings itself.
   The baseline is dropped while the last state does not lock, so a
   suspend while unenrolled is never counted later.

   No new client frame is painted between the resume and the lock, but
   the pre-suspend frame may be shown again until the lock's paint is
   presented: a page flip queued before the suspend can complete after
   the first check, and the output watchdog's recovery of a stalled flip
   sets the last submitted buffer again. Neither carries a frame
   composed after the suspend, though either may be one that had not
   yet reached glass before it. The runtime counts the public paints it
   submits to the backend while a suspend's lock is owed, below the
   gate that withholds them, starting from zero at each suspend
   detection sees; `resume-state` ("Control channel") reports the
   generation's suspends and the last one's count, which this item says
   is zero.

   This depends on `Instant` being `CLOCK_MONOTONIC` on Linux, which
   excludes suspended time; Rust documents whether `Instant` counts
   suspend as unspecified. The td-vmm S3 case of TOKEN-LOGIN.md's
   increment 4 (`native-login-system`) is therefore the regression guard
   for the resume lock: a step of `td-builder check integration`, which
   main runs after each landing, and run by hand before landing any
   change to suspend detection and on toolchain bumps. It shows the lock
   surface before the first post-wake input and nothing but the lock
   after it first shows, and its guest then reads `resume-state` and
   requires the suspend counted and no client frame submitted while its
   lock was owed, the system-level guard for "no new client frame
   between the resume and the lock". The count is taken below the gate
   in the repaint, the one place the backend paints, so it guards the
   gate; the confinement tests pin that order and that the gate samples
   the clocks, which is what makes detection precede a paint. The guard
   is passive: it counts what was painted, and nothing in the guest
   forces a client commit inside the wake window.
   On x86 without a TSC that runs in S3 the kernel measures
   sleep with the RTC at one-second resolution, so only suspends longer
   than about three seconds are certain to be detected; TOKEN-LOGIN.md
   discloses that limit.

Only the generation's first paint, `Super+l`, the menu's `L`, a lid
close and a resume lock in the current profile, each only on an enrolled
or unavailable state, so
only a login unlock on a machine holding a record reaches the PIN field.

### Immutable prompt presentation

The shared `td-authd/src/consent.rs` value describes one session and one
operation: enrollment with an encoded platform profile, explicit recovery
policy and proof step, session unlock with a token role, one credential write
with the exact application name, credential name, external application UID and
requester UID, a whole-disk installation's fixed summary with escaped disk
labels, or one step of a login-key operation (td-authd/DESIGN.md). Its
private fields preserve construction checks.
Decoding validates bounded canonical framing and identities; it does not
authenticate a sender, prove nonce freshness or admit an operation. The
authority must supply fresh entropy and independently admitted identities over
its private channel.

The private renderer rasterizes every human-relevant operation argument once with the
pinned case-sensitive font and retains the exact immutable request beside
those pixels. The nonce is retained but not displayed. Every glyph must exist. It wraps bounded ASCII text with indented continuation rows without
case folding, and refuses an output too small to contain every row; clipped
arguments never produce a receipt. The raster is bounded to 256 MiB and one
exact output geometry. A mismatched render target fails before backend submission. Public scene rendering excludes these pixels.

`present_attention_request` requires the physical-input origin witness,
active paired attention outside cancellation drain and no compound commit.
The first request consumes the presentation slot. Only its exact next
enrollment step may replace it, owner, nonce, platform and recovery
fixed, or a login step's one legal successor under consent's
`login_successor`, or an upgrade step's under `upgrade_successor`, each
of which fixes nonce, owner and operation; the device data in it is
root's to admit. An application-store unlock has no
successor. It installs the prepared frame,
owes the entire output and repaints, naming the paint epoch that shows it.
A `PresentedRequest` containing the exact description is returned only once
that epoch is on glass (the receipt rules below). A failed paint, or one
that does not land in time, returns no receipt, discards the prepared prompt
and retains capture. A later flush
paints the attention menu. Repeated, skipped or changed requests refuse and
consume the retained predecessor. A failed successor preparation or paint
also leaves no predecessor to retry. Only a successfully completed close
followed by reopening creates a fresh initial presentation opportunity.
Failed-close recovery preserves the consumed slot. Draining or closing discards the retained prompt.

Under the KMS backend a withdrawn prompt's frame may still be queued: it can
reach the screen after its receipt was refused and before the withdrawing
repaint lands, since discarding the request does not revoke queued pixels.
No receipt is made for it, and the next frame replaces it. Rendering that
refuses before submission releases its frame state under either backend.

This receipt records a completed paint, not live authorization. The private
session client retains it only for the exact outstanding description and
accepts each next enrollment or login step only after its predecessor was
presented ("Login-key operations" above). Only the final proof, or a login
operation's last step, permits the private execution acknowledgement; it is
not another user prompt or token touch. Cancellation, expiration and channel
loss prevent further acknowledgement. The private root workers independently
check that sequence under `td-secret/DESIGN.md`. A handed-out receipt does
not revoke itself: the physical attempt and channel lifecycle enforce that
obligation. File and TPM-only application credential access and automatic
boot release are removed when this consumer is activated.

## Native headless automation

[AUTOMATION.md](AUTOMATION.md) specifies disposable hardware-free sessions,
their lifecycle, opt-in normal seat routing, session-guarded input receipts,
passive client-publication/completed-output observation, stamped public
capture, and separately enabled bounded clipboard-transfer holds. The hold
routes an existing opaque transfer endpoint without reading payload bytes,
adding syscalls, or weakening public Wayland admission. This is the primary
native integration platform; it does not replace independent compositor
interoperability checks.

## td-owned development VM bridge

[td-vm's host/guest bridge](../td-vm/DESIGN.md#the-hostguest-bridge) owns the
wire vocabulary, framing and bounds. td-vmm supplies the virtio console
byte stream through `--vm-port`. Seat startup retries discovery for at most two seconds because
the kernel publishes the port name asynchronously. td-seatd delegates the exact `org.td.vm.1` device, discovered in
kernel-owned sysfs, to the compositor account and records its `/dev/vportNpM`
path in a private compositor runtime file. The human and confined applications
cannot open it. The existing device-access proof includes this device when
present. The compositor opens the record and device without following final symlinks
or blocking, then validates each opened object's type, ownership and mode; no public Wayland object or
control-socket command acquires this authority. Ordinary boots without an
assignment do not start a bridge worker. An invalid or unavailable optional
bridge is reported without preventing desktop startup. Seat discovery and
assignment failures clear the optional record before admitting the desktop;
failure to clear that authority remains fatal. The human access probe reports
optional discovery failures separately and still checks every discovered,
present device for denied access. Seat assignment clears the record when the named port is absent and refuses a changed assignment
before granting ownership of a replacement device.

A host action first obtains a five-second, single-use snapshot. Every keyboard
event publication or selection revision advances the VM revision, so changing
focus away and back cannot revive an old action. Clipboard snapshots require
ordinary keyboard focus and refuse the secure-attention screen. Import refuses empty text and checks
that revision before replacing the seat selection and notifying the focused
client. Client ID zero is reserved for compositor-owned sources, this one and
Print's picture; ordinary clients start at one. Normal source cancellation and client replacement release
retained host text. No clipboard payload is logged.

Export asks the current selection source through the existing bounded
`wl_data_source.send` queue and an owned Unix socket endpoint. A single bridge
worker reads at most 64 KiB with the snapshot deadline and checks the revision
while waiting and immediately before returning text. Empty exports are refused
because source closure without data cannot prove a deliberate empty selection.
No runtime lock spans
endpoint I/O. Compositor-owned sources share one writer thread, started
whether or not a bridge is assigned, two queued transfers and the existing
five-second `conn::write_clipboard` bound. Queue exhaustion closes
the refused destination. This uses existing File ownership and syscall
surfaces, with no new unsafe code. UTF-8 and control-character checks match the
host boundary; the native terminal retains its normal bracketed-paste behavior.

The same worker publishes a validated, non-secret host-feed URL into the
compositor-owned volatile `vm-feed` file for `td-feed consume sources`.
Configuration does not alter login environments or grant host-command access.
The `git-key` operation below provisions only a guest Git public identity. A guest
cannot write the host clipboard without an explicit manager Copy action.
Host viewer focus is outside this protocol; the initial UI uses explicit
host-terminal actions rather than automatic desktop clipboard synchronization.


The `git-key` request carries a 32-digit lowercase hexadecimal instance ID and
revision zero. It cancels any clipboard lease and does not need keyboard
focus. The compositor atomically publishes the ID in its volatile
`vm-git-identity` file, then returns only a matching bounded public reply from
the UID-1000-owned `/run/td-guest/1000/git-key` file. A missing reply reports
pending; retrying the same request is idempotent. Directory ownership and
opened-file type, owner, link count and write permissions are checked before
reading. This is a private carrier operation, absent from public Wayland and
the control socket. [The guest helper](../td-vm-guest/DESIGN.md) retains the
private key in the primary human's persistent home. The compositor cannot
generate, import, export or enroll a private key through this operation.


The `workspace` carrier operation accepts only the bounded public clone plan
in [td-vm's clone contract](../td-vm/DESIGN.md#explicit-guest-clone-provisioning).
It cancels clipboard leases and publishes to compositor-owned `vm-workspace`,
then validates a matching bounded UID-1000-owned status. Explicit requests
replace the request inode so the helper can retry a failed attempt. The
compositor does not run Git, SSH, key tools or a terminal for this
operation. The helper owns
private configuration and staging; only the complete public plan and status
cross the carrier. Success is recorded workspace preparation, not live
inspection of human edits or agent readiness. Public Wayland/control clients
cannot invoke this operation, and neither clipboard sharing nor focus gates it.


The revision-zero `workspace-ensure` variant accepts the same public plan and
endpoint checks. It preserves a matching safe request inode, even after a
failed clone, so supervisor polling does not trigger retries. A missing status
returns the typed pending record bound to that entire plan; existing ready and
failed records cross only after full-plan validation. Explicit `workspace`
continues to replace the inode for operator-requested retries. No terminal or
host action is added. The shared publication helper compares at most the known
request length plus one byte, including plans longer than the clipboard/feed
configuration bound.

The revision-zero `workspace-terminal` operation accepts that same complete
plan, preserves its request inode, and requires the matching status to be
ready before it queues a terminal. Pending, failed, malformed, mismatched or
untrusted status never reaches the launcher. The private bridge then submits
only the typed task-terminal request to the paired authority and answers
`task terminal queued`; this acknowledges queue admission, not process exec,
Wayland mapping or readiness. It carries no executable, directory, command or
environment from the host and is absent from public Wayland and the control
socket. A lost reply can follow queue admission, so automatic provisioning
does not retry an unconfirmed launch. Clipboard sharing and focus do not gate
the operation.


The former `workspace-codex` and `workspace-claude` agent operations and
their authority requests `05` and `06` are retired: the codec refuses both
verbs and none is reassigned. The task terminal is the bridge's only
launch.

The empty revision-zero `poweroff` carrier operation cancels clipboard leases
and atomically replaces `vm-poweroff` with the fixed `TDVM-POWEROFF-1\n`
record. Its `poweroff queued` reply means only publication. A separate root
[guest power worker](../td-vm-guest/DESIGN.md#fixed-root-power-worker) validates
that request and asks td-svc for orderly poweroff. No public Wayland or control
operation reaches it; focus and clipboard sharing do not gate host lifecycle
authority. The compositor receives no root socket, executable selection or
arbitrary service operation. Repeating Stop replaces the inode for explicit
retry. Monitor exit and successful filesystem teardown are separate observations.

### Initial remote administrator key

H also selects the settings intake's initial remote-admin key enrollment
(tag 40). The prompt displays the full Ed25519 key and the grant to install
configured signed releases or build trusted main, and reboot without further
physical consent. It takes the
same presented, fresh Enter as other elevations; success displays REMOTE
ADMIN KEY ENROLLED. This does not replace an existing admin key.
`td-update/ADMIN.md` owns the remote workflow and its authorization policy.

The attention screen has no notebook selection and presents no notebook
step. A notebook's security-key approval and PIN are asked for in
td-pass's own window, which root prompts and answers (td-pass/DESIGN.md,
"Trusted td backend"); the compositor carries none of it. An operation
the attention screen selects takes the token slot from a notebook step
in progress, which then fails in its window. A notebook operation never
unlocks the login screen.

### Local admin update

H also selects tag 46, an admin update job the primary account requested
with `td-admin update` or `update-from-source`. The shared description
says whether it installs the latest signed release or builds trusted
main, that the version is chosen when the job runs, and whether it
restarts. It uses the ordinary fresh presented Enter approval; success
says UPDATE JOB SUBMITTED once the admin service started that job, which
runs on there. Another job already running is a failure.
`td-update/ADMIN.md`, "Local consent", owns the policy.

### Raw disk write

H also selects tag 48, an image over a removable disk that the primary
account asked for with `td-disks write` (td-disks/DESIGN.md, "Raw
writing"). It uses the ordinary fresh presented Enter approval. Success
says DISK WRITE APPROVED once the writer took the approval; the write runs
on without the attention screen, also while the session is locked, and
its command says how it ended.

### Update publisher recovery

H also selects tag 43, an explicit replacement of update publisher trust. The
shared description shows the complete public-root SHA-256 and warns that
future releases are trusted and saved update-version history is reset. It uses
the ordinary fresh presented Enter approval; success says UPDATE PUBLISHER
TRUST REPLACED. This does not install an image. I separately selects one exact
deployment for `td-update trust-image`; its installation approval changes no
publisher policy. `td-update/ADMIN.md` owns both recovery operations.

The shared td-authd channel module also contains the root workspace
intake's fixed `POLLRDHUP` lifetime check (`unsafe/td-authd.md`). The compositor
never calls it; its own authority-channel operations are unchanged.

## Remote desktop layout

The primary session's ordinary layout can follow the attached viewer's
buffer size (REMOTE-DESKTOP.md). A resize publishes toplevel configures.
Public rendering and input use that layout, and physical presentation
centers its pixels inside the unchanged scanout mode. Only ordinary frames
use this projection. Private lock and attention rendering use native scanout
geometry, as does admission of client surface buffers. Disconnect restores
the output layout before admitting another viewer.

## Remote application navigation

A free left press on the bar's launcher button or F8 opens the viewer's
application launcher. `REMOTE-DESKTOP.md` specifies its ordinary program
allowlist and workspace controls. Opening the card reserves its match list
before releasing desktop input. Its filter holds 64 ASCII bytes inline.
The card belongs to the remote input
seat and is drawn into remote frames. Physical scanout and secure attention
continue through the local presentation path.
