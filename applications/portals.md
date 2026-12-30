# The td-portal portals

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

All interfaces on `org.freedesktop.portal.Desktop`, object
`/org/freedesktop/portal/desktop`, with `RequestName(…, DO_NOT_QUEUE)`
and exit unless `PRIMARY_OWNER`. Every interface serves a `version`
property through `Properties.Get`, because toolkits read it before
calling — Properties is not an add-on.

## Settings

The dependency-free static `/bin/td-portal` advertises
`org.freedesktop.portal.Settings` version 1. It serves synchronous `ReadAll`
and the historic double-variant `Read`, plus `Properties.Get`/`GetAll`,
`Introspect`, and `Peer.Ping`; it does not advertise the version-2 `ReadOne`.
`ReadAll` accepts at most 32 exact or trailing-`.*` namespace filters and
returns `a{sa{sv}}` directly. No Request object, signal, mutable setting, host
desktop service, or environment lookup participates.
Properties calls name the concrete portal interface; the empty-interface
shortcut is refused because both Settings and Background publish a
`version` property and the answer would be ambiguous. `Peer.Ping` remains
path-independent as required by the standard interface.

The values come from the exact regular immutable
`/etc/td-portal-settings`. Its closed, 4-KiB-bounded LF keyfile has two
namespaces and eleven typed values: appearance color scheme, accent and
contrast, and the GNOME-compatible theme, icon, cursor, cursor-size, font,
document-font, monospace-font, and text-scaling-factor keys. Missing,
duplicate, unknown, mistyped, out-of-range, non-UTF-8, or CR-containing input
stops the service rather than inventing a desktop preference.

`text-scaling-factor` is not decoration. GDK's portal-mode Xft path derives
its DPI from that key alone: the Xft DPI value that path publishes is
`96 * text-scaling-factor * 1024` (Xft carries dots per inch in 1/1024
units, so 98304 at 1.0), the screen resolution it sets from that is
`96 * text-scaling-factor` (96 at 1.0), and when the portal never sends the
key the computed value is zero, the resolution is never set, and it stays
at GDK's default of -1 rather than 96 (`gdk/wayland/gdkscreen-wayland.c`,
`update_xft_settings`).
Firefox reads that raw resolution as its system-font scale factor, so an
application launched with `GTK_USE_PORTAL=1` against a portal without the key
sizes every chrome font at or below zero: no tab titles, no URL bar text,
while page content, which never consults it, renders normally. The default
is `1.0`, served as a plain D-Bus `d`, and the bounds are the GNOME schema's
own 0.5 to 3.0.

The service compiles td-busd's canonical bounded message, name, and wire
modules directly rather than growing a second D-Bus codec, and its
`bus_client` module for the bounded connect and the `AUTH EXTERNAL` line,
which td-open, td-secret and td-busd's own probe share. An application
that takes calls from this service alone, as td-web takes links and
td-pdf-view documents, runs
td-busd's `portal_intake` over the same modules: a name under its grant,
and each call admitted only from the present owner of
`org.freedesktop.portal.Desktop`; td-busd does not compile that file,
which spends a td-alloc allowance. A caller of `.OpenURI` runs td-busd's
`portal_open` over the same modules: td-open, a jailed application's
opener, for links and files, td-web, for a link to a terminal session, and
td-infra, an unconfined host operator program the login user runs, for the
Google sign-in page it hands to Firefox (td-infra/LOGIN.md); td-busd does
not compile it either, and
the portal counts td-infra, which has no application, as one caller
without one. One decoded frame
is capped at 256 KiB. A larger broker-valid frame retains at most its bounded
header, drains its body without allocating, and keeps the service available. A
reply-expected method call receives `LimitsExceeded`; a call carrying
`NO_REPLY_EXPECTED` and other message types receive no answer. A frame beyond
the broker's own bound, a truncated frame, or a corrupt broker stream
terminates the service and lets supervision restart it. Setup calls and the
connect attempt share finite 20-second bounds. The service's idle read is
deliberately unbounded because a daemon with no calls is healthy. Calls and
signals arriving during setup are retained in receive order and dispatched
before later service events: public-name acquisition can expose the service
before its setup reply arrives. This queue has a shared 32-frame ceiling,
each within the 256-KiB frame bound; exhaustion stops startup. Setup still
refuses oversized or descriptor-bearing frames. Malformed
calls below the portal cap receive bounded D-Bus errors where their decoded
shape permits it.

The system-image oracle does not trust startup or a selftest. A separate
uid-1000 client completes `Hello`, calls live `Properties.Get(version)` and
synchronous `Settings.ReadAll` through td-busd, and byte-compares both replies
to the compiled file. It then pre-subscribes to its exact caller-derived
Request path, calls the Background interface described below, checks that the
method reply carries that path, and byte-compares the directed `Response`.
Only then does it emit `TD-PORTAL-READY namespaces=2 settings=11 version=1`
and `TD-PORTAL-REQUEST-READY response=2`.

The same client proves five capability-bearing interfaces unavailable:
`ScreenCast`, `RemoteDesktop`, `Camera`, `Secret`, and `Print`. It first
byte-compares the live root introspection reply to the compiled document and
requires all five names to be absent. For each interface it then calls both
`Properties.Get(<interface>, "version")` and `GetAll(<interface>)`; each must
return `org.freedesktop.DBus.Error.UnknownInterface` with the exact single
string `that portal interface is not published`. Finally it calls a real
entry-member name on the interface and requires the dispatcher's exact
`org.freedesktop.DBus.Error.UnknownMethod` single-string refusal. The direct
call deliberately carries no interface-specific arguments: discovery and
live introspection prove that the interface is not published, while this
third check proves that its entry path refuses rather than fabricating a
successful result.

Every reply must come from the same unique portal sender as the preceding
exact Settings reply. A method return, extra error argument, different error
name or text, wrong sender, malformed body, missing reply, or transport
failure stops the probe. Only after these checks and the Background Request
exchange all succeed does it emit the three readiness lines, including
`TD-PORTAL-UNAVAILABLE-READY interfaces=5 error=UnknownInterface`.

The host requires all three markers as exact td-svc-prefixed
`portal-evidence:` lines on every validated boot. The evidence unit is not a
dependency of `bootsuccess`, so absence makes application evidence red
without granting mutable user service state authority over deployment
acknowledgement.

## Request and Session

A portal method returns a handle and the answer arrives as
`Request.Response(u response, a{sv} results)` on that object. The path is
**caller-derived** so a client can subscribe before calling: sender
`:1.42` plus `handle_token="t7"` gives
`/org/freedesktop/portal/desktop/request/1_42/t7`. The request is
exported *before* the method reply, closing the subscription race. `Close` is
owner-only and completes a Request without a `Response`. Responses are 0
success, 1 cancelled, and 2 other.

One service-wide table admits at most 64 combined handles and at most 16
per caller; tokens are 1–64 ASCII alphanumeric/underscore bytes,
td-busd's exact `:1.N` sender shape maps injectively, active paths cannot
collide, and a filtered `NameOwnerChanged` removes every object owned by
a departing caller when that best-effort broker signal is delivered.
Missing and foreign handles are indistinguishable to `Close`, property
and introspection calls; standard `Peer.Ping` is path-independent and
reveals neither. The `org.freedesktop.portal.Background` version 1 is
its first honest consumer: because td has no persistent
background-service design, `RequestBackground` exports the caller's
Request, replies with that handle, then directs response 2 with exact
false `background` and `autostart` results and retires the object.
`SetStatus` is a version-2 method and is not advertised.

Sessions use `…/session/1_42/<token>` with owner-only `Close` and
portal-directed `Closed`. A caller's own `Close` receives only its method
reply; the portal emits `Closed` when it ends a session. The same bounded
table, dispatch, version property, introspection, departure cleanup and
unit/selftest coverage exist, but no public portal creates a Session yet.
It is therefore staged machinery rather than a claimed live interface. The
next Session-producing interface must add a live export-before-reply,
portal-close, client-close and disconnect oracle before claiming it works.
Because td-busd may drop an ownership signal to a stalled peer, that landing
must also add a reliable owner-liveness reconciliation path; delivered
`NameOwnerChanged` is sufficient for today's same-dispatch Background denial,
not for a persistent Session lifecycle.

## Order

| interface | needs | decision |
|---|---|---|
| `.Settings` | nothing | the version-1 synchronous service above: `org.freedesktop.appearance` `color-scheme`/`accent-color`/`contrast` plus the `org.gnome.desktop.interface` font/theme/cursor keys and the `text-scaling-factor` GDK needs to compute a DPI at all, from one immutable td session config file — never inferred from absent GNOME services. Removes GTK's startup portal probe as an unknown. |
| `.Background` | nothing | **an explicit denial**: version 1 `RequestBackground` exercises the real bounded Request lifecycle and returns response 2 with false `background`/`autostart`. Persistent background execution and version-2 `SetStatus` remain unsupported. |
| `.Account` | a consent dialog | uid 1000's passwd entry, empty image URI. |
| `.FileChooser` | a surface | **`OpenFile` v3 for the authenticated Firefox Downloads grant, and for td-web as read-only descriptors from the person's home view** ("Caller authentication") with modal keyboard-driven open-file, multiple-file, and directory modes. Standard `SaveFile` and `SaveFiles` are advertised but explicitly `NotSupported`; `choices`, selecting a non-all-files filter, and selection outside an existing grant are likewise refused. A bounded accept label and Firefox's selected all-files filter are rendered; `current_folder` remains a bounded hint rather than an access control. |
| `.OpenURI` | nothing | **Version 1 `OpenURI` for `http`/`https`, and for `td-mux`.** The handler of an `http` or `https` link is the image's browser, found rather than started: the portal exports the caller's Request, replies with it, lists the bus names under Firefox's `applications/packages.md#what-a-package-is` `org.mozilla.firefox.*` grant, resolves the owners of the first eight in sorted order and calls the first owner the broker's credentials place at Firefox's assigned UID with `td.AppId="firefox"`, through its remote-control `OpenURL(ay)` on `/org/mozilla/firefox/Remote` with Firefox's own command-line layout. A same-uid process holding such a name is passed over and never called. **A caller may name td-web instead**, link by link, with the td option `td.handler` (`s`, once: `firefox`, the default, or `web`, and for a file `pdf`; anything else is InvalidArgs, and another portal ignores the unknown key): the same exchange then lists the names under the `web` package's `org.td.web.*` grant, requires `td.AppId="web"` at td-web's assigned UID, and calls `OpenURL(s)` on `/org/td/web` with the link, which td-web takes only from this portal (td-web/DESIGN.md §7). There is no fallback: a link for td-web that finds none fails, rather than opening in a browser the caller did not ask for. The oracle's boot drives it: `web-link-evidence` runs news's td-open as the login user with `--with web` on a loopback link td-fetchd refuses, then requires td-web's window to be titled by that link and this log to record `handler=web response=0 outcome=opened`, printing `TD-WEB-LINK-OPENED`, which the system boot requires. Response 0 means the handler accepted the link; no browser, only unauthenticated holders, a refusal (including the broker's own error for a browser that left mid-call) or the 20-second deadline, enforced on the 10-second owner audit, is response 2. Only the authenticated `web` caller, for an `http` or `https` request to Firefox, gets the optional `td.failure` string on response 2 for `no-browser` or `timed-out`. A program of the person's own outside every jail, which can list the bus's names itself, gets it for `no-browser` alone, whichever browser its `http` or `https` link was for, so that it can wait for one it has just started. Other failures keep empty results. A caller's `Close` or departure ends its request at once, before any later stage is sent. A browser call that expired, or whose caller closed or left, stays counted until Firefox answers or leaves, because the broker holds it in its pending-reply table, and at eight such calls, Firefox's, td-web's and td-pdf-view's together, a request fails as `browser-unresponsive` rather than exhaust that table. **A `td-mux://HOST/SESSION` link asks the person** (td-compositor/DESIGN.md, "Opening a session from a link"): one in the grammar of `td-mux-core/src/link.rs`, which the portal compiles by path, goes to the compositor's card over the same kind of private connection as a file's below (`open_session`), and any other text under that scheme is InvalidArgs. No browser is looked for, `td.handler` changes nothing, and the portal starts nothing: a yes has the compositor ask root for the terminal. Response 0 means the person agreed and that was asked for, 1 that they cancelled or left the card up, 2 that no card was shown; the caller is never told whether the machine is one the person has or whether the connection came about. The oracle's boot drives it: `session-link-evidence` runs td-open on such a link as the login user, the host answers the card with `1`, and it requires `td-mux connect` running with that link in one terminal more and this log to record `app=- scheme=td-mux handler=- response=0 outcome=opened`, printing `TD-SESSION-OPENED`. **Firefox does not open these links**: it finds no handler for the scheme, so a click does nothing and the portal is not asked. td-web and td-open open them. The card shares the one place and the outcomes of a file's, and the caller's 10-second wait after a cancel, which is kept apart for links and files. The `activation_token` option is accepted and not yet forwarded, so on Wayland Firefox may open the tab without raising its window. Starting a stopped browser is never the portal's: a link for a Firefox that is closed, or not yet opened since boot because it starts on demand, fails the request rather than widening the uid-991 portal into an application launcher, and the calling application sees response 2. **A file asks the person instead** (td-pdf/DESIGN.md §8.5, "Open with"): when no authenticated holder is found, the portal asks the compositor for its open-with card over a private connection of its own (`td_portal_manager_v1.choose_handler`, below), naming Firefox, the caller's application and the captured file name; the person's pick, made on the compositor's own card, is what has td-svc start Firefox, and the portal only waits, up to 30 seconds, for its name to appear, looking again on each name-owner change and owner audit. One card is asked for at a time, and a cancel answers response 1; a refusal, a failed request or a handler that never appears answers 2, logged `outcome=cancelled`, `not-chosen`, `chooser-busy`, `chooser-unavailable`, `chooser-failed` or `timed-out`. A card left up is closed by the compositor as cancelled, response 1. A caller whose last card closed without a pick, cancelled, withdrawn or expired, waits 10 seconds before another, remembered for eight callers at once, and a file for a handler a card's pick is still starting joins that wait, with that pick's deadline, without a card of its own; no card is asked for while a handler it offers has no handoff view. Closing or abandoning the request shuts its card's connection, which withdraws the card. **A PDF is always the person's to place** (td-pdf/DESIGN.md §8.5): a file whose captured name ends `.pdf` and whose first 1024 bytes, read once at the request, hold `%PDF-` (td-ui's `viewer::is_pdf`), or whose caller named `td.handler=pdf` with the signature there, goes to the card at once, whatever runs, offering td-pdf-view and Firefox (`pdf firefox`), each only while its own handoff view is there: td-pdf-view's is `/var/td-portal-files/1000/Opened-pdf`, without Firefox's the card offers `pdf` alone, and without td-pdf-view's a PDF goes to Firefox as any file does. Since every such PDF needs the card, one is refused `chooser-busy` while another card is up or within its caller's cooldown, and `not-chosen` in the compositor's two-second gap after a pick, so of two PDFs opened at once one opens; `td.handler=pdf` without the signature is NotSupported. The copy goes into the picked handler's view and must still begin with the bytes read at the request, so a file changed while the person chose fails with `not-copied`; td-pdf-view is handed it as `Open(ss)` at `/org/td/pdf` on `org.td.pdf`, the copy's subdirectory and name, after the broker places the holder of a name under `org.td.pdf.*` in the `pdf` application. A file for a handler that replaces what it shows is never joined to another's pick. Once the caller is known, its requests are bounded at four per application, every caller without one counted as one, as well as per connection (`too-many-requests`). Each outcome is logged as `TD-PORTAL-OPEN-URI app=<caller|-> scheme=<http|https|file|td-mux> handler=<firefox|web|pdf|-> response=<n> outcome=<word>`, never the link. Requests are bounded at 16, 4 per caller, and leave with their caller. **The fd-taking `OpenFile` is a copy**: the caller passes one descriptor; the portal requires a readable regular file of at most 4 GiB (the disk a second copy takes) before anything else, captures its name once, and, only once the browser is found (or picked and found) and authenticated, copies it from its first byte into a fresh mode-0700 subdirectory of its writable view of Firefox's private `Opened` directory (td-authd/DESIGN.md, "Portal handoff"), under the descriptor's own last path element reduced to `[A-Za-z0-9._+-]`, and hands Firefox `file:///home/td/Opened/DIR/NAME` through the same authenticated exchange, logged with `scheme=file`. Every create is exclusive and resolved from a held directory descriptor without following links, because Firefox owns that directory on disk. The portal's bus reader adopts received descriptors at receipt to give this one an owner (`unsafe/td-portal.md`). Each handler's view keeps its newest 16 copies and at most 1 GiB of them but for the newest, so at rest it holds at most 5 GiB, and each is emptied when the portal starts, each removal bounded at 4096 entries four levels deep. `writable=true` is refused with NotSupported, since the handler gets a read-only copy, and so is `td.handler=web`: td-web opens no file; `td.handler=pdf` is refused for a link. The Request handle is reserved before any byte is copied, so a refused token costs no copy; a non-regular or oversized file then retires it and refuses with NotSupported, logged as `scheme=file handler=- response=- outcome=not-copied`; an unavailable view, or a file no longer regular or within the limit at the copy, fails the request with response 2 and the same outcome. A file of at most 64 MiB is copied on the portal's loop, which reads no more of one that grows, and its first 1024 bytes are read there when its request comes, before the caller is known; a slow filesystem would stall both, and no jail mounts one today. A larger file is copied by the one worker, within 10 minutes; others wait their turn in the request table, for 10 minutes at most and with their descriptor held by it, so the request bounds count them and a request that ends takes its place and descriptor with it, or stops its copy. **`file` URIs passed to `OpenURI` remain REFUSED, not merely restricted to "a path visible to the caller"** — which does not follow: the handler runs in a *different* sandbox, so a path the caller can see is one the handler generally cannot, and launching it would open a file that is not there. Honouring `file:` needs the path to reach the handler's namespace, which is a Documents-portal job (deferred, no FUSE) or an explicit grant to the handler at launch. Refusing is the honest answer until one of those exists; "opened" and then blank is worse. |
| `.Inhibit` | compositor idle state | **idle flag only.** Suspend/logout/user-switch are refused, because td has no session manager and returning success without an observable inhibitor violates the readback principle. **The mechanism is the private `create_idle_inhibitor` and NOT public `zwp_idle_inhibit_v1`** — the two cannot both hold: advertising the public global to every sandbox lets an app inhibit idle *directly*, with no portal record of who did it and no way for the user to see or revoke it, which is exactly the attribution the private call exists to provide. `applications/wayland-gap.md`'s `zwp_idle_inhibit_v1` row is therefore **not** required for `.Inhibit` to be honest; if it is ever implemented it is for unconfined clients, and it must not be advertised on a jailed connection. |
| `.Notification` | private protocol | bounded toasts with title/body/priority/actions and a bounded icon; markup, sound and arbitrary icon paths refused. |
| `.Screenshot` | private protocol | full output and, with `interactive=true`, a compositor-selected window — **not** a window named by a bearer `parent_token`, see below. PNG encoded std-only, CRC-32 and Adler-32, with td-inflate's DEFLATE encoder (dynamic or fixed Huffman blocks, no roster change). Not *stored* blocks: 1920×1080 stored is ~8.3 MiB per screenshot, and the portal returns a file the user keeps. |
| `.Background` | — | `RequestBackground` returns denied; persistent background execution needs a td-svc user-service design. |
| `.Documents` | FUSE | **absent** (`applications/kernel-prerequisite.md`: no `CONFIG_FUSE_FS`). See below. |
| `.Print`, `.Camera`, `.ScreenCast`, `.RemoteDesktop` | spooler / PipeWire | **not exported.** A fake PipeWire descriptor would make successful setup indistinguishable from a broken stream. |
| `.Secret` | a keyring | Upstream keyring-key protocol remains unexported. td-owned terminal applications use `td.Secret1` credential delivery (`applications/updates.md#the-credential-manager`); unenrolled stores retain the file-master offline gap but cannot serve applications. Enrolled stores require a secure-attention FIDO2 assertion before session release. |

**The Documents consequence, stated honestly rather than buried.**
Without it, a file chooser can only grant what the sandbox can already
see — the app's own home and its declared `--filesystem` grants.
Selecting anything else returns response 2 with a named diagnostic.
Firefox with its seeded Downloads grant downloads and uploads
fine; darktable needs an explicit `xdg-pictures` grant; several GNOME
workflows will look like they work until the user picks a file outside a
granted root. Landing it later needs `/dev/fuse`, the FUSE wire protocol,
host-to-app mount propagation, persistent document ids and revocation —
a separate normative design.

**Two things about that deferral, since it is easy to state wrongly.**
First, "no FUSE" is the reason it is absent *today*
and not the reason it is hard: serving `/dev/fuse` is ordinary read and
write, no new syscall, so the kernel pin is a prerequisite rather than
the obstacle. What makes it a separate design is its *size* — 15–25 kloc
of protocol plus a document-grant model. Second, propagating a mount into
a running sandbox's namespace is not something an unprivileged process
can do for itself, so a **narrow root mount broker** is exactly what it
would need. What is refused is a *general* privileged helper and any
setuid `fusermount` substitute; what may be designed, on its own merits
and with its own review, is a broker whose entire vocabulary is "mount
this already-open `/dev/fuse` connection at this path in this registered
instance". Whether even that is worth it is the open question.

**ScreenCast's cost, for the record**: a minimal PipeWire-compatible
server — object registry, SPA pod codec, buffer negotiation, shm
transport, timing, nodes, portal sessions — is plausibly 30,000–60,000
lines. Firefox screen-sharing does not work on td, and that is a
deliberate refusal rather than a gap to be filled opportunistically.

## Who draws the dialog

**`td-portal` draws it as an ordinary Wayland client**: a keyboard-first
list navigator, td-ui's shared directory finder (td-ui/DESIGN.md, "Shared
directory finder", which carries the launcher's filter model) over the
portal's own directory model, the multicall's PSF2 font, and the software
renderer, titled `<authenticated app> — <caller title>`
(or `<authenticated app> — Open file` for the standard empty title). Keeping
the authenticated identity first prevents a long caller-controlled title from
clipping it out of the ordinary viewport. Once that
toplevel is admitted through the private portal manager, the compositor
presents it in the centred modal dialog layer described below rather than as
an ordinary tile. The portal still owns every dialog pixel.

Not a compositor overlay — a file browser inside the compositor process
couples session survival to directory-listing code, which DESIGN.md's
whole trust-boundary argument runs the other way. Not a `td-term` picker
— summoning a terminal and a shell per portal request would make GUI
authorization depend on a shell. Being "just a client" is also what makes
it testable with the existing socket-pair harness.

`td-portal` owns one bounded directory navigator for open-file and
open-directory modes: a folder of up to 262,144 entries and 32 MiB of row text
(about 70 MiB of the portal's memory at that bound, freed with the dialog)
read and sorted whole and shown a page at a time, a 64-byte ASCII
query, 32 multiple selections, 64 directory descriptors, 4 KiB paths, and
512 KiB of aggregate result URIs. A larger folder leaves out the end of the
order and says so with the count listed. It pins the root and every entered directory
with no-follow descriptors, preserves
and visibly counts cross-directory selections, escapes raw filename bytes,
gives rows distinct ordinals, and excludes symlink entries. It refuses
`/` as either grant root: choosing through the complete host or guest namespace
is not a supported FileChooser authority. The navigator is td-ui's shared
finder over a listing the model builds per directory (each row's display name,
a folder's with its slash, the ordinal as its meta, a file disabled where a
directory is asked for, and the multiple-file mode's selections as the
finder's marks), so the filter, the shown rows, the selection and the scroll
window are the widget's: the moves clamp at the ends, Backspace on an empty
filter ascends as Parent does, a name filters on as much of its escaped
display as a row holds (1020 bytes, then an ellipsis), and a descent the
model refuses (a child changed since it was listed) fails the request, the
widget untouched. The physical key bindings, the
multiple-file toggle and its accept, and every result stay the portal's. It
renders the compositor-configured viewport into one XRGB
`wl_shm` buffer at a time, bounded to 128 MiB so that any screen's modal
viewport fits, with the cached pinned PSF2 face. A
nonempty viewport smaller than the finder's minimum (176 by 168) is rendered
on a surface padded to it and clipped back, so the request keeps a one-row
list instead of failing.

The public surface is FileChooser version 3. Its introspection carries the
standard `OpenFile`, `SaveFile`, and `SaveFiles` method shapes; the two save
methods return typed `NotSupported` because no save model exists. `OpenFile`
parses the standard `ssa{sv}` request, exports the caller-derived Request
before replying, and directs response 0 with `uris`, response 1 on
cancellation, or response 2 on a worker or presentation failure. `multiple`
and `directory` select the three implemented model modes;
multiple-directory selection is refused. Requests must be modal.
`handle_token`, `accept_label`, filters, `current_filter`, and
`current_folder` are structurally and numerically bounded. The caller title is
at most 256 bytes; the internal authenticated title is at most 320 bytes and
puts the authenticated application id first, with `Open file` substituted
only for an empty caller title. The bounded caller `accept_label` is rendered
in a quoted `APP ACTION` field after the fixed td-owned control legend, so it
cannot relabel the actual cancel or navigation actions. The exact Firefox
compatibility subset validates at most 32 filters, 32 rules per filter, and
the existing bounded label and pattern fields. It admits Firefox's native
Open File list only when `current_filter` exactly selects a member carrying
one `*` or `*.*` glob. That selected all-files filter is shown in a quoted
`APP FILTER` field after fixed status and returned with a successful response.
Other list members are validated compatibility metadata: the v1 chooser
neither offers them nor lets them constrain selection. A missing or mismatched
current filter for a multi-filter list, or a selected richer glob or MIME
filter, remains explicitly `NotSupported` rather than being silently
substituted.
`current_folder` is the one bounded ignored hint; it never changes access
authority. Unknown options are ignored for version compatibility. `choices`
is explicitly `NotSupported`.

One service admits at most 16 pending broker identity replies in total across
new calls and active-owner audits, four per caller across the same shared
ledger. New OpenFile calls may occupy only 15 globally and three per caller;
the remaining global and per-owner lane is permanently reserved for the live
dialog's audit, even before a dialog exists. One active or
cancelled-but-unwinding dialog worker and 32 queued bus, audit, or dialog events
complete the service bounds; the bounded reader queue backpressures td-busd
instead of accumulating frames while a worker reports. A ten-second cadence
queues active caller revalidation through `GetConnectionCredentials`, so
sustained new-call saturation cannot starve it and a best-effort
`NameOwnerChanged` loss cannot preserve a connected dialog indefinitely. The
answer must name the application the dialog was admitted for. A
failed audit, a delivered owner departure, or an owner-authorized Request
`Close` shuts down a connected worker and suppresses its late completion.
Cancellation before connection keeps the worker in the admitted slot until it
reports and emits a specific service diagnostic while that sole slot remains
occupied. A blocking local AF_UNIX connect therefore cannot be turned into
detached-thread growth. Worker failures before presentation retain their exact
diagnostic rather than being overwritten by the generic missing-frame error.
No response 0 or 1 is emitted unless the compositor has acknowledged the
portal manager's initial standalone/parented state, delivered keyboard focus,
sized the dialog, and released the buffer drawn at that size and retired its
frame callback. The connect retry schedule shares one 20-second deadline; the
registry, configure, first-buffer transfer and first-presentation work after
connection is bounded by a second 20-second deadline, so a peer that admits
the connection but never makes the dialog interactive cannot hang the worker.
An initial `0x0` xdg-toplevel configure selects the client's bounded 640x432
default; later nonzero compositor sizes replace it exactly. The compositor
sizes the dialog only once its first frame maps, usually before that frame's
callback but not by any guarantee, so the presentation report waits until
the compositor has sized the dialog and no acknowledged configure is left
undrawn: it names the frame at the configured size, never the default one
it replaces. Rust's blocking AF_UNIX
connect cannot itself be interrupted. A dedicated connector worker is waited
through the connect deadline, and its one service-wide lane stays occupied
until the underlying connect returns; later requests cannot accumulate
connector threads while it is stalled. The shared client owns the
connection; the portal keeps it alive by pulsing one outstanding
`wl_display.sync` at a time, about every ten seconds. The compositor's
finite private-peer timeout therefore does not bound user think-time, and the
worker does not rely on that timeout for its own liveness: a pulse resets the
compositor's receive timer, so a peer that answers nothing yet holds the
socket would not be caught by it; instead, if a pulse goes a full interval
unanswered the dialog fails closed itself. Dismissal starts a new 20-second
deadline for the manager acknowledgement.

The dialog runs as an `App` over the shared `td_ui::client`, which binds the
compositor, shm, xdg-shell and seat globals, creates the one xdg-toplevel, and
owns the frame and keymap descriptor passing (its SCM_RIGHTS use is recorded
under td-ui in `UNSAFE.md`). The portal asserts the private registry advertises
exactly the eleven globals as a set at fixed versions — a twelfth, a missing,
or a version-shifted one is refused — then binds only `td_portal_manager_v1`
and associates the toplevel through it. It maps every chooser action and filter
character from the raw evdev keycode, never from the compositor's keymap
symbols, so no keymap the compositor installs can REDIRECT an action onto an
unexpected physical key; a keymap that will not compile is still fatal, and a
matching keyboard enter is required before each pressed key. `Escape`, all four
arrows, Backspace, letters, Space, Enter, keypad Enter, and Control+either
Enter form the closed interaction vocabulary. The portal does not
byte-compare the compositor's keymap against td's pinned one, because the
shared client compiles and discards the keymap and raw-keycode mapping
already denies redirection. The residual is narrower but
real: because the shared client delivers only a key that translates to a
symbol, a substituted keymap can SUPPRESS a physical key (map it to NoSymbol)
or relabel which key is Control — so it can deny Escape, deny Return, or, by
suppressing a navigation key, leave the selection on an item the user did not
mean to land on, which a later Accept then takes. These are availability and
integrity effects within the compositor's already-trusted input role
(Principle 7): a compositor can forge arbitrary key and modifier events
regardless of any keymap, so a byte pin would not guard against a hostile
compositor. Peer authenticity rests on the private socket the compositor alone
serves (`require_portal_peer` gates it by uid); the exact-registry check is a
protocol-compatibility assertion that refuses a foreign or misconfigured
surface, not an authentication. The private descriptor discipline that remains
in td-portal is the secret store's.

Host tests retain the pure model coverage and add an actual Unix-socket peer
that advertises the exact shared registry, sends the real keymap and keyboard
enter, exercises the initial client-sized and later compositor-sized
configure sequence, reads and hashes both shared-memory frames, injects a
`wl_keyboard` Enter event, and observes dismissal plus the exact guest URI.
Separate dispatch tests pin the asynchronous broker identity query and denial
before any grant for a missing, foreign, wrong-uid, or malformed identity, plus
the directed response body. Recipe source contracts cross-check the portal's
host/guest Downloads pair with the image source and Firefox guest preference.
The target recipe stages all of those production modules and still runs
`td-portal selftest`.
The system-image oracle focuses Firefox with physical pointer input, sends
its native `Control+O` Open File command, requires the broker-authenticated
request's first modal frame, captures and validates its centred pixels through
the td-vmm screen socket, selects the already authenticated download, and makes Firefox validate
the resulting exact `file:` document. No person inspects the screen.

## Caller authentication

The portal asks the broker who the caller is and **believes the answer** — it
performs no `/proc` check of its own. It does not re-verify
`/proc/<outer-pid>/root/.flatpak-info` beside the broker's reply, because
`applications/bus.md` abandons that file as an identity oracle for a
specific reason: a nested Firefox child can change its mount namespace
and so change what the path resolves to, which would make the portal
deny the exact application this project exists to run. Even when the
standard `ProcessID` credential is present, the portal deliberately does
not repeat the broker's lineage walk through it. **The file is what an
application reads to learn its OWN id**, which is why mount step 13
generates it and why host tooling expects it there; it is not evidence
about anybody else.

The broker's `GetConnectionCredentials` reply always carries the uid and adds
`td.AppId` only when its accepted-connection lineage resolves to a registered
jail instance. It does not yet distinguish a positively unconfined peer from
an identity that could not be resolved. A grant-bearing interface therefore
cannot treat absence as authority.

The FileChooser rule is deliberately narrower than a general portal
identity design: it requires the assigned Firefox external UID and exact
`td.AppId="firefox"`, checked against the immutable application table.
Missing, duplicate, mistyped, or any other app identity is `NotAllowed` before
a Request is exported or the `/var/td-portal-files/1000/Downloads` root is
opened. The host and guest roots are compiled as that one application's
authenticated grant pair. This fails closed for the unresolved/unconfined
ambiguity and prevents another jailed app from receiving Firefox's paths.
The pair stays compiled, but the host root exists only while the workload
grant table holds Firefox's `Downloads` row: boot and each Firefox launch
release the portal's view when the row is revoked or its source is gone
(td-authd/DESIGN.md, "Portal file preparation"), and FileChooser then
answers that its Downloads grant is unavailable rather than serving a
directory Firefox no longer reaches.

**td-web is the second caller, and takes descriptors, never paths.** It
is admitted only at td-web's assigned external UID with exact
`td.AppId="web"`, checked against the same table, and only when its
request sets td's option `td.descriptors` (`b`, true, once); Firefox
setting it, td-web leaving it out, and `td.descriptors` beside
`directory` are refused before a Request is exported. td-web chooses in
`/var/td-portal-files/1000/home`, the person's home as td-authd shows it
to the portal: read-only, nosuid, nodev, noexec, none of the human's
own mounts below the home shown, each top-level dot-directory covered
by an empty directory (td-authd/DESIGN.md, "Portal file preparation").
If preparing that view fails, the request is refused. Its availability
is independent of Firefox's Downloads grant. The dialog is the same
one, multiple files included, but it
lists no dot-name at any depth, so a dot-file or anything in a
dot-directory cannot be picked. On accept, before anything is sent, the
portal opens every chosen file read-only by the path the dialog
accepted: each path element from the held directory before it, no link
followed, no element empty or a dot-name, the last a regular file of any
size, opened nonblocking (the view is nodev, so no device opens
through it, and a FIFO cannot stall the open); one that fails refuses
the whole choice with response 2 and no descriptor. A file the person's
own processes swap at that path between the pick and the open is the
one sent; it is still a regular, non-dot file of the view. Then each
file goes to td-web as its own directed signal on the Request's path,
interface `td.portal.Chosen`, member `File`, body `(u index, s name, h
file)` carrying that one descriptor (the shared descriptor module sends
one a message, `unsafe/td-portal.md`), in the order chosen, and the
`Response` follows with response 0 and `td.files` (`u`), their count,
and no URI. So what td-web may receive is exactly that: read-only open
descriptors of the regular files the person picked in the trusted
dialog, each with its last path element as a name, and how many; no
path, no directory, no write access and nothing the person did not pick.
The broker carries a descriptor only to a connection that negotiated
`NEGOTIATE_UNIX_FD` (`applications/bus.md`), and drops a descriptor
signal to one that did not, so such a caller's `Response` counts files
it never got and it fails closed; the portal cannot see a caller's
negotiation to refuse it sooner. td-web's default sandbox policy already
lets it call the portal and receive its directed signals, so its bus
policy gains nothing. td-web asks with no filter and a title of its
own naming the page's host alone (td-web/DESIGN.md, "Form controls"),
or, for a bookmarks file to import, td-web's own fixed words (td-web's
bookmarks, td-web/DESIGN.md §6, "Bookmarks"), one file,
so no other word a page chose reaches the dialog: that guards against
pages, not against a td-web no longer running td's code, whose words
the dialog shows in its quoted caller fields, as it shows any
caller's. A cancel answers 1. A failure is logged as one fixed line
naming the Request's path: no file's name or path is logged, the
dialog's errors (which can name entries) included.

The human can read the original Downloads directory but cannot enter the
portal's private compositor protocol or credential-store runtime. Human-UID
application registration is refused. Absence of broker
lineage evidence never increases FileChooser authority.

## The private portal ↔ compositor protocol

It is not a public Wayland global. That is not because there is **no
per-client credential** to key a privileged global on: a Wayland server
accepts each client on its own `AF_UNIX` socket, so it can read
`SO_PEERCRED` per connection exactly as `td-busd` does, and it may
advertise a different registry to each one — per-connection globals are
ordinary Wayland practice, not a stretch.
The peers also differ by their external UID
(`applications/privilege-separation.md`).

So the reason is a **policy choice, and a better one**, rather than a protocol
necessity. Keying on `SO_PEERCRED` would mean the privileged global exists on
the same socket every sandboxed app is already connected to, one predicate
away from being served to the wrong peer; a bug in that predicate is a
screen-capture global handed to Firefox. Keying on **path visibility** means
the compositor listens on a second socket,
`/run/td-compositor/1000/td-portal-wayland-0`, that no jail ever mounts — so
the privileged interface is not reachable to be mis-served. That is td-seatd's
argument in the same words: the boundary is what a process can *name*, and an
absent socket fails safe in a way a conditional does not. Both mechanisms are
used together — the private socket also checks exact uid-991
`SO_PEERCRED` — but the socket is the boundary and the credential is the belt.

`td-compositor` resolves the public, private, and application-evidence
endpoints once, refuses aliases, binds both Wayland listeners before its
ordinary readiness marker, and admits public clients while descriptors are
free for them, at most 254 (td-compositor/DESIGN.md, "Descriptors"), beside
two independently counted private clients, without letting public load starve
the portal. The private endpoint is
bound before the public readiness endpoint, so a successful ordinary
readiness connection implies both names exist. Its accept loop reads one
exact 12-byte `SO_PEERCRED` result before consuming a private slot and
accepts only portal uid 991. The accepted socket receives finite
30-second read and write inactivity timeouts, so two idle or
backpressured peers release both reserved slots. The private peer check
survives a filesystem escape that retains the human UID. Only the
dedicated portal identity can drive this protocol. An active process
under that trusted service identity can still occupy both slots; the
quotas and timeouts provide bounded resource use, not protection from
the service.

The private listener advertises the same globals as
`/run/td-compositor/1000/wayland-0` — the ten, and `zwp_linux_dmabuf_v1`
while the compositor names a render node — followed by private-only
`td_portal_manager_v1` v3. Its current request surface is deliberately small:
`get_dialog(wl_surface, parent_handle, flags)` accepts only an existing
xdg-toplevel, a handle of at most 128 bytes, and zero flags; it returns a
`dialog_state` of `parented` for a live mapped xdg-foreign handle or
`standalone` for an empty, unknown, or unmapped one. Parent cycles are typed
errors. `dismiss_dialog(wl_surface)` removes only a relationship still sourced
from this manager and returns `dismissed`, so a later local or ordinary
xdg-foreign replacement survives. Export destruction, including
exporting-client departure, revokes relationships created through that exact
handle and asynchronously reports `standalone` to the exact live manager
generation. Per-dialog revisions suppress a queued revocation after a newer
association or dismissal, object-id reuse cannot
receive an old event, and manager destruction removes its relationships.
Bookkeeping retains at most one revision per client-owned surface object and
retires it with that object, beneath the client's 16,384-object ceiling. The
bounded per-client delivery path performs no socket I/O under the shared
runtime lock. If unmapping discards a portal relationship rather than
reparenting it to a mapped ancestor, the same exact revision receives a
`standalone` notice. `choose_handler` asks for the compositor's open-with card
(td-compositor/DESIGN.md, "Open with"; td-pdf/DESIGN.md §8.5): the person
picks on it and the compositor starts the pick; `OpenFile` asks for it when no
browser is running (the `.OpenURI` row). `open_session` asks on the same card
whether to open the session of a `td-mux://` link (td-compositor/DESIGN.md,
"Opening a session from a link").

Association also admits the toplevel to the portal dialog layer, including for
a standalone handle. A mapped dialog leaves the tiling tree while retaining
its parent's workspace, or its prior workspace when standalone. The home
transfer reads the parent's retained workspace even when that parent is
itself floating; it never transiently inserts the dialog into tiling, so an
unrelated fullscreen leaf, focus, and lone-window presentation remain intact.
The workspace strip still counts a home whose only mapped window is a floating
dialog and never offers that home as its empty drag destination. An ordinary
toplevel parented to a floating dialog inherits the same retained home rather
than falling back to the active workspace.
The newest mapped dialog on the active workspace is centred below the bar in
a fixed three-quarter-width by three-quarter-usable-height frame, has no
tiling buttons, and is the only activated dialog; older mapped dialogs remain
configured but hidden and are revealed newest-first as the layer unwinds. The
dialog is painted above application toplevels and their popups, while its own
popup tree remains above it. It owns keyboard focus and pointer input within
that tree; input outside is withdrawn. An application implicit grab that
predates the dialog receives its already-owed motion and releases, but no new
press or wheel gesture. Dismissal, manager destruction, surface destruction,
or client departure removes that manager's modal ownership and returns a live
toplevel to the tiling tree. A later local or ordinary xdg-foreign parent still
survives that cleanup. The compositor mechanics are pinned by host scene and
runtime regressions. The normal portal daemon turns an authenticated
FileChooser `OpenFile` Request into this association, renders its own bounded
pixels through `wl_shm`, accepts the exact shared keyboard profile, and waits
for the manager's dismissal acknowledgement before completing the Request.
Screenshots, notifications, and inhibitors remain outside this manager
version.

The normal portal's separate dialog client retains
one private connection per active FileChooser and uses only the confined
descriptor transport in `unsafe/td-portal.md` for keymap and
shared-memory messages.

A filesystem escape does not authorize this private protocol: UID 1000 is
refused before a slot or dialog is created. The portal is a separate trusted
service at UID 991. Its compromise can still create modal UI and read the
credential store, while root and the compositor remain outside this boundary.
The separate application UIDs prevent human-account access to private
application state and human-UID broker registration impersonation. This
private dialog protocol is not
the secure-attention screen and grants no token consent or elevation.

```
td_portal_manager_v1
  # v3 currently served
  get_dialog(wl_surface, parent_token, flags)   associate or standalone
  dismiss_dialog(wl_surface)
  choose_handler(choice, names, caller, file)   the open-with card
  open_session(choice, link, caller)            the card for a session
    # on either's choice: chosen(name) | cancelled | refused; destroy withdraws

  # future requests, not in v3's current wire surface
  capture_output(request, output, flags)        bounded screenshot bytes
  capture_toplevel(request, app_id, parent_token)
  create_idle_inhibitor(id, app_id, reason)
  create_notification(id, app_id, title, body, actions)
  close_notification(id)
  get_parent(token)                             resolve an xdg-foreign handle
```

The future capture frame crosses as a descriptor into a plain unlinked temp
file the portal creates under `/run/td-portal/1000` — no memfd syscall, no new
surface.

**Two requirements on that, both about the gap between "the bytes
arrive" and "the portal is honest".**

*A capture needs a URI the caller can open, and an unlinked file has no
name.* `Screenshot` answers with a `uri` in its `Response`, and the
caller then opens that path from inside its own jail — where the portal's
private runtime directory is not mounted, and where an unlinked file has
no path at all. So the descriptor is the *transport*, not the answer:
the portal writes the PNG into the requesting app's own granted output
location (its state directory by default, or a directory the user picked
in the same interaction), and returns THAT path. The unlinked temp file
survives only as the portal's own scratch buffer. Relatedly, the private
protocol signature above is incomplete for what it has to carry — a
capture needs a **completion event, a byte length, an error arm and the
descriptor itself**, none of which a one-way `capture_output(request,
output, flags)` expresses. Treat those four as part of the request rather
than as detail to be discovered during implementation.

*An xdg-foreign handle is a BEARER token, not an identity.* Using
`parent_token` to authorize `capture_toplevel` conflates two unrelated
things: the handle exists so a dialog can be *parented* to a window, it
is deliberately passable between clients, and any app that comes by
another's handle — which the protocol is designed to permit — would gain
the right to photograph that window's contents. Parent anchoring and
capture authority must therefore be **separate**: anchoring keeps the
handle, and capture requires either that the compositor confirm the
target toplevel belongs to the *requesting* instance, or an explicit user
selection in the compositor's own interactive picker (`interactive=true`,
which already exists above). No path may turn possession of a handle into
pixels.

**Which is why `capture_toplevel` carries an `app_id`** — without it the
requirement would be unimplementable, since every portal request reaches
the compositor over the PORTAL's own Wayland connection and the
compositor sees only that one client. There is nothing to compare the
toplevel's owner against unless the portal says who asked.
`create_idle_inhibitor` and `create_notification` already pass it for
the same reason; capture is the request where omitting it costs the
most. The `app_id` is the broker's answer rather than anything the
caller supplied (`applications/bus.md`), so passing it here forwards an
authenticated fact rather than introducing a claim.

These cannot be public globals because unrestricted screenshots are a
confidentiality failure, a portal dialog cannot be an `xdg_popup` child
of another client's surface, modal input capture across clients is
compositor policy, and an inhibitor must be attributed to the requesting
sandbox rather than to the portal process. **Parent-window handles come
from `zxdg_exporter_v2`/`importer_v2`** (`applications/wayland-gap.md`)
and only the compositor resolves them; the compositor authenticates no
token an app supplied.

---
