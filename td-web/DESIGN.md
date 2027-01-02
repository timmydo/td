# td-web

This document is normative. §10, styled documents, is how
td-web makes, lays out and paints a page. The roadmap (§11) is not
normative; each item there is its own amendment.

td-web is td's own web browser: a td-ui program, built from source in
td's target graph, that reads documents on the web. It complements
Firefox and does not replace it today. Firefox stays the default
handler for links other
programs open (`td-portal`'s OpenURI names it, §7); a program may ask
the portal for td-web instead, link by link. td-web is designed
so that it could later grow to replace Firefox; the decisions that keep
that open are stated where they are made, and the roadmap (§11) says
what a replacement would need.

## 1. Scope

td-web shows documents: HTML, plain text and images reached by
`http` and `https`. JavaScript is enabled by default in ordinary and
private windows. `td-web --no-script` disables it for the entire
run. The same startup policy applies to links received through the
portal. A site can be disabled separately with `Ctrl+Shift+J`.
The browser admits inline classics and modules and same-origin
HTTPS sources, including imports, async scripts and dedicated
workers. A page may opt into pinned anonymous classics from another
HTTPS origin. The person may allow classics, modules and imports
from other sites for one HTTPS site (§10, "Page scripts"). The
browser grants Web Storage, IndexedDB,
public HTTPS Fetch with CORS and same-origin secure WebSockets.
Page scripts and workers run
in separate site processes through td-js, td's own interpreter
(td-js/DESIGN.md, "Process model").
td-js/DESIGN.md, "Security contract", governs each
new script facility. td-web never maps executable memory or carries a
JIT (§2).

What td-web does not do, so a reader can say so: it runs no plugin or
WebAssembly. It speaks to the session bus only to
hold its link-intake name and take the calls by which the portal hands
it a link (§7), and to ask the portal's FileChooser for the files the
person picks for a form ("Form controls") or a bookmarks file to import
(§6, "Bookmarks"), and the portal's OpenURI for a link to a terminal
session or an explicit handoff to Firefox (§7), and calls no other portal and no
audio service; it listens on no socket but td-ui's
control socket, and that only when run on a host with one (§8,
"Driving"); it keeps no cache on disk, and nothing between runs but
its profile, one bounded store in its own account's data directory
(§6, "The profile"); it
writes no other file but one the person saves, or bookmarks exported, into
a Downloads the human granted it (§5, "Saving"). Its window can use
client-side GPU text rendering (td-ui/DESIGN.md "The GPU path").
The window uses one [mixed image](../td-gpu-linux/DESIGN.md#application-contract)
per import slot through `td_ui::window::image_renderer`. It is
not registered as `BROWSER`, nor the OpenURI target unless a caller asks
for it (§7).

## 2. Trust and build

td-web is a zone-one program (TRUST.md "Trust zones"): the `td-web`
crate is a standalone `td-*` roster crate built by td's Rust toolchain
in the Debian build root like every Cargo recipe. Its closure is `std`
and td's own crates by path: `td-ui` for the window, `td-gpu-linux`
and its `td-gpu` encoder for optional text rendering, `td-page` for
making, laying out and painting a page (§10) with `td-html` for
markup's tree, `td-css` for style sheets, `td-dom` for the tree's HTML
projection and `td-layout` for layout, `td-charset` for text in
other encodings, `td-fetch-client` for the network, `td-fs` for bounded
service socket connections, `td-url` for URLs,
`td-civil` for cookies' expiry dates, `td-kv` for the profile (§6, "The
profile"), as td-mail's and td-news's stores, and `td-picture` for pictures,
the bounded path over the shared decoders (`td-png`, `td-jpeg`,
`td-gif`, `td-webp`, `td-avif`), shared crate code any page reader may
take at its own limits; td-web's are a document's body and
`PICTURE_WORK` (`picture.rs`); and `td-adblock` for the filter lists it
blocks requests by (below, "Blocking"), EasyList and EasyPrivacy, which
it compiles in. Their licence asks that a copy carry it and their
authors' attribution, so the `web` package carries td-adblock's
`data/LICENSE-EASYLIST` byte for byte at
`files/share/licenses/td-adblock/LICENSE-EASYLIST`, copied from the
`td-adblock-notice` recipe. td-charset's
tables are WHATWG data under BSD-3-Clause, so the `web` package carries
its notice, td-charset's `data/LICENSE-WHATWG` byte for byte, at
`files/share/licenses/td-charset/LICENSE-WHATWG`, copied from the
`td-charset-notice` recipe (td-charset/DESIGN.md). It adds no external
dependency. Both td-web and td-fetch-client forbid unsafe code. The
raw syscall surfaces in the browser closure are td-ui's Wayland
transport, td-fs's unnamed-file publisher and td-web-content's
process launcher, each recorded
in UNSAFE.md. The safe descriptor receipt in `td_ui::rights` is how
td-web takes a chosen file's descriptor. Its production code follows
AGENTS.md's rules on panics, indexing and bounded inputs.

Web content is hostile input. Every parser td-web feeds is bounded by
the limits below and by its crate's own (td-html's tree limits,
td-css's sheet and rule bounds, td-layout's page and work ceilings, the
picture decoders' pixel caps), and a
refused or malformed document is shown as an error page, never a
crash.

**No executable memory.** td-web, and its script support, never asks
for writable and executable memory, never maps a file executable and
never loads native code at run time. A script's source compiled at run
time into td-js's bytecode, `eval` and `new Function` among it, is data
the interpreter reads, not code the processor executes
(td-js/DESIGN.md, "Scope"). A JIT would be a new UNSAFE.md surface and
an amendment to this section; it is out of scope.

The closure includes td-js-web for the bindings and td-js for script,
with td-ecma-regex, td-unicode and td-nfc (td-js/DESIGN.md, "Crates").
The `web` package copies the Unicode License V3 notice
(td-mime/UNICODE.md, "Pinned license notice") from `td-charset-notice`
to `files/share/licenses/td-unicode/LICENSE-UNICODE`. That recipe writes
td-unicode's retained license byte for byte. Loading a zone for `Date`
is a future increment.

## 3. Account and confinement

td-web runs under its own external service account, not as the login
user: the browsing it does, and the state its cookie jar keeps (§6,
"Cookies"), stay outside the human's UID domain, as Firefox's do. Its
registry name is `web`, its account `tda65540`, its external UID 65540
(mail uses 65537, news 65538, and 65539 remains
reserved, `applications/privilege-separation.md`), the workload
account ledger's carried row (td-authd/DESIGN.md, "Workload account
ledger"), its home `/var/lib/td/applications/65540`. Inside its jail it is UID 1000, as
every application is.

It is a `ShippedApplication` on `static-runtime`, packaged by the `web`
recipe from the `td-web` recipe's static binary with its debug
companion, like mail and news: it has no
`/bin` name and no terminal starts it. Its launcher card ("Web"; found
by web, browser, www or td-web; app id `td-web`) asks root to start
td-svc's `[web]` unit, which runs `td-authd application-start 1000 web
direct --`, ready once the compositor reports its window. Like the
other applications' units it starts at boot only on an oracle's (it
names `/run/td-applications-on-demand`), on the applications'
workspace. There, under the autotest token, `[web-evidence]` requires
it and, once its window reported ready, asks td-jail as `tda65540`,
whose delegated cgroup holds the jail, for td-web itself in its
instance under the installed sandbox and for its stage 2 holding its
allowlist's name. It asks a second apart, a bounded number of times,
and a few seconds after both held it asks in the same way again, so a
loaded machine may be late but a td-web that ended fails; only then
does it print `TD-WEB-RUNNING`, which main's system boot requires. So a
launch the workload ledger, the jail or the account's fetch directory
broke reds there. "web" and "browser" are Firefox's search terms too,
so they list both cards, Firefox's first by label: Firefox stays the
browser a bare search opens. Its permissions keyfile grants:

```text
[Context]
sockets=wayland;fetch
devices=dri

[Session Bus Policy]
org.td.web.*=own

[Resources]
memory-high=1577058304
memory-max=1711276032
pids-max=54
cpu-max=100000 100000
```

Only the browser can use the selected render device. It receives no
display-control node and falls back to SHM on unsupported hardware.
Site workers close all device files on exec and deny open, ioctl,
file-backed mmap and descriptor receipt before taking page input.
See [device memory](../applications/hardware-rendering.md#device-memory)
for the kernel accounting gap. No `shared=network` or `[Filesystem]` grant.
What td-web keeps between runs, its profile (§6, "The profile"), is in
the account's own data directory, which every jail binds writable at
`/home/td/.local/share` from the account's home
(`applications/jail.md`, "Mount plan") and which is private to it. In
WORKLOADS.md's terms td-web is already the target shape: an account of
its own (its reserved row carries into the workload ledger), a private
home, and none of the human's files but what the human grants. One
bus name, under the `org.td.web.*` suffix grant, and one environment
entry, `WEB_LINKS_FROM=portal`, both the link intake's (§7); no
terminal.

**Downloads.** The human's files reach td-web only through the workload
grant table (WORKLOADS.md, "Grants"; td-authd/DESIGN.md, "Workload grant
table"), as Firefox's Downloads does, and through the files the person
picks for a form, or a bookmarks file to import (§6, "Bookmarks"), in
td-portal's trusted file chooser, each a read-only
descriptor of that file alone ("Form controls"); td-web asks for no
other way and makes no prompt of its own. `web` is a declared application with an
account of its own, so root admits a directory row for it; td-software's
folders panel lists Flathub applications alone, so the human grants it
with `td-ctl grant application web rw Downloads`, and takes it back
with `td-ctl revoke application web Downloads`; an `ro` row is no grant
to save into. From td-web's next launch `application-start`
publishes the row as a detached idmapped view, nosuid, nodev and noexec,
listed in the account's manifest, and td-jail binds it at
`/home/td/Downloads`; a running td-web keeps what it was launched with.
That view is the one place td-web can reach of the human's: it saves
there (§5, "Saving"), and exports its bookmarks there (§6,
"Bookmarks"), and nowhere else, and reads nothing there. td-jail makes
`Downloads` in the account's own home as the view's mountpoint and
leaves it after a revoke, so td-web takes `/home/td/Downloads` for the
human's only while its own mount table shows a mount there.

**Memory.** The bounds hold td-web's own memory. A page, its tree,
styled document and layout with the decoded markup it keeps, is held to
§10's page budgets under one td-alloc root of `PAGES` (320 MiB), and
the root shares its allocation-attempt allowance with its children on every
thread. Normal browsing admits unlimited attempts within the byte limit.
What td-alloc does not hold is a fixed term beside it: the window,
td-ui's atlas pages, the bodies of the fetches out, the filter lists'
index, in a budget of its own, and their text ("Blocking"), the
profile's tables (§6, "The profile"), the images of site files waiting to
be written ("Site files") and
`WORKING` (§10, "Memory" and "The jail"). Every heavy step runs on
one render thread, for every fetch thread, one job at a time; a
navigation stopped or overtaken before its turn takes none, and a
document made for one stopped while it was made is dropped there
before the next reply is taken. Measured on a development host,
release build: td-web started under a headless td-compositor with the
pinned faces and the blank page holds 23 MB resident at 1920x1200, 34
MB at 2880x1800 and 47 MB at 3840x2160, the largest output the jail's
budgets are counted for, beside its window's shared-memory buffers, 9,
20 or 32 MB each, of which td-ui keeps up to three: 50, 95 or 144 MB in
all, §10's window term. A larger output's three buffers, 177 MB at
5120x2880 and 398 MB at 7680x4320, come out of what the pages leave.
Mixed rendering adds at most 32 MiB of CPU scratch.
`memory-high` is 1,504 MiB and `memory-max` 1,632 MiB. A test (`the_page_budgets_fit_the_jail`) holds §10's sum
at least 20 MB under `memory-high`. Measured in-process over the
pinned faces (`app::tests::measure_window`, one frame buffer and no
fetch client, §10's "Measuring and checking"), the costliest page td-layout
measures, 2 MiB of blocks (115.9 MiB declared), shown with the same
made beside it peaks at 171 MiB resident (VmHWM) at 1920x1200 and 193
MiB (202 MB) at 3840x2160: with td-ui's two further buffers, about 266
MB for this in-process measurement. A page's text is decoded (§5)
on the render thread: sent in valid UTF-8 it is its body, cut in
place; sent in another encoding, or in UTF-8 holding malformed bytes
or ending unfinished, it is decoded into a string of at most
`MAX_MARKUP` or `MAX_TEXT` bytes, had at once, and the body is
dropped. The text then stands in its body's place among the bodies; a
markup page's is copied into the page's budget and dropped before it
is parsed (§10, "Pipeline and threads"), a text page's once its page
is made.

**Page admission and ownership.** The window's Renderer owns one shared
td-alloc root of `PAGES` plus sixteen budget control blocks. A reply
takes a child when its render job begins. Displayed and incoming pages
both count while both live; cancellation returns credit only when the
worker actually drops its work or result. Shared page references use
fallible BudgetShared ownership. The blank page needs no allocation.

The renderer's typed handoff has twelve reusable request/result slots,
one for each fetch thread that hands it work, `MAX_WORKERS`
navigations' and `MAX_SUBRESOURCES` inline pictures' (§10, "Slots"),
in one BudgetShared mailbox admitted at startup.
Those slots include active, queued and completed-but-unclaimed requests;
further submitters wait for a free slot. A ticket retains that mailbox's
budget ownership until it is consumed or dropped. Short content types
(up to 128 UTF-8 bytes) fit inside a slot; longer ones use BudgetString
without truncation. Nested bodies and URLs retain their existing
fetch/metadata limits. Ordinary handoffs allocate no backing storage.
Admission/refcount refusal returns the static resource notice, and an
already cancelled reply allocates no handoff. The worker drops cancelled
rendered output before taking another request. Beside the slots, a
lane of `LANE` (4) items holds what the window posts without waiting, a
relayout (§10, "Relayout"), a page, a layout or a page's pictures let
go to be dropped on the render thread (§10, "Handover"), a `data:`
picture to decode, or an SVG picture to paint again at its box (§10,
"Subresources"); the worker takes the lane's items
before the slots', and a post to a full lane is refused, never waited
for.

A dropped ticket abandons only its slot. Queued/running slots stay occupied
until the worker releases them; a completed result is released by its
caller. Ordinary rendering panics complete their ticket without a result
and leave the worker running. An unexpected worker exit completes its
active ticket and cancels queued tickets, wakes blocked submitters, and
the next submission restarts it. Dropping the renderer closes and joins
its worker; this can wait for its bounded active operation. Thread startup
still uses std/OS allocation machinery outside the owned-allocation
guarantee. The handoff module has a strict source guard against standard
heap owners, recognized unchecked allocation operations and std channels.

A navigated picture admits `PICTURE_WORK` (200 MiB) before decoding
and, decoded, keeps its actual RGBA capacity, Charge::shrink_to
releasing the excess without a gap. An inline picture (§10,
"Subresources") admits instead its own decoding's peak, reckoned from
its header by each decoder's layout (td-picture's `work`, at most
`PICTURE_WORK`), to its page's pictures term, and keeps its capacity,
made its own fit in place. `PICTURE_WORK` must cover the reckoning of
every picture td-web admits (a document's body, td-ui's pixel bound):
td-picture refuses a picture reckoned past its caller's cap, so a cap
below it, or an estimate grown past it, would refuse td-web's largest
pictures; `picture::tests::td_webs_costliest_picture_is_admitted` holds
the costliest, a 16-bit RGBA interlaced PNG, within it. A held save body owns its capacity
charge through the save worker, even after its Document is dropped. A
wrapper frees its value before releasing its charge.

A fitted picture admits at most 64 MiB before fitting, then retains its
actual buffer capacity. Overlapping owners keep both charges. A refused
fit paints a static resource notice, tried again after a resize or a
navigation; a page refused at every rung paints the same notice (§10,
"Cuts"), and a refused relayout keeps the old layout or steps down
(§10, "Relayout"); none aborts or panics. The text of td-web's own pages
is bounded to `MAX_OWN_TEXT` (4096) UTF-8 bytes.

Find owns its folded query, failure table, position ring and matches
under a 2 MiB child of the page's budget (`SEARCH_BYTES`), including
metadata, taken for each search and returned with its matches. Its
query is bounded to 256 Unicode scalar values and its matches to
10,000. A refused search keeps the old marks, current-match index,
viewport, focus and selection; Enter in find, or n/N on the page,
retries it. A relayout finds again on the new layout; refused there, it
keeps the old marks, whose places outlive a layout (§10, "Places"),
and offers the same retry. Page clicks still work while a retry is
pending. Clearing the query releases the marks and clears the
selection without allocating.

Selection copies measure their UTF-8 pieces before allocating, refuse above
1 MiB, and retain their byte storage against the page's budget. Up to
80 bytes fit inline without a heap allocation, inside the window's bounded
source/send values; longer copies charge exact byte capacity and a shared owner. The window's clipboard source and each active send keep that ownership
after navigation drops the page; credits return only when the last payload
owner drops. Overlapping clipboard replacements count both owners. Address and
find selections use the same fallible payload against the window root;
cuts delete the entry only after
the clipboard accepts it. A refused copy preserves the clipboard and selection
and uses a static status notice. URL resolution/formatting and Wayland protocol
metadata still use their existing allocations; budgeted text delivery does not
claim to migrate that IPC machinery or incoming pastes.

PNG reserves once from its validated inflated size before decoding.
Bounds up to 16 MiB round up to a power of two for reuse; larger bounds
reserve exactly. The smaller case fits below 81 MiB with RGBA and row
scratch; the larger case avoids geometric spare capacity and old/new
inflater-buffer overlap. At
td-web's picture bounds, inflated rows plus RGBA and row scratch fit below
200 MiB; IDAT storage, reserved once at its length (at most the 16 MiB
input), beside inflated rows is smaller. JPEG's coefficient/plane
peak is at most 192 MiB plus bounded tables; WebP's working bound is below 145 MiB; AVIF joins at most 64 MiB of coded extents, including repeated ranges.
That copy plus codec storage fits below 144 MiB. Conversion then holds
cropped YUV and at most 64 MiB of RGBA. Thus the
200 MiB allowance covers these decoder layouts, apart from allocator/RSS
bookkeeping. A raw RGBA or fitted pixel allocation is at most 64 MiB.

The picture allowance is an admission model, distinct from the exact
ownership of the parser, CSS and layout storage in §10. td-alloc does
not instrument font and raster ownership, fetch/window IPC or
URL/response metadata. Those source-inventory entries remain migration
debt; this is not a whole-process allocation-failure guarantee. The
root cap supplements the per-input/work limits and the jail's
process-wide limit; it does not replace them. The memory ownership
module has a strict guard against unchecked allocation operations and
standard heap owners.

The allocator (glibc's) gives a thread that allocates beside another an
arena of its own and keeps much of a step's peak in it after, for that
arena's next step to reuse, so heavy steps spread over the fetch
threads would keep that peak once per thread alive. So every heavy step
runs on the one render thread, a page's last drop happens there (§10,
"Handover"), and the fetch threads allocate only their requests and
bodies. A panic while a reply is made answers an error page and leaves
the thread to take the next (td-web's build unwinds: a `compile_error!`
refuses one that would abort on panic, by a profile's `panic` or a
recipe's `-C panic`), and a render thread found gone is started again.
`memory-high` throttles before `memory-max` ends the jail. The tasks
hold the window's thread, td-ui's, the render thread, `MAX_WORKERS`
fetches, `MAX_SAVES` saves and `MAX_SUBRESOURCES` subresource fetches
(§10, "Subresources"), 19, and the link intake's thread with its passing
connect thread (§7), 21, and while files are chosen the one chooser
thread, which connects itself ("Form controls"), 22. When scripting is enabled
there may be four additional socket workers (§10, "Page scripts"),
26. Allow two threads each for up to four site processes, 34. The
deadline-bound stream connector can have up to four td-fs helper
threads, including those completing after a caller timeout, for
38, the writer of site files is one more, 39, and so is the thread that
hands over a link to a terminal session, which connects itself (§7), for
40. The handoff to Firefox adds one worker and one td-open for 42
in all, leaving 12 under 54. Leave this
margin since td-svc does not
restart a program that exits on the cap. One CPU,
twice news's, since a page is made and laid out again on the render
thread while the window's paints (§10).

td-jail gives td-web an allowlist seccomp program in place of the
standard one, derived from its realized binary as mail's and news's
were (`applications/jail.md#per-application-allowlists`): the list every
td static application shares and td-kv's `fdatasync`, which mail and
news add too. Web also admits the [site launcher](../td-web-content/DESIGN.md)
through argument rules for `shutdown`, `close_range`, `seccomp`,
`pidfd_open` and `pidfd_send_signal`. A launched child stacks a
computation filter before receiving page input. What is off the
outer list answers `ENOSYS`;
`socket` is `AF_UNIX` alone and `ioctl` `FIONBIO` alone. A change that
reaches for another operating-system facility, in td-web or a crate it
links, derives the list again, or that path fails in the jail. The
control socket (§8, "Driving") is such a path: its `bind`, `listen`
and `accept4` are off the list, and the jail never starts td-web with
one. The link intake's bus connection (§7) is on it as it stands: an
`AF_UNIX` `connect` with read and write timeouts, then reads and writes;
it negotiates no descriptor passing and sends no signal. Saving (§5)
reads the mount table and how much of the file system is free (`fstatfs`,
through [td-fs](../unsafe/td-editor.md)) and creates, writes and syncs an unnamed file
(`openat`, `read`, `write`, `statx`, `fsync`). Web also admits `linkat`
with AT_FDCWD and AT_SYMLINK_FOLLOW for the final publication via
[td-fs](../unsafe/td-editor.md). The profile (§6, "The
profile") reaches what td-kv reaches for td-news's cache: it makes its
directory (`mkdir`), opens and locks its file (`openat`, `flock`),
reads, appends and syncs it (`read`, `write`, `lseek`, `fdatasync`,
`fsync`), cuts a torn tail (`ftruncate`), and renames a rewritten log,
or a damaged one set aside, into place (`rename`), each on the list.

**Script.** The [site pool](SITES.md) launches at most four
children. The window never holds a script heap. The browser's
render thread owns document bindings, layout and snapshots while
one site executes a task. The site's two threads share a 128 MiB
allocation root under a 512 MiB address-space limit. The browser
executes no page code when a launch, confinement or admission fails.

**Its own fetch service.** A service-account jail takes the fetch
socket only from its own runtime directory, owned by its own UID
(td-jail `sockets=fetch`). td-web therefore has its own `td-fetchd`,
td-svc's `[web-fetch]`, run as `tda65540` with its socket at
`/run/user/65540/td-fetch/socket`, as mail and news each have their own
under 65537 and 65538; `[web]` requires it. It serves twelve counted
requests at once (`td-fetchd run --workers 12`). Eight subresource
fetches leave four workers for handoff. Navigations, saves and
script GETs each have four slots in a separate pool of twelve
streams (§10, "Slots"). `subresource.rs` checks these bounds against
`SERVICE_WORKERS`, and a recipe test holds the unit's line, that
constant and td-launch's `WEB_FETCH_WORKERS` equal, the twelve td-launch
gives td-web's own service on a host (`./install-apps`). It runs on
every boot,
not on demand: a unit skipped by `unless-exists=` settles ready, which
would satisfy `[web]`'s requirement with no socket behind it.
td-firstboot prepares the account's home and its `/run/user/65540`, as
it does for every application with a service account. The service runs
in the account's `td-app-65540/session` leaf, where exec-service-as puts
it, beside td-web's jail rather than in it, so td-web's limits above do
not count it, as the human's fetch service sits in `td-user-1000`. The service
shares nothing with the human's: no connection, no credential and no
TLS trust beyond the service's compiled roots.

## 4. Network

Every byte td-web reads from the network comes through its fetch
service (`td-fetch-client`), which holds TLS, name resolution, the
timeouts and the body ceilings. td-web holds a Unix socket. Secure
WebSockets for admitted scripts (§10, "Page scripts") require the
service's `td-websocket 1` protocol. Its 2048-byte wire address
limit applies independently of the browser's URL parser. For
`http` and `https` td-web uses `navigation_within` for GET and POST,
with `public` for a hop that requires it. Form submissions supply the
body and content type of their form encoding ("Form controls"). Script requests use
`request_public_within` for origin-bearing requests including
preflights, with the remaining exchange deadline.

**Browser addresses.** The browser takes up to `td_url::BROWSER`'s
64 KiB per address, including the scheme, query and any fragment.
The fragment stays in the window. The service receives the HTTP(S)
URL without it. Address parsing, joining against a base and the final
encoded address are bounded. An overlong address is refused whole.
The window gives the refused length and the byte limit. The status
row keeps only the most recent rejected script address size for this
page, in bytes or, before conversion, UTF-16 units. It never stores
the address in the notice. A redirect cut short by the response
head limit can give only a lower bound.
Host names and the desktop portal retain their own smaller bounds.

The browser opts in through its reply sink. Only the first Location
can exceed the ordinary line bound. Apply the address limit again
after a policy upgrade or fragment inheritance, including a background
navigation before the tab is selected.

**Response headers.** The browser accepts a 256 KiB HTTP/1 head or
decoded HTTP/2 list with up to 256 regular fields. This includes
Location and all policy fields. The service and client recheck the
total name and value bytes on the local wire. The browser charges
scratch for lines over 8 KiB. Replies keep charges for long fields,
long Locations and fields past the first 64 or the first 64 KiB of
names and values. These replies bypass the page cache. Script policies must
survive the relay in full. The script parser admits up to 256 KiB
of policy headers and keeps separate limits on meta policies, rule
count and keys. Body limits are independent of the head.

**Redirects are td-web's.** Every request asks the service to follow
none (`redirects 0`). For a 301, 302, 303, 307 or 308 with a
`location`, td-web joins the target against the URL that answered.
Where redirects are allowed, a navigation, save or subresource
request follows up to 20 (`MAX_REDIRECTS`), as in
[Fetch §4.5](https://fetch.spec.whatwg.org/#http-redirect-fetch).
The initial request does not count. A further redirect fails before
the browser requests its target.
Following redirects itself gives td-web the final document URL
for resolving relative links. The cookie jar (§6) can send each
hop its cookies and keep each hop's `set-cookie`. A form's POST is
redirected as WHATWG's fetch says: a `303`, `301` or `302` answering
it is followed as a GET with no body; a `307` or `308` sends it again,
as many hops as any (the service is never asked to follow a POST's),
but never from `https` to plain `http`: a form so redirected is refused,
not sent unencrypted (a departure from WHATWG's fetch, which sends it).

**Origin.** A form's POST names, in its `origin` header, the serialized
origin of the document whose form sent it, as Fetch appends a request's
`Origin` to a request whose method is not GET or HEAD; the GET a form
makes or a `303` turns it into sends none. Every hop that sends the
body again names it until a redirect between two origins, from one that
is not the document's, taints the request (Fetch's redirect-taint);
from then on it names `null`. A hop to plain `http` from an `https`
document names `null` too, as the default referrer policy has it. A
history entry's POST keeps its document's origin and whether it was
tainted with its body, so sending it again names what the answer's
last hop named: a third site's `307` back to the form's own site
cannot pass that site's origin check by a reload. Departing from
Fetch, td-web reads no `Referrer-Policy`: a page's `no-referrer` or
`same-origin`, under which Fetch names `null` for every POST or a
cross-origin one, does not change what td-web names. Sites refuse a
state-changing POST without it, td-forge's review site among them
("The forge's review site"). td-web sends no `Referer` and no Fetch
Metadata.

**Reach.** The fetch service always refuses loopback, link-local,
multicast and unspecified destinations. td-web further splits requests
by who chose them:

- A **navigation** is a request the person chose: an address typed or
  pasted, an unedited link activated, a reload, a history step. It is
  sent as an ordinary request, so it may reach a host on the local network (a
  router's page, a printer's).
- A **script-edited link** is the document's choice (§10, "Links").
  It uses `public` reach even on its own host.
- A **redirect hop** keeps its navigation's reach only when it stays on
  the same host as the URL that redirected, whatever its scheme or port
  (`td_url::Url::same_host`): a device's `http` page sending the browser
  to its own `https` is still that device. A hop to another host is
  sent `public`, and so is every hop after it.
- A **subresource** is a request the document chose: a stylesheet, and
  later an inline image or a frame. It is always sent `public`, so a
  page on the internet cannot make td-web touch a device on the local
  network.
- **Automatic refresh** repeats only the displayed HTTPS GET, with its
  cookie context and reach, bypassing the navigation cache and refusing
  redirects. The first `meta http-equiv=refresh` directly in the HTML
  head must give just positive whole seconds. Source, reader, internal
  and scripted pages do not schedule it. A parked tab issues no refresh.
  Editing, pending prompts, selection and active gestures inhibit it.
  Stop or Escape cancels it. Each fresh reply sets its own timer without
  adding a back entry.
- An external **script source** or import (§10, "Page scripts")
  uses HTTPS and `public` reach, even on a local page. Every hop
  stays on the final document's origin unless the person has enabled
  other origins for this site. A pinned anonymous classic can also
  make one CORS request to its declared HTTPS origin without cookies
  or redirects. Modules and imports always need CORS off origin.
- A **script's request** uses HTTPS and `public` reach at every hop.
  All seven script methods can use CORS as described in §10. The broader reach
  below requires service support that is still to come. A
  `fetch` or `XMLHttpRequest` and a navigation a
  script starts are sent `public`, but a page the fetch service reports
  was answered from a local-network address keeps that reach for its
  script's same-origin requests and for its script's navigations that
  stay on its host, each held to the address the page was answered
  from so a rebound name carries none of it elsewhere
  (td-js/DESIGN.md, "Fetch", "Navigation and windows").

**Bounds.** A navigation reads frames as for a download (§5). A
successful answer crossing `MAX_DOCUMENT` (16 MiB) stops at the end
of that frame. If a declared length already exceeds this bound,
check after the first 1024 bytes, at the end of their frame. A
possible PDF (type and signature, its eventual name checked on
delivery) continues to `MAX_HELD` (64 MiB) plus at most one frame
to detect overflow. Pause it like other downloads if the declared
size already exceeds that bound or the page root cannot reserve
the next growth while holding the prefix. The page root pays for
the prefix and the window offers a save. The same rule covers a GET
and a form POST. No more bytes are read until the person saves. A
refused reservation or lost connection can still end the request.
A picture is shown within
td-ui's bounds (8192 pixels an axis, 16 Mi
pixels): a larger JPEG, or a larger PNG that is not interlaced, is
decoded at the largest of td-jpeg's scales that fits (td-picture/
DESIGN.md, "The path"), a larger interlaced PNG, GIF, WebP or AVIF is
refused. Markup past `MAX_MARKUP` (2 MiB)
and text past `MAX_TEXT` (4 MiB), both counted in the UTF-8 they
decode to, are not rendered, and the page says so (§5). Requests carry
`accept: text/html, application/xhtml+xml, text/plain;q=0.9,
image/png;q=0.8, image/jpeg;q=0.8, image/gif;q=0.8, image/webp;q=0.8, */*;q=0.1` and td-web's
`user-agent`, a stylesheet's `accept: text/css,*/*;q=0.1` (§10,
"Subresources"), and a navigation's hops, a save's and a page's own site's subresources the jar's
`cookie` for them (§6, "Cookies"). For navigations the service requests
gzip and deflate and streams decoded bytes. It strips the compressed
length and coding. A decoding failure ends the stream in error, even
after a download offer. A partial save is discarded. Each navigation
uses its own process and connection.
The service's counted protocol requires a complete bounded reply
before it sends even the head. A navigation instead uses a stream
from its first request so a large reply can continue on the same
connection. The browser stops an ordinary GET or POST hop after
five minutes through receipt of the page or download offer.
The service can time out earlier after two minutes without progress
on a GET, five on a POST. A file upload keeps the bulk waits of
§10, "Form controls". For counted responses the service asks for
gzip and deflate itself and hands td-web the decoded body, the limit
bounding its decoded bytes (`applications/updates.md#td-mail-and-td-news`,
"The fetch service").

**Blocking.** td-web blocks ads and trackers by EasyList and
EasyPrivacy, as td-adblock pins and reads them (td-adblock/DESIGN.md),
on by default. Every hop of a navigation, a redirect's included, and
every hop of a subresource, a sheet's, a picture's or a font's, is
checked before it is asked of the fetch service, and one blocked is
not asked: nothing of it reaches the network. A navigation's hop is
checked as kind `document`, its own page, and a rule with no type
option applies to every kind but `document`, as Adblock Plus has it
(td-adblock/DESIGN.md, "Syntax"), so only a rule naming `$document`
blocks a navigation; the navigation then ends on
td-web's own page, a notice naming the URL blocked, the rule's list and
the rule, cut at 200 bytes, and the key below. A subresource is checked
as its kind, `stylesheet`, `image` or `font`, for its page: the page's
URL decides `$domain=`, `$third-party` and a `$document` exception. A
sheet blocked is not applied, counted among the page's sheets not
applied ("Subresources"). A picture blocked counts as not shown and
keeps its placeholder as for a failed fetch ("Pictures").
A blocked font fails like one that does not load. Its text uses
the next source or td's faces ("Web fonts").
Each hop of a `<script src>` is checked as kind
`script`. A blocked source dispatches an `error` on its element
instead of running. Script Fetch requests use `xmlhttprequest`
(td-js/DESIGN.md, "Blocking"). Check a socket as `websocket` against
its `wss` URL and its initiating document. A request blocked before
the handshake fails like any other connection error.
A check td-adblock cannot decide
within its bounds (td-adblock/DESIGN.md, "A check") lets the request
go: a check past its bound errs toward allowing. A URL of 4,000 bytes
written of the pinned lists' commonest words is
decided within them, which td-adblock's test holds. Longer addresses,
up to the browser bound, use charged token storage on demand. The
comparison limit stays the same. Saving the current
page fetches it unchecked, since blocking admitted it or was disabled.
Save link applies the navigation rules to the target and every redirect. The status row counts what the page shown had blocked,
its navigation's hops and its subresources: `N requests blocked;
Ctrl+Shift+B lets the site's through`.

`Ctrl+Shift+B` turns blocking off for the page's site, its host, for
the session, and loads the page again; pressed again, it turns blocking
back on for the site and loads the page again. A download offer (§5)
keeps its state without a reload. A navigation's hops are
turned off by its first hop's host, so the key on the notice of a
blocked redirect lets that navigation through; a page's subresources
by the page's host. Blocking is off for at most `MAX_OFF` (64) sites at
once, a site's name kept in the window's budget; the status row says
`blocking off for HOST (Ctrl+Shift+B)` on a page of one. Nothing of it
outlives the session.

The index is built once a process, at its first check, on that fetch
thread: 17 to 44 ms on the development host (td-adblock/DESIGN.md,
"The pinned lists"), the first navigation's wait. It is held in a budget
of its own, `blocking::INDEX` (td-adblock's `INDEX_BYTES`, 3 MiB, and its
control block), outside the page budgets; refused, nothing is blocked
and the status row says `blocking unavailable`.
The lists' text, 3.5 MiB, is compiled into td-web and read whole to build
it. A check takes microseconds and at most td-adblock's `MAX_WORK`, on
the fetch thread that asks. td-web's in-process tests block nothing
unless a test gives lists of its own; the program blocks by the pinned
lists.

## 5. Documents

A response is shown by its type, the `content-type` media type, else a
sniff: `<!doctype html` or `<html` at its start, after spaces and a
UTF-8 byte order mark, is HTML; a picture's signature a picture; a byte
order mark, or no byte of binary data in its first 1445 bytes, the
resource header (MIME Sniffing, "Rules for distinguishing if a resource
is text or binary"), text:

- `text/html` and `application/xhtml+xml` are made into a page as §10
  says: parsed into a tree, styled with td's sheets and the page's own,
  and laid out on the render thread (§3), then painted by td-web on the
  window's.
- `text/*` is a text page (§10, "Cuts"): its text laid `pre-wrap` in
  the monospace face, with tab stops every eight columns.
- `image/png`, `image/jpeg` (`image/pjpeg` included), `image/gif`,
  `image/webp` and `image/avif`
  reached by navigation use one `picture` dispatch module and are shown
  fitted to the pane, never enlarged. With no type or
  `application/octet-stream`, PNG, JPEG, GIF87a, GIF89a, RIFF/WEBP and AVIF file-type signatures select
  that same decoder. An explicit different type remains authoritative.
  JPEG includes progressive scans; GIF shows only its first image, with
  the transparent canvas and palette policy of td-gif/DESIGN.md. WebP
  supports lossy/lossless pictures and the first animation frame, under
  td-webp/DESIGN.md's canvas, alpha and color-conversion rules. AVIF uses
  td-avif/DESIGN.md's initial opaque eight-bit still subset; unsupported
  AV1 tools and container features report an error. The Accept header
  does not explicitly advertise AVIF while its codec coverage is partial.
  No animation runs. Encoded bytes and decoded dimensions are checked by the
  shared entry point before allocating picture pixels; decoding runs on
  the existing render thread and is skipped for an already stopped reply.
  Picture dispatch returns typed errors without formatting allocations.
  Allocator refusal, and codec limits that share that error category, produce
  a resource-failure document holding no allocated error page. Its notice
  paints directly from static text. A failed fit shows the same notice and
  is retried only after a resize or navigation. This covers picture decoding and fitting,
  not all allocations in fetching, navigation, fonts or window management;
  those remain separate migration work.
- A navigation with a `Content-Disposition` of `attachment` offers
  the body for saving, including HTML, text and pictures. The browser
  skips page decoding, scripts and resource loads even if another
  disposition header said `inline`. Saving still needs a user action.
- Anything else is not shown: the page names the type and size and
  points to Open in Firefox in the `F10` menu (§8). For a `2xx` reply,
  it also offers `Ctrl+S` and keeps the body for saving (below). A reply
  that begins `%PDF-`, served with no type or as
  `application/octet-stream`, is one of these, not text, as the WHATWG
  sniffing rules know it. One that is a PDF by td-ui's rule
  (`viewer::is_pdf`: a declared PDF type, or `application/octet-stream`
  with a name it would be saved under ending `.pdf`, and its signature,
  together) is offered to td-pdf-view as well, where one is beside
  td-web (below, "Opening a PDF"); one served with no type is not, by
  that rule, and `Ctrl+S` saves it.

**Saving.** `Ctrl+S` saves the document shown into the human's
Downloads. Save link in the page menu saves the target without
navigating to it. Both require the writable grant before any save
fetch starts. A successful reply that td-web does not show keeps its
body shared between the document, a save and the PDF viewer until the
last handle goes. Neither saving it nor opening it in the viewer makes
a second request, even for a POST. Only reloading fetches it again.

For a reply past the buffer bound the held body is a prefix plus
one live connection. The page asks for prompt confirmation with
`Ctrl+S`. An offer expires 50 seconds after the fetch worker
paused the stream, even on a background tab. The service ends
a blocked write to the browser after 60 seconds, and the server
can stop sooner. There is no
unnamed file before confirmation. Once the save worker has room and
a file, it takes the connection once, writes the held prefix first
and then drains that connection with the same cancellation, disk and
length checks as a download GET. A second save cannot use a consumed
connection. Another explicit save can request a GET again. Never
repeat a POST to save. Leaving the page or switching tabs releases
its pending offer while a save already started can finish.
A waiting stream holds one of the four navigation places. Selecting
a background offer transfers its place with the stream, even at
capacity. The window drops the place and its prefix handle on
expiry or once a save has taken the stream. Selecting an expired
background offer shows a notice, even after another tab switch.
Only an explicit reload requests it again. Neither cancelling a
different navigation nor changing a site preference retries it.
The prefix alone cannot be published, opened as a PDF or replayed
from the document cache.

A page, text or a picture, whose body decoding
consumes (§3), is fetched again by GET, retaining a public-only
network restriction on the URL. Save link also uses GET, asking for
public addresses when a page supplied a different host. A redirect
to another host makes that and all later hops public-only (§4).
Saving a page's source retains the page's public-only restriction.
A download requires a successful (`2xx`) reply and refuses partial
content (`206`), since saves never request a range. A failed navigation
and td-web's own pages cannot be saved with `Ctrl+S`.

A new download GET outside a navigation requests identity encoding
through the fetch service's stream protocol, with no service redirects.
The service refuses other content codings on that path.
For a `bulk` answer (applications/updates.md),
td-web holds one 64 KiB frame of it, and each hop's head and each frame
has seven minutes to come (td-fetch-client's `BULK_WAIT`). What ends a
save is the disk: `RESERVE` (1 GiB, or a twentieth of a file system
smaller than 20 GiB) is left free, so that a site cannot fill the disk
under the person's other programs. The room is looked at before the
first byte, against the length the server named, and then again before
what it left is written, 16 MiB (`LOOK`) on at the latest, so that a
file of no known length stops at the reserve too; a refusal says how
much the file needs and how much there is. Navigations, downloads and
script GETs share the four connector slots (§3) while dialing
the service. A full connector group can refuse another dial. A save runs
on its own worker, `MAX_SAVES` (4) at once, counted beside `MAX_WORKERS`
(§8), so that no download, however long, keeps a page waiting; a fifth
is refused, naming the list to cancel one in, and so is a file from an
address that is being saved already. The worker writes each frame from a reusable 64 KiB buffer
to the unnamed file. It requires the final end marker and checks
the byte count against a numeric Content-Length when present.

The status row says `saving in Downloads`, then shows bytes downloaded
as they are written and finally `saved N bytes of HOST/PATH in Downloads
as NAME` or the reason it failed. The URL omits the scheme and is cut
to fit a line of the list of downloads, at least 16 and at most 60
characters, its site kept (§8, "Addresses cut to fit"), to identify the
save even after a navigation.

**Downloads.** `Ctrl+J` and the browser menu show the active saves and
the eight most recent results, newest first, as space allows. The panel
shows downloaded or written bytes, the expected total when known, and
the file sync and publication phases. Each save has its own Cancel row and
a number from one to four, which it keeps while it runs, on both.
The status row tells of the newest.

The window stores at most 192 bytes of each result in memory. Clearing
the list leaves the files alone. Changing privacy mode discards the list
and hides both the source and result of a save started in the other mode.

The save carries one reservation allowance from opening Downloads on the
window thread to the worker's filename, numbered candidates, descriptor
path and completion message. Candidates and paths reuse their buffers
across collisions. A refused reservation before file creation leaves the
directory untouched. If the detailed completion message cannot grow after
a write, the status row still reports the save and any directory sync failure.

A Cancel row, or `Escape` on the page (§8) for the newest save, can stop
a save while it fetches,
writes or syncs. `Escape` leaves one that has come further than `LONG`
(64 MiB) alone in each of these and names the list instead. A stopped
save leaves the window at once. Its worker
keeps its slot until it exits, checking for cancellation between chunks
and during socket waits. The file has no name. After the final file
sync an atomic transition allows either cancellation or publication
to succeed. Once publication starts it runs to completion. A save
that has already answered reports its result first.

Closing the window (`Ctrl+Q`, `Ctrl+W` on its last tab, the compositor's
close) drops a save still fetching, including one streaming to disk; one
further than `LONG` is said first, and asking again at once closes: the
held key's repeats do not, and going on in the page or leaving the window
takes the asking back. The compositor's close lets a passkey prompt go first.
It waits for a held body's write, and for any final sync and publication
already in progress, with no time bound. A network filesystem that
stalls can hold the close.

Downloads is `$HOME/Downloads`; a `HOME` that is unset, empty or not
absolute is none. In td-web's jail `HOME` is td-jail's application
home, `/home/td`, the account's own, where the human's Downloads is
only the grant view (§3): td-web saves there only while its mount table
(`/proc/self/mountinfo`) shows one mount at `/home/td/Downloads`,
without `ro`. td-jail refuses a grant mountpoint the table repeats
(`grant_mount_rows`), so one listed twice is no view it made, and no
grant. With none, or a read-only one, nothing is fetched or written and
the status row says how to grant it, `td-ctl grant application web rw
Downloads`, from td-web's next start. Run on a host as the human (§7),
`HOME` is the human's and Downloads is its own; a host account whose
home is `/home/td` is taken for the jail and saves only into a mount
there. Either way Downloads is opened once, as a directory and without
following a link, before anything is fetched.

The name is the `content-disposition`'s `filename*` (RFC 8187, in UTF-8
or ISO-8859-1), else its `filename`, a quoted string's escapes undone,
else the last segment of the URL's path percent-decoded as UTF-8, else
`download`, each bounded already by the browser's response head
or td-url's URL; whichever is taken loses its control characters and
the format characters td's grant paths refuse (td-authd/DESIGN.md,
"Workload grant table"), has each `/` and `\` made `_`, drops dots and
spaces from its start, in any mix, until neither leads, and spaces from
its end, so it is one name in Downloads and no hidden file, `.` or
`..`, and is cut at a character to `MAX_NAME` (200) bytes, an extension
of at most 16 bytes kept however long the name. A held answer keeps
only this safe name for repeated saves. A name with nothing left
falls to the next. A save never overwrites. The worker opens an
unnamed file with `O_TMPFILE` and mode 0600 through the directory's
`/proc/self/fd` path. It writes the body and syncs the file before
publishing it through the open directory. A rename of Downloads
leaves that destination pinned. The first free name wins among
`NAME`, `NAME (2)` up to `NAME (100)` (`MAX_COPIES`), then `NAME` with
the date and time (UTC) in place of the number, itself counted when
taken, so a finished download is never thrown away for want of a name;
the counter before
the extension. An occupied name, including any symlink, stays untouched.

Publication uses `td_fs::publish_unnamed` and the file's live
`/proc/self/fd` path, so no partially written file or temporary name
ever appears. The link needs neither AT_EMPTY_PATH nor a capability.
On any failure before publication, including an unsupported filesystem,
closing the last handle discards the unnamed file. Filesystems must
support unnamed files and hard links. With the file published the
worker syncs the directory and reports a failure beside the save.
Bookmark exports use the same path.

The optional `terminal-vm --run-web-vm` test (td-authd/DESIGN.md)
boots the target browser and headless compositor with a local fetch
fixture. Require bulk stream framing for the initial navigation
and any save GET. Run the browser as UID 1000 with HOME set to /home/td.
For both a page and a held attachment, check the saved name, owner,
mode and bytes through the human directory. With a read-only bind
or no bind, check the grant message and that nothing was written or
fetched again. This exercises the real mount table but leaves the
application launch, idmap and syscall allowlist to image testing.

**Opening a PDF.** On a host, where `./install-apps` puts td-pdf-view
beside td-web (td-ui's `viewer`, td-pdf/DESIGN.md §8.5), a kept reply
that is a PDF says `Ctrl+O opens it in td-pdf-view` on its page, and
only that key, the person's, opens it: td-web never opens one itself, a
held `Ctrl+O` opens one viewer, its repeats ignored, and the control
seam has no such action and its keys are refused it, since it starts a
program. `Ctrl+O` runs the viewer with `-`, without td-web's
`WAYLAND_SOCKET`, and a thread of its own writes the kept body to the
viewer's standard input, holding a handle of the body (above, "Saving")
until it has written it or the viewer has gone, closes it, and reaps
the viewer; the window never waits on it, and the body stays kept for
`Ctrl+S` and for opening it again, in either order. At most
`MAX_VIEWERS` (4) viewers run at once, each counted until it ends. One
that ends with td-ui's `viewer::REFUSED`, a document it refuses before
any window (encrypted, too large, or one that does not open), is said
in the status row, which points to `Ctrl+S`; one that ends
unsuccessfully otherwise, that it ended with an error; neither over a
prompt the status row holds, which they wait for. For `VIEWER_WATCH_MS`
(ten seconds) after starting a viewer, when its refusal comes, the
window looks every `LINKS_WAIT_MS`. A page that is no PDF, a td-web on
a `WAYLAND_SOCKET` descriptor or with no viewer beside it, four viewers
already running, a viewer that does not start and a thread that cannot
be made each say so in the status row and open nothing; td-web has no
other program to hand the bytes to, and `Ctrl+S` still saves them. A
viewer that never reads its input would hold the body's handle until
td-web ends; td-pdf-view reads it whole first. The viewer runs
unjailed as the caller, as every
`applications/host-mode.md#an-unjailed-installed-launch` program does.
On td no viewer is beside td-web, and the page offers none
(td-pdf/DESIGN.md §8.5, "On td").

**Encodings.** Markup and text are decoded to UTF-8 on the render thread
before anything reads them, td-html and the title included, through
td-charset (td-charset/DESIGN.md) by the WHATWG Encoding and HTML
Standards' rules. A byte order mark decides first, whatever the label
says, and is dropped. Then the `content-type`'s `charset` parameter, its
first, when td-charset knows the label (ISO-8859-1 and ASCII meaning
windows-1252, as WHATWG has them). Then, for HTML alone, a `<meta
charset>` or a `<meta http-equiv=content-type>` complete in the first
1024 bytes (HTML's prescan, a UTF-16 one meaning UTF-8). Then, as the
HTML Standard has it "for compatibility with existing content", an XML
declaration beginning the page naming one there (its "get an XML
encoding", td-charset's `xml_declaration`). Then, as the
HTML Standard's detection step allows, UTF-8 when every byte shown is
UTF-8; else windows-1252, the standard's default for a browser with no
locale. The detection is all or nothing, as validity detection such as
chardetng's is: one byte that is not UTF-8 anywhere in what is shown of
an unlabelled page makes the whole page windows-1252. A sequence the
bound cuts counts as UTF-8 when the bytes past it finish it, and one the
body ends in when UTF-8 beyond ASCII comes before it (a lead byte after
ASCII alone is as likely windows-1252's last letter); decoding makes the
latter one U+FFFD. Text takes the same order without the `<meta>` or the
XML declaration, as
browsers read text: Firefox prescans no `text/plain`, and the HTML
Standard's page-load model for text does not say.
`application/xhtml+xml`, and XML shown as text (`text/xml`, a
`text/*+xml` type), take XML's rules: the mark, the label, then the
encoding the document's own XML declaration names (`<?xml … encoding=
"…"?>` beginning the document, read in its first 1024 bytes by the HTML
Standard's "get an XML encoding", a UTF-16 one meaning UTF-8), else
UTF-8. A UTF-16 document with neither a byte order mark nor a label
(`<\0?\0x\0`) is not yet told from UTF-8.
A label the Encoding Standard does not name is passed over as if
absent; td-charset decodes every one it names, Big5, EUC-JP and
ISO-2022-JP among them. Malformed bytes, and a
sequence the body ends in, are each U+FFFD and the page renders on: only
want of memory for its text fails a page, as the static resource notice
(§3). `MAX_MARKUP`
and `MAX_TEXT` bound the text decoded, in bytes of UTF-8, not the bytes
sent, and the scalars a byte completes are left out whole when the bound
would cut them: td-html is handed at most `MAX_MARKUP` bytes whatever
the encoding, though a byte of windows-1252 or of halfwidth Shift_JIS
decodes to three, and the note saying a page was cut gives how many of
the bytes sent it shows: those before the first left out, none still
unfinished among them. A page's text sent in valid UTF-8 is its body,
cut in place; in another encoding, or UTF-8 holding malformed bytes or
ending unfinished, it is decoded into a string of at most the bound, had
at once, and the body dropped (§3). The status row names the encoding
when it is not UTF-8 (§8). Find, the selection and copying see the
decoded text alone.

The person may choose the encoding a page is decoded in, as the HTML
Standard's user override allows, as the person decided (2026-12-08):
`Ctrl+Shift+E` opens the encoding row in the status row's place, as the
find row is, holding the page's present choice selected; a label typed
there (any the Encoding Standard names: `utf-8`, `shift_jis`, `big5`,
`latin1` and so on) and `Enter` fetch the page again and decode it in
that encoding, after a byte order mark and before the label, a `<meta>`,
an XML declaration or UTF-8's validity; an empty row and `Enter` give
it back to its own; a label no encoding has keeps the row and says so;
`Escape` leaves it. A page keeps its decoded text alone, so a choice
fetches it again, a reload's way (a form's answer asked first). The
choice is the page's from when it is made: its history entry keeps it,
so a reload, a step back or forward, a form's answer sent again and a
page let go for a picture's room and held again keep it, and a page
gone to afresh is decoded by its own. It stands even if that fetch does
not happen, a form's answer not sent again or the reload stopped: the
row then names it while the page shown is still in the encoding it was
decoded in, and the next fetch decodes it so. With no page, a
download offer, or a held page being fetched again, the row closes
and the status row says there
is no page to decode. Any
label the Encoding Standard names is taken, as the standard allows,
`replacement` (the page one U+FFFD) and UTF-16 among them, an empty row
undoing it; and it applies to XML and text as to HTML. Its style
sheets, which take the page's encoding as theirs, follow it. The status
row names the encoding as for any.

Markup past `MAX_MARKUP` (2 MiB) and text past `MAX_TEXT` (4 MiB) are
not parsed, and the status row says how much of the reply is shown. A
status other than `2xx` with a body is shown with its status in the
status row; one without a body is an error page.

A failed navigation displays its reason as plain text with the address,
retry and back shortcuts. A failed form POST instead warns that the
server may have received the form and omits the retry suggestion.

What a page is and how it is shown is §10's: the sheets that style it
("Sources"), its faces ("Faces"), its places, find, selection, copying,
links, title and scrolling ("Places, find, selection and links"), what
is shown of a page too large to lay out, a text page cut by the lines
it lays among it ("Cuts"), and its paint ("Painting"). Without the
proportional faces (none installed, `TD_UI_FACE=bitmap`, every
in-process test) td-ui measures every glyph a cell and the page draws
on the cell. Text is unkerned and unshaped (td-ui/DESIGN.md,
"Proportional faces").

## 6. State

A td-web window keeps its tabs in memory (Window and keys, "Tabs"),
each with its back and forward history (each entry a URL and
the place its top was left at, and the answer to a form's POST that
form's body, in the window's budget, and how the POST that answered
went, its cookies' context and its reach), the tab shown with its
current document and its layout, and recently left tabs theirs while
the page root has room; and the window's cookies (below) and the sites
blocking is off for ("Blocking"). Closing the window releases this
state. Tab addresses can be saved under "Session restoration" below.
What td-web keeps between runs is its profile, written under the
account's own home and never in the login user's; the only other file
it writes is one the person saves into Downloads (§5, "Saving"), which
is the human's, not td-web's state. No cache is kept on disk.

**The profile.** One td-kv store (`td-kv/src/lib.rs`: an append-only,
fsynced log under an exclusive lock, its live entries held in memory),
as td-mail's and td-news's are, at `td-web/profile.tdkv` under the
data directory (`XDG_DATA_HOME`, else `HOME/.local/share`), which in
the jail is the account's own (§3). `profile.rs` holds it:

- **One td-web at a time.** td-kv's lock refuses a second process; a
  td-web that finds the profile held, or has no absolute data
  directory, runs on keeping nothing between runs, and its status row
  says so once at startup (`nothing is kept between runs: ...`).
- **Versioned.** A `meta` table holds `version`, `4`. A new store is
  stamped with it. Version 3 retains its data. All earlier versions
  start with an empty `session` table and restoration off.
  Version 2 retains its rows and gains the `indexed`
  table on first use. Version 1 is upgraded at startup under "Cookies",
  "Kept between runs". A store of any other version, or one holding
  tables but no version, is not used and is left as it is (td-kv
  opening it cuts a torn tail, as it does any): a later format migrates
  its own predecessor, and an earlier td-web never writes over a later
  one's entries.
- **Bounded.** At most `BUDGET` (4,608 KiB) of entries, as td-kv counts
  one (its table's name, key and value and 13 bytes of framing), and
  `MAX_ROWS` (5,120) entries; a file past `MAX_FILE` (16 MiB) is not
  read, one of exactly that size is. td-kv rewrites its log once it is
  past twice its live entries, so a file td-web writes stays under
  three times `BUDGET` and one commit. A profile past any of these is
  not used and is otherwise left as it is. In memory td-kv's tables are
  std heap, outside td-alloc: §10's "The jail" counts them as a fixed
  term, which holds for a profile td-web wrote. td-kv replays a file
  whole before `MAX_ROWS` and `BUDGET` can be checked, so a file of
  `MAX_FILE` that another writer filled with tiny entries could cost
  several times the term before it is refused; only td-web writes the
  account's data directory (§3), and `MAX_FILE` is what bounds such a
  file.
- **Stores beside it.** Bookmarks, persistent cookies and history have
  td-kv stores beside the profile in `bookmarks.tdkv`, `cookies.tdkv`
  and `history.tdkv`, one table and a `meta` with the version `1` each,
  opened, bounded, repaired, set aside when damaged and rewritten as the
  profile is. Each has its own space and a change to one
  writes and rewrites only its own log: a change appends, and td-kv
  rewrites a log once it is past twice its live entries and 1 MiB, or when
  a rewrite is owed. `Profile::of` leads to a table's store.
  `bookmarks`: 20,000 rows and 8 MiB (`OWN_BOOKMARKS`), several times what
  a heavy keeper has; `cookies`: as many rows and bytes as the jar holds
  (`OWN_COOKIES`), so that a cookie in the jar has room there. td-kv keeps
  them in memory, which is what these bounds protect (§10, "The jail").
  See "History" for the history store's limits and migration.
- **Rows moved.** Bookmarks and cookies in the profile, where td-web kept
  them before, move at the start: one commit puts them in their store, a
  second takes them, and by a rewrite their bytes, out of the profile. A
  crash between leaves both, and the next start moves only what the store
  has not: a bookmark by its URL, under an id of its own, and a cookie by
  its key, where the profile's takes the place of the store's: none is
  written there while the store is open, so it is the newer. A start after a
  rollback does the same for what the older td-web kept meanwhile; it leaves
  the stores alone. Cookies past the room of their store send away its
  least, as the jar evicts, so that none stays behind and a site's cookies
  are in one file. A store that cannot be
  opened is left as it is, its table is kept in the profile for the run
  within the profile's smaller share, and the status row says so.
- **Cookies forgotten beside their store.** `cookies.tdkv` names in its
  `meta`, in the row `of`, the number of the profile's row `filed` ("Site
  files") it was written under. Every forgetting of all cookies, by this
  td-web or an older one, leaves another number in the profile's file, in
  the commit that clears its rows there. A start clears a store that names
  another number than the profile, or none, in the commit that names the
  profile's, before anything reads it, and only then moves rows into it. So
  what is forgotten stays so after a rollback, a crash between the two
  files, a disk that refuses the second, or while `cookies.tdkv` could not
  be opened; for the last the window says that the rest goes at a later
  start. A site's cookies forgotten then cannot be named to the store, which
  is emptied of all. A profile begun anew after a damaged one begins its
  number by the clock and names no store's: its cookies go with it. Within a
  run, a write to a store of another number first clears it, and then puts
  what the jar holds since: a row that a script has set again, and not yet
  written, is as old as the others. What this does not reach is one site's
  cookies forgotten in a td-web without `filed`'s number, which shows none
  of this store's.
- **Damage.** A crash's torn tail td-kv repairs itself. A file it
  cannot read otherwise is renamed to `profile.tdkv.damaged`, replacing
  any set aside before, never removed, since what it holds is the
  person's, and a new profile begun; the status row says so.
- **At rest.** The profile is plain bytes on the disk, as td-mail's and
  td-news's stores are: td-web adds no encryption of its own and holds
  no key. The disk layer is what protects it, the whole td volume
  under LUKS2 when the machine was installed encrypted
  (td-install/ENCRYPTION.md, "Scope"); on an unencrypted install
  anyone who reads the disk reads it. Within the running system the
  account's home is td-web's alone (§3). td-kv's log is append-only: a
  removed entry stays in the file until td-kv rewrites the log, which
  it does once the log is past twice its live entries and 1 MiB, and
  which td-web asks for when the person forgets what a table holds or
  lets a bookmark go, and when a site expires a cookie the profile
  held ("Cookies", "Kept between runs"; "Rewrites owed", below). A
  rewrite renames a new file into place; the disk blocks the old one
  held are freed, not overwritten (btrfs copies on write), so what was
  removed stays on the disk until reused, and only the disk layer's
  encryption keeps it from a reader of the disk. A profile set aside as damaged is the
  person's file, never read or written by td-web again, forgetting
  included: it may hold what was forgotten since, until the person
  removes it.
- **Rewrites owed.** A write that asks for a rewrite marks it owed in
  the same commit (`meta`'s `rewrite`), so the removal and the mark
  are durable together. Each mark is a generation of its own, and a
  rewrite takes away only the mark it found before it began, so one a
  commit put meanwhile stays owed. The person's forgetting, and a
  bookmark let go, rewrites at once. A site's logout rewrites at most
  once in `REWRITE_INTERVAL` (60 seconds) of the run, so no site can
  make each answer rewrite the whole profile. A rewrite asked sooner,
  or one the disk refused, stays owed: the first commit after the
  interval makes it, and so does the next startup, so a crash between
  a commit and its rewrite leaves what was removed in the file no
  further than the next start.

The control seam's `profile` field (§8, "Driving") is `kept` and the
bytes the profile holds, or why none is kept: `none`, `no-directory`,
`locked`, `too-large`, `version`, `unreadable`, `no-memory` or
`private` (a window started private).

Each table beside `meta` has its share of the bounds, the shares and
all that `meta` may hold within `BUDGET` and `MAX_ROWS` (a test holds the
sum),
so a profile td-web wrote always opens again: `cookies`, 1,000 rows and
768 KiB ("Cookies", "Kept between runs"), `history`, 1,000 rows and
512 KiB left by older versions ("History"), `indexed`, 128 rows and 1 MiB, which td-web only
empties ("Site files"),
`bookmarks`, 1,000 rows and 252 KiB ("Bookmarks"; these and the cookies
stand here only while their own store does not open), `search`, one
row and 128 bytes ("Address search"), and `zoom`, one
row and 3 KiB (§8, "Page zoom"), and `session`, 1,001 rows and 2 MiB
("Session restoration"). A write to a table is one
td-kv commit, fitted to its share before it is made, its oldest rows
let go first for cookies and history. Bookmarks refuse
a write that would require eviction.

**Cookies.** td-web keeps a cookie jar, `cookies.rs`, as RFC 6265bis
specifies one, with the four decisions the user took:

- **Domain is clamped to the host.** td has no public suffix list, so
  it cannot tell a site (`example.co.uk`) from a suffix (`co.uk`,
  `github.io`). A `Domain` attribute the setting host is within keeps
  the cookie, host-only for that host, as if it named none; one the
  host is not within ignores the cookie, as 6265bis does. So no suffix
  ever holds a cookie, and a site keeps its own login; a parent
  domain's cookie meant for a sibling host, as some single sign-on
  sends, does not reach it. A pinned public suffix list, as reviewed
  upstream data (TRUST.md, "Pinned upstream data"), would let a parent
  domain's cookie reach its hosts; it is later, and its own amendment.
- **Persistent cookies outlive the run.** A cookie with `Expires` or
  `Max-Age` is mirrored into the profile (§6, "The profile") and kept
  again when td-web next starts, unless it has expired by then; a
  session cookie, one with neither, stays in memory and ends with the
  run. They are plain bytes on the disk under the disk layer's
  protection alone ("The profile", "At rest").
- **No third-party cookies.** Navigations carry the jar's cookies, and
  so do subresources of the page's own site; a subresource of another
  site sends none and keeps none of its `set-cookie`. A page's script
  reads and writes only the page's site's cookies, and its requests to
  another origin send and keep none, so a third party's cookie serves
  nothing in td-web, script or not.
- **One key forgets them all.** `Ctrl+Shift+Delete` (Firefox's clearing
  key) empties the jar wherever the focus is, its places kept, and the
  profile's cookies with it, and the
  status row says how many cookies went ("forgot 3 cookies", or "no
  cookies to forget", the expired not counted); a jar a panicked fetch
  poisoned is emptied too and still sends and keeps nothing. A fetch
  already out may still keep what its answer sets. Clearing one site's
  cookies is later.

The jar reads a `set-cookie` value as 6265bis §5.6 does and keeps it as
§5.7 does: a name and value of at most 4096 bytes together, neither
holding a tab, which the fetch service refuses in a head line; an
attribute value past 1024 bytes ignored, and a cookie whose host or
default path is longer; the last `Domain` winning, an empty one
leaving the cookie host-only; `Expires` by §5.1.1's cookie date, a
two-digit year read as 1970 to 2069 and a year before 1601, a field
out of range or a date that does not exist ignored; `Max-Age` winning
over it, and either reaching no further than 400 days; `Path` by
§5.1.4, its default the request's path to its last `/`; `Secure`, set
only from `https`, sent only to it, and an `http` answer leaving an
unexpired Secure cookie of the name alone; `SameSite` `Strict`, `Lax`
or `None`, another or none read as `Lax`, `None` kept only `Secure`,
as browsers keep it; and the `__Secure-` and `__Host-` prefixes in any
case, a nameless value taking neither, and `__Host-` asking `Path=/`
written and no `Domain`, an empty one neither, which is stricter than
6265bis. The jar keeps `HttpOnly` on session and persistent cookies.

Each script-enabled document gets the navigation's jar,
including the separate private jar when private. Its final scheme,
host and request path fix the scope, independently of the HTML base.
The `document.cookie` getter uses the same-site header algorithm
below, skipping `HttpOnly` before applying the size limit. The setter
takes one UTF-8 line up to 8,176 bytes (`MAX_WRITE`), ignores longer lines,
and applies the same parser and bounds via 6265bis's non-HTTP path.
An `HttpOnly` attribute disallows the write. An existing, unexpired
`HttpOnly` cookie of the same name, domain and path cannot be replaced
or expired by script. See td-js/DESIGN.md, "Cookies".

A `cookie` header lists the cookies a request matches,
longer paths first, then the earlier created. Its value and the
`document.cookie` getter each fit 48 KiB (`MAX_HEADER`), enough
for eleven maximum-size cookies or 180 pairs of 270 bytes each
with their separators. Both skip a pair that would exceed the
limit and still include a later one that fits. Which requests send
`Strict` cookies is below. The jar allows 180 cookies a site (a
site being its host until a public suffix list), as many as other browsers
let a site have, 6,000 in all, twice what they do, and a
6 MiB term the window gives it, of which the jar keeps one cookie's
most (6 KiB) spare. Its places, one past 6,000, and as many hashes by which
an owed write finds its rows, are taken from the
term when the jar is made, so keeping a cookie never grows them. As
6265bis §5.7 orders it, a cookie is kept first and the excess removed
after: the expired, then the site's past its 180, then those of the hosts
of one name past a fifth of the jar's number or term, then the jar's past
6,000 or its spare, at each the least recently used non-Secure cookie
before any Secure one. So an `http` answer evicts no Secure cookie
while a non-Secure one, its own included, would do, and a site at its
180 makes room from its own. A name is a host's last two labels, or an
address (`origins::name_of`): whoever sets cookies from any number of
hosts of one name sends away only that name's. All names under a suffix
as `co.uk` share its fifth. No page is told what was evicted, and
`document.cookie` is charged as for a full jar, since a charge by the
cookies held would count other sites'. The time it takes is not evened
out: it still grows, by microseconds, with the jar. The spare is
what lets a cookie's text be
reserved before any cookie is evicted for it: a reservation refused is
returned with the jar as it was, and a header refused is sent empty,
no cookie marked used.

A navigation, each of its redirect hops, and a save's fetch send the
jar's cookies and keep every `set-cookie` of every answer, a
redirect's included. A subresource, a sheet or a picture, does so
only while its hops stay on its page's site (its scheme and host): a
hop to another site, and every hop after it even back on the page's
site, sends none and keeps none, so another site's sheet or picture
neither reads nor sets a cookie, nor learns one by redirecting to the
page's site. On a page with script the first hop to another origin
does as much, whatever its site ("Page scripts"). A sheet so had from
another site is foreign, and so is
every sheet it imports, at any depth and through a `data:` sheet:
those send and keep none either, of the page's site though they are,
since another site chose them (the importer is a request's initiator,
as Fetch has it). For the same reason a background picture or font
any foreign sheet names, a `data:` sheet among those, is fetched as
another site's, sending and keeping none, of the page's site though
it is; one a `style` element or attribute, or a sheet of the page's
own, names is the page's own ("Background pictures", "Web fonts"). A
`data:` URL asks nothing. Once a navigation, a save or a subresource
is stopped, or overtaken, it asks no more hops and keeps no answer's
cookies. A request sends `Strict` cookies when the person chose it or
the target's own site led to it, a site being a scheme and a host, as
HTML's same site is: an address typed, or given on the command line
or the control seam (§8), a reload, a history step and `Ctrl+S` are the
person's choice. An unedited link or picture followed from a page of
the target's site and the page's own site's subresources are that
site's. A script-edited link even to the same site, a link from
another site's page or from td-web's own, a link another
program hands td-web through the portal (§7), which may be a mail's or
an untrusted application's, a redirect hop to another site than the
hop before it, and any hop after that one, send `Lax` and `None` ones
but no `Strict`. Save link sends the same cookies as following the link.
Streaming downloads handle cookies on receipt of each response head.
A form's POST so led, its first hop or one a `307` or
`308` sends again, sends the `None` ones alone (`Context::CrossSitePost`):
no `Lax` or unstated cookie rides another site's request to change this
one's state; the GET a `303`, `301` or `302` makes of it is a
cross-site navigation as before. A history step or reload that sends a
form again is asked first (§10, "Form controls"), and goes as the POST
that answered went (`fetch::Resent`): in its cookies' context, its first
hop asked `public` if that one was; the person's `Enter` makes no
cross-site POST same-site, nor lets one reach the local network.
Each fetch's header is reserved at its most
from a term of `HEADERS`, one for each of `FETCHES` at once (the
window's `MAX_WORKERS` navigations, `MAX_SAVES` saves and `MAX_SUBRESOURCES`
subresources, each holding its slot while it fetches); a fetch past
them sends none but still keeps what it is set. The window gives the jar
and the header term independent reservation allowances. Each follows its
budget across fetch threads. A fetch that panics holding the jar leaves it sending
and keeping nothing more for the session, its state not to be trusted.

**Kept between runs.** The `cookies` table mirrors the jar's
persistent cookies, one row each: its key the domain's and the path's
lengths in two bytes each, the domain, the path and the name; its value
when it expires and its creation in eight bytes each, a byte of flags
(`Secure`, then `SameSite` in two bits, then one for a cookie without
`HttpOnly`) and the value's text. That bit is clear in every
valid version 1 row. Upgrading the profile therefore protects all
those cookies as `HttpOnly`, including those set without that
attribute, until the site replaces them. A version 1 row with a
missing flags byte or reserved bits is removed in the same commit as
the version change, after the profile passes its size checks
(td-js/DESIGN.md, "Cookies"). While the jar keeps an answer's
`set-cookie` lines it tells the profile of each
cookie it keeps and each it removes, expired, evicted or expired by its
site, and the answer's changes are one td-kv commit: a persistent cookie
kept is put, a cookie gone, or replaced by a session cookie of its
name, domain and path, removed, and a removal of a row the table does
not hold writes nothing. A fetch's thread makes that commit under the
jar's lock, so the jar and its mirror change in one order. Rows expired
since they were written are removed at the next answer's commit, or at
startup.

Script reads and writes take the same jar lock. They check for
cancellation while waiting and once more after taking
it. The lock is released before returning to JavaScript. The script
budget pays for the scope and one reusable `MAX_HEADER` buffer.
Script changes take effect in memory
immediately. At the end of the initial script queue or a later task,
including on termination, the renderer reconciles persistent changes
with the profile in at most one commit. It takes the jar lock again,
removes stale rows and puts only persistent cookies still marked
as script edits. Intervening HTTP writes, evictions and clears
supersede those edits. Only explicit expiry of a cookie already held
on disk asks for a logout rewrite. A private jar has no profile.

The table's store has room for what the jar holds ("The profile", "Stores
beside it"); when it did not open, the profile's file keeps 1,000 rows and
768 KiB, its
share of the profile (`profile::COOKIES`). Past either, the commit lets
rows go in the jar's own order of eviction, every non-Secure row before
any Secure one and then the earliest created, so another site's flood
of cookies cannot take a login's Secure row; it never lets go a row the
commit itself puts, new or again, and the jar keeps those let go for
the session. A commit refused, by the disk or past those bounds, keeps
nothing new between runs and changes nothing in the jar; the status row
says so once a run (`some cookies are kept for this run only: ...`),
and the next answer or script commit retries the write. Rows the jar
no longer holds go. A cookie omitted to fit the profile stays marked
in memory and is never proposed again until replaced. An unchanged
row stays available for eviction during recovery. Script edits still
in progress wait for the task's own commit.

At startup, before any request, the jar takes the profile's rows in key
order, each keeping its expiry, attributes and creation, so the order a
`cookie` header sends them in survives, and the jar's clock goes on past
the latest; a row expired since, malformed, or past the jar's room, is
not kept and is removed.

`Ctrl+Shift+Delete` empties the table with the jar, and then has td-kv
rewrite the log (`Store::compact`) so the forgotten values leave the
file at once. A commit in which a site expired a cookie the table held
before that answer, as a logout does, owes a rewrite, made at most once
in `REWRITE_INTERVAL` ("The profile", "Rewrites owed"); a cookie an
answer sets and expires again is no logout, its value never written.
Any other removal, an eviction or a cookie replaced, leaves its old
value in the log until td-kv's next rewrite, once the log is past twice
its live entries and 1 MiB, or the next rewrite owed ("The profile",
"At rest"). The status row says when the profile refused to forget
(`the cookies are forgotten for this run, but the profile refused to
forget them; tried again`), and the next answer's commit tries again;
and when it forgot them but the disk refused the rewrite (`the cookies
are forgotten, but their bytes stay in the profile's file until a
rewrite the disk refused; tried again`), which stays owed. The row's
bytes td-web writes are zeroed on its stack once
written, behind `black_box` so the stores stand; td-kv's own copies are
not.

**Storage.** The window grants script-enabled documents
Web Storage and the IndexedDB subset (td-js-web/DESIGN.md,
"Web Storage" and "IndexedDB"). The origin is the
final reply URL's origin. Neither the document base nor the URL that
started a redirect determines it. `localStorage` lasts the run and
is shared across the window's tabs by origin. `sessionStorage` is per
tab and origin, retained on reload, navigation and parking even when
the page gives way. Closing a tab revokes its grants. Opening a closed
tab again starts with empty session storage. IndexedDB shares that
origin. In ordinary browsing with a profile it persists between runs
("Site files"). Private browsing and runs without a profile keep
databases in memory.

Changing mode closes every tab for storage too. Entering private mode
sets aside the ordinary backend and starts a fresh one. Leaving drops
the private one and restores the ordinary local data.
`Ctrl+Shift+Delete` forgets every origin's storage with the cookies,
including the ordinary backend set aside while private, and removes
every site file. Both backends refuse new tasks during this operation. An
old task taking the store of site files checks for clearing under the
same lock.

Each backend is created on demand under a 40 MiB child of `PAGES`
(§10, "Memory"), including its table capacity and the window's tab
tokens. An origin has at most 5 MiB of UTF-16 keys and values across
its local and session areas together, and 8 MiB of databases beside
them. Databases that have a site file are held here only for speed: past
half the budget, those of every origin but the running one are let go
and read again when used. The budget holds old and new values during
replacement. A storage refusal at script startup takes the ordinary
script-off fallback.

**Site files.** `src/origins.rs` keeps each origin's databases in a file
of its own in `sites/` beside the profile, named by the SHA-256 of the
serialized origin, mode and place as the profile's. The file holds a
magic with its format, when the origin was last used and on how many
days, with a check of its own, the origin, and the image td-js-web
reads and writes. It is replaced whole, by a synced file renamed over
it and a sync of the directory, so a reader and a crash find one image or
the other. A later format's file is counted, and neither read nor
replaced nor let go. A start removes files cut short, within their magic
too, and what a crash
left half made.

A commit is taken in memory, read back from there at once, and written
two seconds after the first one not yet on the disk, by one thread that
ends when nothing waits; closing the window writes what waits. A page
that commits often so costs one sync in two seconds, also while one of its
commits is being written. A crash or a power
cut may take back an origin's commits of the last two seconds (and of the
write under way), never part of one. The browser's own memory for images
waiting is bounded; a commit past it pays for writing them out.

What each bound protects, and what a hostile page can do with it:

- One origin has at most 8 MiB (`DATABASE_BYTES`, td-js-web/DESIGN.md,
  "IndexedDB"), since each commit writes its image whole.
- All files together take a twentieth of the file system, and at most
  half of what they and the free space are: no number of sites fills the
  disk. A file counts as a ten-thousandth of the share at least, so the
  number of files is bounded with their bytes.
- The origins of one name, a host's last two labels or an address whole,
  take a fifth of the share. A name past it makes room among its own
  origins, so no name pushes out the others' data with subdomains or
  ports. Without a public suffix list, all names under one such as
  `co.uk` share a fifth. A person with several registered names has
  several fifths and can push out what is used least: for that the days
  of use count, below.
- Nothing goes for a write before that write is on the disk: a site's
  refused or failed write costs no other site anything. What waits in
  memory is counted apart from what is on the disk: it takes none of the
  share yet, is no space of the disk's, and is let go for no other. By it
  the files may pass their share until it is written.
- What goes for room is a whole origin, never part of one, never one a
  tab has open (the origin of each tab's latest page), and never the write
  that asks. First goes the one whose last use, a day added for each day
  it was used on up to sixty, is longest ago: what sites seen once,
  moments ago, have stored goes before that of a site used on many days. A
  time ahead of the clock counts as now, and a clock set back adds no day.
- When only open origins are left, the files may pass the share, up to
  twice it, but never half of what they and the free space are: that
  bounds their sum, so many writes take no more than one could.
- A refusal is a `QuotaExceededError`. It depends on the origin's own
  bound, on its own name's origins, or on a disk that is full, so a page
  learns nothing of other sites from it; that another origin was let go
  is not told. There is no `navigator.storage`: an estimate would have to
  answer from the origin's own bound. How long an answer takes is not
  evened out: it waits where another site's image is being written.

The status row says a refusal once, with what to do: past the origin's
bound or the name's, to clear site data in `Ctrl+I`; for the disk, to make
room. A disk that refuses a write is asked for no other, and tried again
after a minute, the refused one last; what waits stays in memory meanwhile
and new commits are refused. Said again only once the disk has taken a
write in between, or the site was cleared.

Forgetting is said to be done only when the files are gone and their
directory is synced. It waits for a write of the same origin that is on its
way, and removes what that, or one the disk refused, left half made. A
page's own `deleteDatabase` that the disk refuses answers with an error,
the databases as they were. What the person clears is gone from the window
at once; a file that the disk does not remove, or the files of a store that
could not be opened, get a row `forget` in `meta`, with the origin's key
behind it when one site was cleared, that holds the time up to which files
are forgotten. The status row says that it is tried again at the next
start, which removes the files last written up to that time before anything
reads them, and the row once none is left. A file made meanwhile is made
younger than the row, or refused where the clock was set back past it. At
most eight sites (`MARKS`) are owed so, one for all beside them; past that,
or when the disk refuses the row too, the window says that the data may
return, and the row for all goes with the next commit the disk takes. An
older td-web leaves the rows alone.

**Forgetting in steps.** Cookies and older rows are in the profile's file and
databases in files, and no commit covers both. So the first step of
forgetting all says the whole: one commit clears the rows, gives `filed`
another number and puts the row `forget` for all files written until then.
Then `cookies.tdkv` is cleared and names that number, the files go one by
one, their directory is synced, and a last commit takes the rows `forget`
out. The sites' store is held from before the mark
until after the files, so no page's write comes between. Stopped after the
first commit, at any step, the next start ends it before anything reads;
stopped before it, all is as it was. What the disk may refuse:

- The first commit: the rest is tried all the same, and the window says that
  the data may return. The next answer that sets a cookie clears every row
  again, also one whose cookie a script has set anew and not yet written,
  and no row but what the jar holds since is put.
- The cookies' store: it names the old number still, and is cleared by the
  next answer that sets a cookie, or by the next start.
- A file: `forget` stays, for the next start.
- The last commit: `forget` stays, and says nothing of what is written
  later, which is made younger.
- Both the mark and a file: the next commit the disk takes, of whatever,
  carries the mark.
- At a start, the note of what an older td-web forgot: no file is opened in
  that run, and whatever writes `filed` in it puts `forget` for all in the
  same commit, since `filed` would hide that forgetting.

A mark, for one site or for all, reaches to the present, or to the time of
a file it is about where a clock that was ahead wrote it. That is taken
before the first file goes: a power cut may undo a removal whose directory
was not synced, and the file is back with its own time.

One host's cookies are one commit, in the one store that holds them. One
site's databases are one file, or one commit where that holds a row an
older td-web left and the mark. `src/tests/forgotten.rs` tests all of it as a
table: it takes the profile's directory before every step, refuses each
step alone, with all until the answer and with all after it, and opens what
is left with a willing disk, also with every removal that was not synced
undone, as a power cut may.

A profile whose `indexed` table holds rows, as td-web kept databases before
they had files, is carried over at the start: each row into its file,
synced, and only then all rows out of the profile and its log. A crash at
any step leaves the rows for the next start. Where a file exists it stays:
rows beside one were written by an older td-web run after it, and carry no
time that would say they are newer. An older td-web, run after a rollback,
leaves `sites/` alone and finds an empty table but for a mark, the row
`filed`. Its `Ctrl+Shift+Delete` clears that with the table, and a start
that finds the mark gone there, but still in `meta`, removes every site
file, so what was forgotten there does not come back. The mark holds a
number, the same in both, at first the clock's. Every forgetting of all
cookies, and of a site's where their own store is not open, raises it in
its own commit, as does the start that finds the mark gone. The cookies'
own store, naming another number, holds what is forgotten and is cleared
before it is read ("Stores beside it").
When the directory cannot be made or a row not carried, the rows stay,
databases last for the run, and the window says so.

**Settings.** `Ctrl+,` or Settings in the browser menu opens a panel
for site information, the search provider, tab recovery, private
browsing, bookmark import and export, and downloads. The panel names
the current privacy mode and startup script policy.

**Site information.** `Ctrl+I` or Site information in the menu shows
the final origin, the JavaScript choice for its scheme and host, the
blocking choice for its host and the scripts that did not run ("Scripts
not run"). Both controls use the shortcut paths,
including their reload and the global `--no-script` restriction.
Clearing site storage needs a separate confirmation with Cancel
selected. It forgets local and session storage and IndexedDB for that
exact origin across the active mode's tabs. It keeps cookies, other
origins and the inactive mode. It does not revoke future writes.

A separate Clear cookies confirmation removes the active mode's cookies
for this exact host across ports, paths and schemes. It leaves subdomains,
other hosts and storage alone. With the jar locked, remove the matching
profile rows and request a rewrite before clearing live cookies. A refused
commit leaves both copies alone. Future responses can set new cookies.

The window takes the store of site files before queuing a single origin on
the active backend, and removes the file and any older row before it lets
go. An earlier task using that store
checks the pending origin before database access. A second clear while
one is queued reports busy. The next backend access drains the request,
or clears everything if a global clear intervened. A site file the disk
does not delete is said so and tried again at the next start ("Site
files"). Failure to delete a
durable image warns that saved data can return.

Only the render thread takes the backend lock. The window marks the
tab closed or the backend due for clearing atomically and posts a
cleanup on the render lane. The renderer also checks for both before
every new grant or task. A task already running can finish before the
clear. A closed tab cannot start another task. Old jobs keep their
tab's identity alive, so reuse of a renderer slot or a position on the
strip cannot give them a new tab's data.

**History response cache.** Back and Forward can reuse a fresh public
HTTPS document in an ordinary window. Never consult this cache for
a typed address, Reload, a save, a redirect hop or a script request.
Require the identical URL, network reach and first-hop cookie context,
a jar header buffer and no outgoing cookies at both requests. Apply
blocking before lookup. Only a 200 with explicit public and max-age
qualifies. Account for Age, Date and elapsed time, capping reuse at
five minutes. Reject ambiguous directives, Vary, Set-Cookie, attachments,
ranges and authentication challenges. If present, Content-Length must
match the held bytes. Parse and admit scripts again.
The page root covers eight slots with a shared 4 MiB limit, 1 MiB per
response including headers. Evict older responses to make room. Drop
the cache under page pressure, on a form POST, adoption of a background
job, clearing cookies or history, changing blocking or switching modes.
A navigation redirect hop or mutating script request invalidates earlier
entries across the session. Both monotonic and wall time limit reuse so
a suspended window cannot extend freshness. It never enters the profile.

**History.** The profile's `history` table (`history.rs`) keeps each
page visited: its URL (origin, path and query, no fragment, at most
the browser's `MAX_URL`, 64 KiB) as the key, and its last visit in
seconds since the epoch (eight bytes), how many visits (four) and its
title, cut at a character within `MAX_TITLE` (256 bytes), as the value.
The query is kept as it was sent: a search's terms, or a token a site
put in a link, are in the history as in the address row. A visit is
recorded when a page arrives, by any navigation, reload or history
step, whose answer a site gave with a 2xx status: an error page of
td-web's own, a failed fetch and a 4xx or 5xx answer are not recorded,
nor is a page's source (§8, "Source") or an automatic refresh.
A visit again counts one more and takes the latest title and time.
The window thread appends a single td-kv transaction and waits for
`fdatasync` as the page arrives. The log contains one put and any
evictions, with the occasional compaction described under "The profile".
A window index holds one copy of each row in last-visit order, with
the URL breaking ties. Count bytes there, so a write need look up only
its previous visit and the victims. Reserve room first and publish the
index changes only on a successful commit. A visit normally appends.
A revisit or eviction shifts entries in memory.

The first start moves the old rows into `history.tdkv` before deleting
them from `profile.tdkv` and requesting its rewrite. After a crash or
rollback, each URL keeps the newer timestamp, preferring the separate
store on a tie. Trim the merged set in one pass. An older td-web still
opens the version 4 profile and sees only visits made there since the
move. Clearing history in that older release cannot erase the separate
store. If opening it or completing the move fails, leave history
unavailable for this run, report it and retry next start.

**History limits.** Keep up to 50,000 visits and 8 MiB
(`profile::OWN_HISTORY`). The binding limit is the window's memory.
These are ranges of medians from two runs of 11 trials each of
`history_scale_measure` in the
td-web test profile on x86-64, with synthetic URLs and titles (112
bytes together with the time and count), no bookmarks and a local
temporary file. Query time covers the first 256 rows for a six-byte
miss. Write time covers one new visit to an already full store,
including eviction, the append, sync and index update. The index column
counts its charged bytes. The last column includes td-kv's two live
states at 128 bytes of overhead per row, the table's byte limit twice,
and the maximum log record at open (four times the byte limit). Replay
ends before the index is allocated.

| Rows | Table | Query | Write | Index | Open reservation |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 2 MiB | 0.82–1.28 ms | 0.03–0.08 ms | 1.68 MB | 14.4 MiB |
| 50,000 | 8 MiB | 0.82–0.95 ms | 0.16–0.28 ms | 8.40 MB | 60.2 MiB |
| 100,000 | 16 MiB | 0.82–1.32 ms | 0.34–0.50 ms | 16.80 MB | 120.4 MiB |
| 200,000 | 32 MiB | 0.84–1.28 ms | 0.88–1.60 ms | 33.60 MB | 240.8 MiB |

Reserve history within the existing 320 MiB page root (§10). Even
its opening peak should leave room for the 200 MiB picture term.
50,000 is the largest size tested that does. For a responsive edit
the first batch should complete in one display frame. The opt-in
measurement checks a median below 16 ms. The ordinary suite checks
that even a miss on a full table reads just one batch on the edit.

At the row limit alone replace the least recent visit. To reclaim
bytes, drop the least recently visited first. A new address over
td-url's ordinary 2,048 bytes can reclaim bytes only from other
addresses over that size. If that would not suffice, leave every
prior row intact. When a long visit cannot be saved, the status row says
so without showing the address, unless another message takes precedence.

In the `Ctrl+Alt+H` picker (§8), remove a page, its exact host across
schemes and ports, or the last hour. A row aggregates all visits to its
URL, so the time test takes the row's last visit and removes that whole
row. These operations leave the saved tab list alone.
`Ctrl+Shift+Backspace` clears the restart list first, then forgets the
whole history. If the first commit fails, leave both intact. If only
the second fails, visits remain but restoration is already off.
Every explicit removal asks td-kv to rewrite the affected logs so the
URLs and titles leave the files ("The profile", "At rest"). Report a
refusal or a rewrite that stays owed ("Rewrites owed"). The window
keeps its back and forward steps (§8) separately in memory.

**Session restoration.** The browser menu's Restore on launch opts
in to saving ordinary HTTP and HTTPS addresses. Every five seconds
at a window poll and on a clean exit, compare the eligible tabs with
the saved list. Commit a changed list in one transaction. If the
process ends unexpectedly the next launch uses the last committed
list, so edits since that checkpoint can be lost. The
profile's `session` table holds at most 1,001 rows and 2 MiB, including
the preference, keys and record framing. Only changed rows are written.
The `on` row with value `1` enables the feature. A tab's key holds its
position, in one byte and past 32 tabs in two, and flags for pin, active,
cross-site and public-only requests. Its value holds the URL including
query and fragment, up to 64 KiB. Reserve room
first for every address of at most 2,048 bytes, then for longer addresses
in tab order. Skip any that do not fit, continue with later tabs and
keep the original positions and flags of the saved tabs. Remove
obsolete rows in the same transaction. The status row reports an
incomplete checkpoint and the window retries on its next checkpoint.
The plan and a single reusable buffer as large as the longest selected
address use the window budget. If either allocation fails, leave the
old snapshot intact.
Source views, internal pages, forms' POST answers, known
streaming download offers (even expired or consumed), blank tabs,
closed tabs and back and forward steps are skipped. A reader
view saves the original address. No page contents, form state or
session storage are saved here.

On launch, reload the active page and fetch the others only as their
tabs are shown. Save an eligible navigation in progress, including a
restoration stopped on its held entry. Keep the request's cookie
context and public-only restriction through restart. For a completed
page these are the final GET's, including redirect restrictions. A
failed GET keeps its initial request so an offline launch cannot
discard a tab. A failed POST never supplies a restart address. A valid
HTTP or HTTPS launch address gets its own tab after the saved ones, taking the last
place if all 1,000 were saved. A skipped active page opens a blank tab. An
older td-web, begun after a rollback, may also have a lower limit on
the length of each address or the number of tabs. It keeps a list
it cannot restore.
If the saved list cannot be read into the window budget, leave it
untouched. Choosing Disable restore or forgetting history turns off
restoration, clears these rows and requests a profile rewrite.
A private window neither restores nor saves tabs.

**Private windows.** `Ctrl+Shift+P` makes the window private, and again
not; `td-web --private` starts it private. A private window records no
history, and its cookies are a jar of its own, empty when it begins,
with no profile behind it, so it neither sends the window's cookies nor
keeps any into them, and none of its own, persistent or not, is ever
written; leaving it drops that jar and its cookies with it, and gives
the window its own jar back as it was. Each private jar takes the
window's one private term (§10, "The jail"): one a fetch still ending
holds shares it with the next, and entering is refused, said so, while
the term has no room. Entering and leaving stop the
navigation out, its answer dropped, and let the page shown go with
its pictures still to come, its held entry and its form's body, and the
back and forward steps; and they close every other tab and let the tabs
closed go, each with its history, its entry, its forms' bodies and a
page it kept (§8,
"Tabs"): the window shows one tab, on the blank page, and `Ctrl+Shift+T`
has none to open again, so nothing of one mode is shown, stepped back
to, sent again or recorded in the other, and every tab's fetches take
the jar of the mode it was opened in. `Ctrl+Shift+Delete` in a private window forgets both jars, the
private one and the window's own kept aside, and the profile's cookies
with them. It also clears both Web Storage backends. The window's
title ends ` - td-web (private)` while it is. A
window started private opens no profile at all, reads nothing of it and
takes none of its lock, and stays private: `Ctrl+Shift+P` there says
so. A save into Downloads (§5, "Saving") is the person's own file and
is made as in any window.

**Pages of td-web's own.** td-web shows lists it writes from its
profile as pages of its own: `pages.rs` writes their markup, every text
and attribute escaped (`&`, `<`, `>`, `"`), into one string of at most
td-page's `MAX_OWN_MARKUP` (1 MiB), reserved from the window's budget,
and td-page lays it as a page of its own (`pipeline::own_markup_page`,
td-page/DESIGN.md §4, "Pages of td-web's own"): the user agent's sheet
alone, no picture, no URL. Such a page is shown as a page arriving
would be: what loads is stopped, the page shown before it is a step
back (or, on the paper a page let go for a picture's room leaves, that
page's held entry), the forward steps go, and the list itself is no
step. The document is marked a list of td-web's own (`own_list`), and
that mark, not the missing URL, is what makes each link on it an
absolute URL the profile kept, followed as one the person typed
(`Context::SameSite` for its cookies): a list td-web wrote is no site
of the target's, and the person chose the address from it.

- **History** (`Ctrl+H`, seam action `history`) lists up to the 256
  most recently visited pages, newest first, named by title or URL,
  with their visit counts. Count older pages and any entry that would
  exceed 1 MiB in `N more not shown`. Continue past an oversized link.
  `Ctrl+Alt+H` searches all visits and `Ctrl+Shift+Backspace` forgets
  them. In private mode or without a history store the status row says
  `no history is kept`.
- **Bookmarks** (`Ctrl+Shift+O`, seam action `bookmarks`): by folder,
  those in none first under `No folder`, then the folders by name, each
  a heading and its links in the order added, named by their titles,
  else their URLs. As in History, count omitted entries and keep listing
  smaller ones that fit within 1 MiB. It names the keys that keep, file,
  import and export them.

**Bookmarks.** The `bookmarks` table (`bookmarks.rs`), in a store of its
own ("The profile", "Stores beside it"), keeps
the pages the person keeps: its key an id, eight bytes big endian, one
past the greatest kept, so the order added; its value the folder's
length (a byte) and name, at most `MAX_FOLDER` (64) bytes, cut at a
character, the title's length (two bytes) and text, at most `MAX_TITLE`
(256) bytes, a longer one cut at a character and ended with `…`, and
the URL in the remainder of the value. Both `Ctrl+D` and import accept
an `http` or `https` address within the browser's 64 KiB limit.
Read it as the browser reads a typed address (`crate::address::address`)
and keep its origin, path and query without a fragment. Thus
`HTTPS://Example.ORG/a#top` becomes `https://example.org/a`. Skip an
address already kept under that exact string. No bookmark holds a control
character or one of Unicode's bidirectional formatting characters
(U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069), which
could disguise what it names on a page or the status row: a URL holding
one is passed over, and a title or folder name holding one is not
kept, the bookmark named by its URL, or in the folder around it. The
table holds at most 20,000 rows and 8 MiB (`profile::OWN_BOOKMARKS`) and
lets nothing go to make room. An addition or filing past either bound
is refused. The status row says the bookmarks are full. An import
continues with later rows that may still fit.
Only the window's thread writes the table.

- `Ctrl+D` keeps the page shown (its URL without its fragment, its
  title) in no folder, or, if a bookmark keeps it, lets it go, td-kv's
  log rewritten so it leaves the file ("The profile", "Rewrites owed";
  the status row says when the disk refused that rewrite). `Ctrl+Shift+D`
  opens the folder row in the status row, its bookmark's folder
  selected, the page kept first if it was not: `Enter` files it in the
  folder typed, trimmed, none if empty, and `Escape` leaves it as it
  was. `Ctrl+D` with the folder row open closes it. Find an existing
  bookmark by its origin and path with query, so removing it or opening
  its folder row requires no copy of its address.
- `Ctrl+Shift+X` writes the bookmarks as a Netscape bookmarks file
  (`<!DOCTYPE NETSCAPE-Bookmark-file-1>`, UTF-8), those in no folder at
  the top and each folder an `<H3>` and its `<DL>`, text and attributes
  escaped, into the Downloads the human granted td-web, as a save is
  written (§5, "Saving"), under the first free one of
  `bookmarks.html`'s names; the file is made in the window's budget,
  as large as it needs and at most `MAX_EXPORT`, which the table's bound keeps it
  within. It is written, its `fsync` included, on the window's thread:
  one file the person asked for, so the window waits on
  the disk once, as a visit's commit does ("History"); a thread of its
  own would need a save's state of its own for no file larger.
- `Ctrl+Shift+I` asks td-portal's file chooser for one bookmarks file,
  as a form's file input does ("Form controls"), titled td-web's
  bookmarks, at most `MAX_IMPORT` (32 MiB, room for the icons some browsers
  write into it), read into the window's
  budget, on a thread of its own. Its bookmarks are read as browsers
  write the format: `<H3>` names the folder whose `<DL>` follows,
  `<A HREF>` is a bookmark of the list it is in, `</DL>` ends a list,
  folders within folders named by their path (`News / Local`), cut to
  `MAX_FOLDER`, at most 16 lists deep; the five named character
  references and numeric ones are decoded, in time linear in the file
  (a reference's `;` is looked for within 10 bytes of its `&`). A URL
  past `MAX_URL` once decoded is passed over, never cut; a title past
  its bound is cut as above. Once the row limit has caused a refusal,
  count remaining entries as skipped without parsing their addresses.
  Build the accepted rows in the window budget from one snapshot before
  td-kv's writer is taken, which is held only to put the rows: a fetch
  keeping cookies meanwhile waits on no reading. A URL kept already is
  found by its hash's place in a table of twice the rows in the window's
  budget, so a file of many duplicates costs no comparison with every
  row. Address decoding, parsing, canonical text and the reusable row
  buffer use the window budget. Allocation failure aborts the whole
  import. Commit the accepted rows together. The status row counts
  the bookmarks added and those passed over, including duplicates,
  invalid addresses and rows beyond the remaining space. A file that
  is not UTF-8 is refused.
- A window with no profile keeps no bookmarks, and one started private
  says so (`a window started private keeps no bookmarks`); a window
  made private later keeps them, as the person asks.

## 7. Other programs

Firefox remains `BROWSER` for td's applications and the OpenURI
target by default (`td-portal/src/open_uri.rs`). td-web is started from
its launcher card, as every service-account application is (it has no
`/bin` name); the program takes an optional URL argument, `td-web
[--private] [--no-script] [--control-socket PATH] [URL]`, which hosts and
tests use (the socket is §8's "Driving").

A program may ask for td-web link by link: `td-open --with web LINK`
sets the OpenURI request's `td.handler` option to `web`, and the portal
hands the link to td-web rather than Firefox (`applications/portals.md`,
OpenURI). td-web's side is its link intake (`links.rs`), which runs over
the portal intake td-busd's source keeps for applications (`portal_intake.rs`,
mounted by path; td-busd itself does not compile it), on only when
`WEB_LINKS_FROM=portal`, which the `web` application's manifest sets, so
td-web run on a host takes nothing from that host's bus. The intake
connects to the session bus on a thread of its own and takes
`org.td.web.p<pid>` under the `org.td.web.*` grant, else, held already,
`org.td.web.u<unique>` from the unique name the bus gave it, which the
bus never gives twice. The jail's pid namespace makes the first nearly
constant, so a same-uid process can hold it first; one that foresaw the
second too would keep the intake off, which the login user's own
processes can do to td-web in many ways. It serves `OpenURL(s)` at
`/org/td/web` on interface `org.td.web`, and nothing else. The portal
authenticates td-web by its broker credentials before calling; td-web in
turn takes a call only from the present owner of
`org.freedesktop.portal.Desktop`, which the broker reserves to
td-portal, asking the bus for that owner on each call, so neither
another application (which the broker would not route) nor the login
user's own unjailed processes (which it would) can hand td-web a link.
The link must be `http` or `https`, with no whitespace or control
character, within the portal's 8192-byte bound, as the portal admits
one; the window opens it as a typed address, which td-url encodes or
refuses further, replacing the page shown, which stays in history behind
it, but sends its cookies as another site's link does, never the
`Strict` ones (§6, "Cookies"). At most four links wait for the window,
and a fifth is refused as busy; up to four calls that arrive while the
intake asks the bus something wait in four inline slots and are answered
in arrival order. A fifth is refused as busy. The worker owns the
reservation allowance for its frame buffers, bus names and accepted
links. A frame larger than 64 KiB, which no portal call is, is read past
and dropped; a failure stops the intake, said once on stderr, and td-web
runs on. While the intake runs an idle window looks for links every
quarter second. A burst of traffic or a slow bus while the intake asks
who the portal is leaves that call refused, to be asked again, and the
intake running; the bus's late answer is passed over. Like Firefox,
td-web is found, not started: a link for a td-web that is not running
fails, and the caller is told so
(`applications/updates.md#flathub-applications`). td-web opens no file,
so `OpenFile` stays Firefox's.

**Opening in Firefox.** Only an explicit menu action (§8) asks the
portal to send one HTTP or HTTPS address to a running Firefox. In
the web package (`WEB_LINKS_FROM=portal`) a worker runs the packaged
`/app/bin/td-open --with firefox ADDRESS` with the private handoff
setting (`applications/updates.md`, "Opening links and attachments").
The worker checks and reaps the helper, stopping it after 40 seconds.
It reserves 8 MiB in the page root for its 512 KiB stack and the
helper's code and buffers. The jail grants stay the same.

On a host without the package the worker uses the same portal client
directly and reserves 1 MiB for its stack and buffers. The portal
exchange has 35 seconds. The window shows a timeout after 40 seconds
even if a host bus blocks in connect. No new worker starts until the
old one ends, and a late connection sends nothing. The status row
distinguishes success, a timeout and a refusal. The authenticated
web caller also learns when Firefox is closed. There is no fallback.

Only the address, including its fragment, leaves the window. Fragment
bytes outside printable ASCII, spaces, quotes, angle brackets and
backticks are percent-encoded, preserving existing escapes. The portal's
8192-byte limit and character rules apply. No cookies, form
body, files or referring address are passed. A POST result says that
the form will not be sent again. Private mode requires confirmation
before its first handoff and warns that Firefox keeps the address in
history. Changing modes forgets that confirmation and hides late
replies. A pending request still occupies its slot until it ends.
No script action or control socket input may activate a handoff or
its confirmation.

**Links to a terminal session.** `td-mux://HOST/SESSION`, or
`td-mux://HOST` for a login, is no page: td-web hands it to the portal's
OpenURI (`session_link.rs`), and the compositor asks the person on a card
of its own before a terminal opens (`td-compositor/DESIGN.md`, "Opening a
session from a link"). Only what the person does hands one over: a link in
the page followed by pointer or key, with any button or modifier and
whatever its `target`, or an address typed. A script-edited link,
a script, a form, a refresh, a redirect and a subresource never do, nor does a link the portal gave td-web
or an address on its command line, since another program can be behind both;
for those the scheme is one td-web does not open. What the control seam does
(§8, "Driving") is another program's too: its `open`, its keys and its
clicks are refused a session's link, a click that waited for the page's
scripts among them, and the status row says so. The page, its history and
its tab stay as they are, and the page learns nothing.

The text is held to td-mux's one grammar (`td-mux-core/src/link.rs`,
compiled by path) before it leaves, less the spaces and control characters
around it. Nothing else is put right: another case, an escape, a port or a
longer name is said not to be a session's address. `td-mux:8080` typed is
still a host and port. One is asked about at a time in a window, on a
thread of its own, for at most ninety seconds, since the card answers
within its own minute; another followed meanwhile says so. That thread
connects to the session bus itself, and a bus that does not accept can hold
it longer: the status row then says that the link still waits, no other is
handed over until the thread ends, and a connect that comes that late asks
nothing. Closing td-web takes the card with it. A yes and a no say nothing
in td-web, since the
terminal and the card do; a session the desktop did not open, because
another card was up or one was put away a moment before, says so in the
status row. td-web reads no ssh configuration and cannot tell whether the
person has the machine.

## 8. Window and keys

One td-ui window: an address row on top, the tab strip under it while
more than one tab is open ("Tabs" below), the page below, a status row
at the bottom. The status row says, first that applies: what the last
input made happen (a link not followed, a refusal, a copy), until the
next key, click, wheel turn or paste, and what a save did, once it
ends, until the same; a navigation icon's name and shortcut under
the pointer; what is loading, `loading styles of` a URL while
its page waits for its sheets and `loading pictures, K of M shown`
while its pictures come (§10, "Subresources"); that a save runs;
where the link
under the pointer, else the focused link, goes; the response's status, the place in the page, the
requests the page had blocked, whether blocking is off for its site,
and `blocking unavailable` when the lists' index was refused
("Blocking"), the
encoding its text was decoded from when not UTF-8 (§5), and any cut.
The place is `N of M lines`: the last line shown whole, of the
layout's lines at this width (§10, "The status row"). Its app id is
`td-web`; its title is the document's `<title>` (§10, "Links"), else
its URL, then ` - td-web`, and ` (private)` in a private window (§6,
"Private windows").

| Key | Does |
|---|---|
| `F10` | open or dismiss the browser menu |
| `Ctrl++` or `Ctrl+=`, `Ctrl+-`, `Ctrl+0` | zoom in, zoom out, reset zoom |
| `Ctrl+L`, `F6` | focus the address row, its text selected |
| `Enter` (address) | submit a search or visit the address, defaulting to `https://` |
| `Ctrl+K` | start an explicit web search with `? ` |
| `Escape` (address) | restore the URL the row names and return to the page |
| `Down`, `Up` (address) | step through the history's suggestions for what is typed ("Suggestions"); with none, `Down` goes to the page, as `Tab` does |
| `Tab`, `Shift+Tab` | focus the next or previous link, disclosure summary or form control, clearing the selection |
| `Enter` (page) | toggle a focused disclosure summary, follow the focused link or press a focused button, a submit button submitting its form by it; in a text field, submit its form as HTML's implicit submission does; in a text area, break its line; on a file input, as `Space` |
| `Ctrl+Enter` (page) | open the focused link in a tab behind the one shown ("Tabs") |
| `Space` (control) | toggle a focused disclosure summary or check box, check a focused radio button (its group cleared), press a focused button; on a file input, choose its files in td-portal's file chooser |
| typing (text field or area) | edit the focused text field or text area in place (an area's `Up`, `Down`, `Home` and `End` by the rows it shows, or its lines when not wrapped): letters, `Space` and `/` its text, the arrows, `Home`, `End`, `Backspace`, `Delete`, `Ctrl+A`, `Ctrl+C`, `Ctrl+X`, `Ctrl+V` on it (§10, "Form controls") |
| `Ctrl+Shift+H` (password) | show or mask the focused password's characters; masked again when the focus leaves |
| `Up`, `Down` (control) | a focused select's option before or after, disabled ones passed by, not past its ends |
| `Alt+Left`, `Alt+Right` | back, forward |
| `Ctrl+R`, `F5` | reload |
| `Ctrl+F`, `/` | find in page, the current match selected. `Enter` and `Shift+Enter` step forward and back, as do `n` and `N` on the page |
| `Ctrl+G`, `F3` | open Find if hidden and step forward, or backward with `Shift`. With no results yet, search the current page first |
| `Up`, `Down`, `PageUp`, `PageDown`, `Space`, `Home`, `End` | scroll, but as a focused control takes them |
| `Left`, `Right` (page) | scroll across a page wider than the pane |
| `Shift+Left`, `Shift+Right` (page) | move the selection's end a character; with `Ctrl`, to the word before's start or the word after's end |
| `Shift+Up`, `Shift+Down` (page) | move it to its paragraph's start or end, from there the paragraph before's start or the one after's end |
| `Ctrl+A` (page) | select the page |
| `Escape` (page) | let a choice of files out go ("Form controls"), else stop loading, else the page's pictures still to come (§10, "Subresources"), else a save before publication (§5), else clear the focused link, find's marks and the selection |
| `Ctrl+C` | copy the address, find or encoding row's selection while it has focus, else the page's selection, else the focused link's URL, else the page's |
| `Ctrl+S` | save the document into Downloads (§5, "Saving") |
| `Ctrl+J` | view downloads and cancel a save before publication |
| `Ctrl+I` | show site information, change scripts or blocking, clear storage or host cookies |
| `Ctrl+,` | open Settings |
| `Ctrl+O` | open a kept PDF in the td-pdf-view beside td-web (§5, "Opening a PDF") |
| `Ctrl+U` | the page's source as text in a new tab, as the page holds it ("Source") |
| `Ctrl+Alt+R` | the page's main text alone in its place, or the page again as it was left ("Reader view") |
| `Ctrl+Shift+E` | the encoding row: a label typed and `Enter` decode the page in that encoding, an empty one in its own (§5, "Encodings") |
| `Ctrl+Shift+Delete` | forget cookies and Web Storage, including both sets in a private window (§6, "Cookies", "Storage", "Private windows") |
| `Ctrl+H` | the history page (§6, "Pages of td-web's own") |
| `Ctrl+D` | bookmark the page shown, or let its bookmark go (§6, "Bookmarks") |
| `Ctrl+Shift+D` | the folder row: file the page's bookmark in a folder, `Enter` to file, `Escape` to leave it |
| `Ctrl+Shift+O` | the bookmarks page (§6, "Pages of td-web's own") |
| `Ctrl+Shift+I`, `Ctrl+Shift+X` | import a bookmarks file chosen in td-portal's chooser; export the bookmarks into Downloads |
| `Ctrl+Shift+Backspace` | forget the history and stop restoring tabs (§6, "History", "Session restoration") |
| `Ctrl+Shift+P` | make the window private, or not (§6, "Private windows") |
| `Ctrl+Shift+B` | turn blocking off for the page's site for this session, or on again, and load the page again ("Blocking") |
| `Ctrl+Shift+J` | turn scripting off for this site or allow it again and reload ("Page scripts") |
| `F8` | body text in Noto Sans or Noto Serif, for this run |
| `F9` | the page without its own styles, or with them (§10, "Without the page's styles") |
| `Ctrl+T` | a new tab with no page, shown, the address row focused ("Tabs") |
| `Ctrl+Shift+A` | search open tabs by name or URL |
| `Ctrl+Alt+H` | search history by title or URL outside private mode |
| `Ctrl+Alt+B` | search bookmarks by title, URL or folder and manage them |
| `Ctrl+Alt+P` | pin or unpin the tab shown |
| `Ctrl+Alt+D` | load another copy of this page in a new tab |
| `Ctrl+Alt+Y` | invite a Super+A draft for an empty ordinary HTTPS text field or text area |
| `Ctrl+Alt+I` | insert the reviewed draft without pressing Enter. Escape cancels |
| `Ctrl+Tab`, `Ctrl+Shift+Tab` | show the next or the previous tab, round |
| `Ctrl+1` … `Ctrl+8`, `Ctrl+9` | show the tab at that place, or the last |
| `Ctrl+W` | close the tab shown; on the last tab, the window |
| `Ctrl+Shift+T` | open the last tab closed again, at its place, and show it |
| `Ctrl+Q` | close the window |
| `?`, `F1` | the key list (`F1` is the window's own) |

A click on a link follows it at the button's release (below), with
Control held opens it in a tab behind ("Tabs"); the
pointer over one says where it goes and marks it as the focused link
is marked. The wheel scrolls up and down, a line for each row it turns,
and across, four cells for each column it turns, as `Left` and `Right`
do a press. Which link or place a point is on, what find
matches, how a match or a link is shown and how far each key scrolls
are §10's "Places, find, selection and links". A navigation's fetch
runs on a thread of its own, which hands the reply to the render thread
(§3) for its decoding and its making into a page or a picture, and
waits for it there, so the window stays responsive while a page loads,
and `Escape` on the page stops waiting for it; laying the page out
again at a new width, scale or face, or for `F9`, is the render
thread's too (§10, "Relayout"). A stopped fetch runs on until the
service answers or times out, so td-web keeps at most `MAX_WORKERS` (4)
fetches out, stopped ones included, saves beside them (§5), and asks
the person to wait past that; a navigation overtaken by another is
stopped. Before replacing a navigation, the window uses the page root's
reservation allowance to copy the new worker's URL and fragment. Refusal
leaves the current navigation running and retains any entry waiting to be
restored. The history keeps at most 100 pages each way, each at its
top's place (§10, "The top's place"), and moves only when a page
arrives: a step back or forward that is stopped, refused or overtaken
leaves it as it was. A relayout keeps the text at the top, as shown
when the new layout comes, and the focused link, by its element; with
find's marks shown it finds again on the new layout and marks the
matches, the current one's index kept as far as there are as many,
nothing moved to or selected. A relayout that steps down to another
rung's tree (§10, "Cuts") lets the selection, the marks and the focused
link go, places of the old tree naming nothing in the new.

**Disclosures.** On a markup page a details element with an
explicit summary shows its first such child and a disclosure marker.
A closed one hides its other children from layout, selection and the
focus ring. Click the summary or press Space or Enter on it to toggle
`open`. A link inside follows its own address. The render thread
cascades again, keeping the old layout until success. The document,
form edits and focus on the summary survive the change. Multiple
native activations use the latest requested state. On a scripted page,
an uncanceled summary click or a keyboard activation posts a task to
toggle the live attribute and dispatch a toggle event. A stopped or busy
session refuses the keyboard action. Details without a summary stay
expanded. Named groups are unsupported.

**Navigation controls.** Back and Forward to the left of the address
field include the live document's History API entries. The third button
reloads the page or stops a pending navigation or automatic refresh.
Each has a centred icon painted at the window scale, an arrow left
or right, a clockwise arrow for Reload or a cross for Stop. A release
activates only the same enabled action pressed. Each button takes
32 logical pixels across. Below 400 logical pixels, or where the
address field would otherwise lose the scheme or site of the page it
names, Back and Forward each take 28. Below 176 the address field
takes the whole row.
At 480 logical pixels and above, a `+` opens a tab and `Menu` opens
the browser menu on the right. Both leave at least 176 logical
pixels for the address field. Keyboard commands remain available at
all widths.

The browser menu offers tab actions, bookmarks and history, find,
reader view, source, save and zoom through the same commands as the keys.
It offers Open in Firefox after Save page for the same HTTP and HTTPS
pages as the page menu. The address held when the menu opened goes
through the same checks and private confirmation (§7). Close tab is
disabled on the last tab. The shared td-ui controller
places and scrolls the menu. Shortcuts give way to labels in a narrow
window. The window reserves 4 KiB for the controller and its rows
while open. Use the arrows or Tab and Shift+Tab, then Enter, or press
a row. Escape, an outside press, focus loss, a resize or a change of
document dismisses the menu. Input within it stays out of page scripts.

**Page zoom.** Control with vertical wheel travel zooms in for up and
out for down, one step per wheel frame. The browser menu and keyboard
offer the same commands and a reset. A navigation takes a snapshot of
zoom settings for its initial layout and scripts. Wait for it to finish
before changing zoom. Pages start at 100% and move in
steps of ten percentage points between 50% and 200%. The window shows
the result in the status row. Reset remains available after a page
runs out of resources. The toolbar and a standalone picture
keep their usual size. The layout on screen keeps its own projection
for paint and hit tests until the render thread publishes a replacement.

The window remembers overrides by exact origin. A navigation uses the
final origin after redirects. The `zoom` table's `sites` row holds up
to 3,000 bytes of one-byte percentages followed by NUL-terminated
origins, most recently changed first. Returning to 100% removes that
origin. Oldest overrides fall off first. These settings are independent
of history. A private window begins with no overrides, keeps changes
in memory and discards them when private browsing ends. Pages without
an origin share a separate in-memory setting for the current mode.

**Address editing.** Each window charges one shared heap buffer for
the address editor, up to the browser bound (§4). It also charges long
addresses held by the active page, a form awaiting confirmation, a
pending navigation, its worker, and Back and Forward entries, including
their fragments. The renderer pays separately for its fallback address
through a picture retry. Each preview and final answer, including a
held source or failure page, keeps its own address and any inherited
fragment charged until the window can take over. The same owner keeps a
long resource or download address charged through each request and
replaces it on each hop. The download list pays for its own copy.
A socket releases the document address before connecting and holds
just its origin. Parking a tab charges just the entry text that is
not already charged.

A click that focuses the address field selects
its text on release. A click in the focused field places the caret
and a Shift-click extends the selection. Dragging selects from the
press even on the first click. Beyond the field's horizontal edges,
the selection extends into text scrolled out of view. The field
retains the drag over a suggestion, the tab strip or the page.
Cancellation, focus loss, other input and replacement of the address
end the gesture. Gaining window focus after a press preserves it.

Until the text is edited or a caret is placed in it, the row paints the
address cut to fit ("Addresses cut to fit"), so an address selected
whole still shows its site; a caret in it scrolls the text as any
field's does. A press puts the caret at the character painted under it,
and one not yet released leaves the cut address up. A page that arrives
while the row has the focus is named there, selected whole. Whatever
takes the focus from the row (`Tab`, `Escape`, a click on the page,
find) discards an edit not submitted, and the row names the page again.

**What the address row names.** The row names the page on the screen,
the one that takes the person's typing, by its live address (§10,
"Same-document history"). It names the target of a navigation still out
only when the person chose that target by its address or by a control of
the window: an address or search submitted, a suggestion, Back, Forward
or a reload. A press, menu, key, edit or paste the page shown takes while such
a load is out gives the row back to that page. Nothing a page began
is named before its page arrives: a link, a picture, a form by GET or
POST, a script's form, an automatic refresh; nor is an address another
program sent. The status row names those (`loading URL`), and a
redirect is named where it ended, once its page is shown. A tab with no
page to show names what it loads, or the entry it holds. A load stopped
or failed leaves the row naming what is shown. An address with a user's
name before its host is refused, and a host is shown in the ASCII form
that is looked up, `xn--` labels as they are.

**Addresses cut to fit.** One function (`shown.rs`) cuts every address
or host shown in one line: the address row, the status row and its
messages, the strip, the search lists, downloads and the file chooser's
title. Whoever owns a host is named at its end, so the site, that end,
stays in view, and `…` stands wherever something was cut. The path,
query and fragment are cut from their end first; then whole labels go
from the subdomain side, never part of one, whose rest could read as
another name; then the scheme; then the path's mark. Only a site wider
than its place is cut itself, in the middle with both ends kept. td has
no public suffix list, so the site is taken as the last two labels, or
three under a two-letter one when the label before it is at most four
characters (`co.uk`), with the port, and an IP address whole. Where
parties share a longer suffix the cut can hide which of them it is; the
mark says that something was cut, and a wider window or the copied
address shows it whole.

**Page menu.** A right press on the page offers copying the page
address or selected text, find, back, forward and reload. On an HTTP
or HTTPS link it also offers copying the resolved link address,
saving the target into Downloads (§5), and opening the link in a new
tab, shown immediately or in the background. HTTP and HTTPS pages
also offer Open in Firefox and, on a link, Open link in Firefox (§7).
Internal pages, source and reader views offer neither. Firefox takes
the address held at the right press even if a script edits the link.
The window charges held addresses to its budget. The other link
actions check the hit and destination again on activation and follow
the same cookie rules as a middle click. A right press dismissing completion or another menu
opens nothing. Copying a selection requires it to still match the one
at the right press. A page sees none of these gestures.

**Super+A.** On a public desktop with window descriptions, td-web can
publish up to 4096 bytes of visible tab labels and painted page prose
with up to 24 numbered links. A view number binds those choices to
a frame. The excerpt uses td-page's visible prose. It excludes address
and form entry values, internal lists, source, private windows, the
tab switcher, menus
and prompts. This limits descriptions only. A screenshot can show any
public pixels. All page content, titles and link labels are untrusted.

After a read of that view, the compositor can deliver one browser
command through td-ui's desktop search event. Reject a stale or busy
view. Switching tabs uses a visible tab number. Find uses the normal
query and mark machinery. Report the active tab number and its vertical
offset in device pixels, even with a single tab. Scroll vertically by
a pane less one line, or to the top or bottom, reporting a boundary
when it cannot move. If the excerpt ran out of space or coverage work,
limit a downward step to overlap the last reported line. Read again
to expose the new excerpt. At the physical bottom another downward
step after a full buffer asks for the next excerpt of the same pane.
Skip the number of visible prose characters already reported on each
paint of that pane. Navigation, leaving the tab, a changed viewport
or scroll position, script publication or replacing the layout ends
the continuation. Each paint still pays the full coverage cost.
Report incomplete coverage when it prevents progress. Layout
order can differ from visual order and position-fixed text may repeat.

The label action requires one numbered link with that exact painted
label in the excerpt. Fold ASCII case and collapse whitespace and
line breaks to single spaces. Store at most 90 ASCII bytes per label
and reject longer and non-ASCII labels. Refuse label lookup if the
text buffer or link table overflowed, the coverage budget ran out
or a read starts mid-excerpt.
Numbered links still work.
Recheck each chosen link at its painted
point and require the same link node and an HTTP or HTTPS target.
Following one link or opening up to four in background tabs uses
ordinary page navigation and cookie rules, including opening a new
tab for a followed `_blank` link. Resolve all choices before
the first tab changes the layout. Allocation failure can open fewer
tabs. The response gives the count. The channel admits no form edits
or submissions, clipboard, file, DOM or script operations.

To ask for help writing a short answer, focus an empty text field
on an HTTPS page outside private browsing and press Ctrl+Alt+Y.
As in navigation this can include local network pages. A fresh read gives
only the view number, invitation and length limit. Only `draft`
can answer, with up to 90 printable ASCII bytes that fit both the
field limit and the status row. The browser previews the entire
suggestion there without editing. Press Ctrl+Alt+I to insert the
reviewed text as a paste. This does not press Enter. A page script
can see the edit and may act on it, including submitting the form.
Never request secrets or payment details. Use Escape to cancel.

Require an editable text or search input or a text area. Refuse
nonordinary input modes and explicit autocomplete hints other than
`on`. Recheck eligibility at each step. An edit, a change of field,
navigation, a new layout or script publication discards the offer.
The agent has no keyboard command for inviting or accepting it.
The control socket cannot deliver either shortcut. Return dismisses
the suggestion, consuming all repeats of that press.

**Find in page.** Find replaces the status row while it has focus
and no message covers it. Opening Find cancels unfinished address
edits and previews. Click to place the caret, Shift-click or
drag to select. Previous and Next step through the matches, wrapping
at either end. Close and `Escape` return to the page, keeping its
marks. The counter shows the current match and total, with `+` at
the 10,000-match cap. After a refusal the counter offers a retry
and either direction retries without skipping the first match.
Below 432 logical pixels the buttons use shorter labels. Below 260
the counter goes, below 148 only Close remains beside the entry,
and below 92 the entry has the whole row. The keys work at all sizes.

Changing the query drops stale marks on kept pages, including the
original behind a reader view. Opening Find on a page without results
runs the retained query there. Changing privacy mode clears the query.

**Address search.** Only Enter in the address field sends a search.
A leading `?` explicitly searches, even for one word. Multiple words
search when the first token contains only letters, numbers or hyphens
and there are no controls. A single hostname and URL-like input such
as an address with spaces in its path go through normal navigation.
An address parse failure never falls back to search. Neither startup
addresses nor requests from the portal use this heuristic.

The status row names the provider for queries. The Search menu item
cycles through DuckDuckGo (the default), Google, Bing and off. Searches
are HTTPS GETs with a single form-encoded `q`, refused if too long.
The profile's `search` table keeps one provider row within 128 bytes.
Changes in private mode last only until that mode ends. A window started
private reads no preferences. Blank tabs show one or two columns of
local controls, without generating a page or fetching anything. They
offer web search, reopening a closed tab, tab search, the history and
bookmarks lists and their search controls, downloads, settings and keys.

**Suggestions.** Each edit of the address row's text asks history
and bookmarks (§6) for the pages whose URL or title holds what is typed,
its spaces about it trimmed and ASCII letters in either case alike,
once at least `MIN_TYPED` (2) bytes are typed (`suggest.rs`): at most
`MAX_SUGGESTIONS` (5). Address prefixes come first, including prefixes
after the scheme or a leading www. Within each group put saved
bookmarks first and show a URL only once. Break ties by the most
visited first, then the most recently visited. Search bookmarks and
the newest 256 visits on the edit, then another 256 visits per poll.
Carry only the five best rows forward in the window budget. A new edit
starts over. A change to the history or focus, a press or stepping
through the results stops the pending search, so the chosen row stays
put. A clickable list under the field shows the URLs,
with titles beside them when they fit. The list covers the strip and
page without passing a click through. The status row names the first (`Down: URL and
more`) unless the edit said something of its own. `Down` puts the
next suggestion's URL in the address row, cut to fit until it is
edited, and `Up` the one before,
the status row saying which (`2 of 3: its title`); `Up` from the first
gives back what was typed, and `Down` stays on the last. `Enter` goes
to what the row holds, `Escape` restores the current URL, and either,
or `Tab`, lets the suggestions go, as does anything else that takes
the focus from the address row. With none, `Down` goes to the page.
Pasting in the field, or pasting on the page outside a text control,
offers suggestions for the resulting address. Losing window focus
dismisses suggestions and suppresses them until focus returns,
including for a late clipboard reply. A window with no profile
suggests nothing, and a private window, started private or made so,
shows no suggestion at all, so nothing of the history it keeps aside
appears in it; making a window private or not lets the suggestions
shown go.

**Tabs.** A window holds at most `MAX_TABS` (1,000) tabs, in order
(`tabs.rs`). The tab shown is the window's state as this section
describes it; each other tab is parked: its back and forward history,
the entry of the page it showed or was going to (its URL and fragment,
the top's place, a form's body and the encoding the person chose, as a
history entry keeps them, under State) and its name, and its page
while the page root has room for it (below). Leaving a tab stops its
navigation out as `Escape` does, keeping the page that navigation was
going to (for a new page, the page shown put on Back as its arrival
would have put it) and how its first hop stood to its site, and parks
the rest; a reader view being made is stopped, and one shown gives its
page back first ("Reader view"). A page shown with no navigation out,
a page or a picture, is kept whole: its layout, its place, its
selection, its pictures come and to come, and what the person changed
in its forms, the files chosen for them among it. A relayout of it
under way is cancelled, so the render thread lays no parked page, and
a choice of files out is let go, its chooser told, as when a page
goes; a page whose relayout had let its layout go, paper until that
relayout came, is not kept. Showing a tab whose
page was kept shows it as it was left, nothing fetched, laid again if
the window, or what its cancelled relayout was for, changed, a form's
answer among it shown without its prompt. A page not kept, or
let go since, goes on the render thread (Styled documents,
"Handover"), and showing its tab fetches its entry as a reload does,
opening at the text its top was left at (Styled documents, "The top's
place"): a page that was shown as the person's choice, a
navigation cut short as it stood to its site, so a link from another
site's page never gains its target's Strict cookies by a change of tab
(State, "Cookies"). A form's answer is sent again only once the person
says so, under the reload's prompt (Styled documents, "Form controls");
stopped or declined, the pane is paper holding the entry, as for a page
let go for a picture's room (Styled documents, "Memory"), and `Ctrl+R`
fetches it in the same context. An answer whose form's chosen files
were not kept, or whose form was still being sent with chosen files
when its tab was left (the body let go, as its answer lets it go), is
never sent again: the pane is paper holding its entry at once, its
address shown and the page given the keys, with no prompt, and the
status row, as its reload's, says the files are to be chosen again.

A parked tab's history is declared at the bytes its entries' URLs and
fragments and its lists' places hold and charged, with its name, to
the window's budget while it is parked, out of `PAGES` as the
history's form bodies are (Styled documents, "Memory"); those bodies
stay charged to that budget while their tab is parked, so every tab's
together are bounded by it, however many tabs keep them. A budget that
refuses a parked tab's charge leaves the tab shown, and the status row
says so: that, not the count, is what bounds a tab's memory, and only a
few parked tabs keep a page (below). Only a person's own act opens a tab,
so no page can fill the table. The tabs' table, its 1,000 places and the
16 closed tabs'
(below), is taken from that budget once, as the window starts. A page
kept stays in its own page budget under the root, as when it was
shown, so it too is within `PAGES`, and tabs add no term to the jail's
sum (Styled documents, "The jail").

A page kept must never cost the tab shown a page it would have had, so
kept pages give way, each let go to its entry on the render thread, the
least recently left first, as the person decided: at most `MAX_KEPT`
(4) parked tabs keep their page, the oldest let go when a fifth is left;
and none is kept while the root's headroom is under `KEEP_RESERVE`,
td-page's page and sheets terms' ceilings together (264 MiB), so a page
made beside the page shown finds its tree, layout and sheets as much
room as without tabs wherever the page shown leaves it. The headroom
is looked at as the tab shown begins a navigation, asks a relayout or
changes, and at every turn of the window, so what a page made or a
picture taken since used is answered within a turn; a navigated
picture the root has no room for lets every kept page go with the
page shown before it is tried once more (Styled documents, "Memory").
A page kept is not laid again while parked, its relayout under way
cancelled as its tab is left, but the pictures it had asked for then
still come, decoded on the render thread into its pictures term, at
most that term's 48 MiB, so it can grow after the headroom was looked
at until the next turn answers it. A page made
while the tab shown has a page and kept pages hold the rest of `PAGES`
can so still find less room for its pictures than without them, its
pictures then counted not shown (Styled documents, "Subresources"),
until the next turn lets a kept page go and a reload asks again. A tab
closed, and the tab shown when it is let go for `Ctrl+W`, keep no
page: a tab opened again is fetched.

`Ctrl+T` opens a tab with no page, last, and shows it, the address row
focused. A link clicked with Control held, or the focused link's
`Ctrl+Enter`, or a link pressed with the middle button, opens in a tab
behind the one shown, after it and the tabs opened from it since it
was shown, as an image with no link so clicked opens its address
(td-ui's window hands td-web the middle press, td-ui/DESIGN.md, "Widget
window"; the seam has none). This can fetch and store cookies before
the tab is shown. It sends its cookies as the link followed
from its page would have (State, "Cookies"), never as the person's own
choice, but a link on a list of td-web's own, which is the person's
choice there as in the tab shown (State, "Pages of td-web's own"). A
link whose `target` is `_blank`, ASCII case-insensitively,
opens in a new tab after the one it is on, shown at once, its history
empty. A middle press on a tab in the strip closes it, as `Ctrl+W` on
it would; elsewhere, on text or a form control, it does nothing. A
`target` naming another browsing context, and a `<base target>`, are
not read, and such a link opens in the tab shown.

`Ctrl+Tab` and `Ctrl+Shift+Tab` show the next and the previous tab,
round; `Ctrl+1` to `Ctrl+8` the tab at that place and `Ctrl+9` the last,
as browsers bind them; a click on a tab in the strip shows it. `Ctrl+W`,
or a click on a tab's close mark, closes it, the tab shown giving way to
the one after it, else the one before; the last tab's `Ctrl+W` closes
the window. `Ctrl+Shift+T` opens the last tab closed again at the place
it had and shows it: at most `MAX_CLOSED` (16) are kept, each parked and
charged as a tab is, the oldest let go first.

A page's linked site icon ("Tab icons") occupies a 16-pixel square
ahead of the pin and title at the window's scale. A parked tab shows
its icon only while its page is kept. A tab with fewer than 44 visible
logical pixels leaves that space to its title. Icons select their tab.
The close region and tab width stay the same.

Drag a tab by its label and release over another tab to move
it there and show it. Releasing outside the tabs cancels. Pinned
tabs stay together at the front, starred in the strip. Pinning moves
the tab to the end of that group and unpinning makes it the first
ordinary tab. Dragging stays within a group. New tabs from a pinned
tab open after the pins. Reopening a closed tab retains its pin and
places it as near as possible to its old position within the group.
Duplicating opens the current GET address and fragment with fresh
history, without copying form data or replaying a POST. It is
unavailable while loading or viewing source or reader text.

Search tabs takes the status row and shows the matching tab names
above it. It matches the strip name or URL, ignoring ASCII case.
The query holds at most 256 bytes. The window charges it and a copy
of the live tab's name and URL while open. Page updates cannot
change the matches or dismiss the list. A plus marks a pin.
Use the arrows, Tab or Shift+Tab, or the wheel, then Enter, or
click a result. Escape, focus loss, resizing or a press outside
dismisses the list. Input stays out of the page, including a paste
delivered after dismissal.

History and bookmark search use this same window control. Opening a
result follows its URL as a person's choice. History search is disabled
in private mode. Ctrl+Alt+H starts with the newest visits. PageDown
asks for older visits and PageUp for newer ones. Each edit starts at
the newest again. Read at most one batch of visits per input or poll
and keep only the matches in that batch under the window budget.
On a miss, continue on the next poll until a match or the end.

In history search Ctrl+Delete offers to forget the selected page.
Tab and Shift+Tab cycle between that page, all pages on its exact host
and all pages last visited in the past hour, across hosts. The status
row shows the address and scrolls as for bookmarks. A second fresh
Ctrl+Delete confirms. Refuse removal if the history changed meanwhile.
Retire the response cache, refresh the displayed history and drop
parked lists that could still show forgotten pages.

Bookmark search copies up to 20,000 entries under the window budget,
newest first. A bookmark's label includes its folder. Ctrl+Shift+D
opens the selected bookmark's folder editor. Press Ctrl+Delete twice
to remove the selected bookmark. The first press shows the address in
the status row, cut to fit, and Left, Right, Home and End then scroll
it whole. Auto-repeat
cannot confirm removal. Recheck the bookmark ID against the URL before
editing or removing it and cancel any pending folder edit on removal.
Every row of these lists shows its host at the right, cut to fit half
the row ("Addresses cut to fit"), beside the name a page gave itself.

The strip is td-ui's `chrome::Strip` (td-ui/DESIGN.md, "Public
surface"), a row under the address row while more than one tab is
open, so a window of one tab is laid as without tabs; its coming or
going lays the page again for the pane's new height (Styled
documents, "Relayout").
Each tab is named by its page's title, else its address, as the
window's title names it, at most 96 bytes; a tab opened behind, never
shown, by its host and path. A tab named by its address is painted with
its host and path cut to the tab ("Addresses cut to fit"). The strip
marks loading tabs with `… `.
A link opened behind queues a document GET on the next poll. Keep up
to two background requests or results, starting one per turn only
while fewer than two of the four navigation workers are occupied.
Run the usual blocking, redirect, public-address and cookie checks,
including storing response cookies. Hold 17 MiB per job from the
page root for the document and headers, leaving the foreground
reserve free. Reclaim these jobs before evicting parked pages under
memory pressure. Closing the tab, a change of blocking, clearing
cookies or switching privacy mode also discards outstanding jobs.
The selected tab takes the result once on its navigation worker.
Only then parse, admit scripts, load subresources and lay out the
page. With no job, fetch when shown as for a restored session,
except for a lost download offer (§5).
The window's saves, viewers,
cookies, blocking and find row are the window's, not a tab's: a save
runs on through a change of tab.

A tab's pages are recorded in the history as the tab shown's are, when
they arrive fetched (State, "History"): a tab opened behind is no visit
until it is shown and its page arrives; a tab shown again from the page
it kept, nothing fetched, is none; and each fetch of a tab shown again
is one more visit, as a reload is. A tab left on a page of td-web's
own keeps that page while it keeps any, but forgetting the history
(`Ctrl+Shift+Backspace`) lets every such list a tab kept go, since it
may show what was forgotten; once let go, the tab keeps no
entry for it, such a list being no history step, and shown again it
shows the blank page, its back and forward steps as they were. The
address row's suggestions and the folder and encoding rows are the tab
shown's and
go when it is left; `Ctrl+D` and `Ctrl+Shift+D` keep and file the tab
shown's page. Every tab of a window is of the window's mode: making it
private or not closes every other tab and lets the tabs closed go, each
kept page on the render thread as any (State, "Private windows"), so a
private window's tabs all take its jar and record nothing, and no tab
of one mode, nor a page it kept, is shown, stepped back to or opened
again in the other.

**Source.** `Ctrl+U` shows the page's source in a new tab after the
tab shown, and shows that tab (the tab left parked as any is, "Tabs"):
the markup the page was made from, decoded as the page was (Documents,
"Encodings") and cut where the page was (`MAX_MARKUP`), laid as a text
page is (Styled documents, "Cuts"), so find, selection and copying
work in it as on any page. A markup page keeps its decoded markup for
its life (Styled documents, "Pipeline and threads", step 1), rung 3's
among them, so nothing is fetched: the window copies it, as UTF-8,
into a navigation's body, which takes a worker's slot as any
navigation's body does (Account and confinement, "Memory"), and the
render thread lays it, labelled UTF-8, as text, under the status its
page was answered with. The tab's title is `source of` the page's URL,
and its history entry keeps it a source: a reload, a history step to
it or the tab shown again fetches the page as a reload does and shows
its source, decoded by the page's own rules, or in the encoding the
person chose for the page if they did, an answer that is neither
markup nor text, one with nothing to show and a fetch that fails each
saying so, a source still. `Ctrl+S` in a source's tab saves the page,
as on the page: fetched again by GET when the server answered it with
success (Documents, "Saving"), refused under any other status. An
attachment on reload instead offers the retained reply for saving
without a second request. A source is no visit of its page: neither shown from the page held nor
fetched again is it recorded in the history (State, "History"). `Ctrl+D`
in a source's tab keeps or lets go the bookmark of its page's URL, as
on the page, but a source has no title, so a bookmark it makes is
named by that URL (State, "Bookmarks").
Where there is no source to show, `Ctrl+U` opens nothing and the status
row says why: a page still loading; a form's answer, which its tab
would fetch again by GET; a text page, which shows its text whole; a
picture, of which td-web keeps no source, and a reply it does not
show; its own pages; a page refused for memory, or let go for a
picture's room (`Ctrl+R` loads it again); and a source, which is one
already.

**Reader view.** `Ctrl+Alt+R` (Firefox's reader key; `F9`, its other
one, is the page's styles here) shows the page's main text alone in
the page's place, in td's own style, and again shows the page as it
was left: its layout, its place, its selection and what was typed in
its forms, kept beside the reader view while that is shown, and laid
again only if the window changed meanwhile. The reader view is made
from the page shown, with nothing fetched (`reader.rs`): td-web writes
markup of the page's main text on the window thread, a walk of the
page's tree, and makes it into a page on the render thread as any page
is, under the page's status, its body taking a worker's slot as a
navigation's does (Account and confinement, "Memory"). The main text
is chosen by a heuristic after Readability's: each paragraph (`p`,
`pre`, `blockquote`) of at least `MIN_PARAGRAPH` (25) scalars of text
scores that text less its links' text, its parent takes that score and
its grandparent half of it, and the element with the greatest score is
the main text, the first in tree order of equal ones, else the page's
`body`; what the writing leaves out (below) scores nothing, so it is
never the main text nor inside it. Under the page's title as a
heading, where the main text has no `h1`, it is written as headings,
paragraphs (a `figcaption` one), lists, definition lists, quotations,
tables, preformatted text, emphasis, code, links joined against the
page's base and each image as its `alt` text in brackets, each element
written with its `id`, so a link within the page finds its target in
the view; other containers pass their content on, and scripts, styles,
forms and their controls, a `datalist`'s choices, navigation, asides,
footers, frames, media, drawings, the unparsed markup in `noembed` and
`noframes`, and elements `hidden` or `aria-hidden`, are left out. Each
walk over the tree visits a node once, so td-html's bounds
(`MAX_NODES`, `MAX_DEPTH`) bound the choosing and the writing; the
markup is held to `MAX_MARKUP`, cut in text or between tags, never in
one, and a note ends it where it is cut. A navigation, a reload, a
change of tab, `Ctrl+S` and the encoding row are the page's, not its
reader view's: each first shows the page again, so the history,
a parked tab and a reload hold the page's entry, and `Ctrl+S` saves the
page by its own rules (Documents, "Saving"), a form's answer never
fetched again; following a link from the reader view leaves it so,
and so does a page of td-web's own shown over it (`Ctrl+H`,
`Ctrl+Shift+O`), whose step back is the page. A reader view is no
visit (State, "History"): only its page, as it arrived, is recorded.
Making the window private or not lets the reader view and the page
kept beside it go together (State, "Private windows"). `Ctrl+D` in a
reader view keeps the page, its URL and title the page's.
`Ctrl+U` in a reader view opens nothing: the status row says it shows
no source and that `Ctrl+Alt+R` shows the page, whose source it then
shows. The status row says `reader view; Ctrl+Alt+R shows the page`
while it is shown. While a page loads there is no reader view; one
being made, `Escape` or the key again stops it. Nor is there one while
the person chooses files for the page, whose answer it would hide
(`Escape` lets the choice go). A text page, a source, a picture and
td-web's own pages have none, and the status row says so. The page
kept and the reader view are both charged to the root while it is
shown, as a page shown and a page being made are (Styled
documents, "Memory"); a relayout of the reader view, at a resize,
holds its old layout beside the new, so up to three page-sized
holdings share `PAGES` then, the reader view's small as it is text
alone.

**Selection.** Text in the page is selected as two places (§10,
"Places"): where it was begun and where it is now, in either order. So
it is kept unchanged however far the page scrolls, and through a
relayout that keeps the page's tree, as the place at the top is.

- **Pointer and keyboard.** td-page/DESIGN.md, “Page selection”, defines
  gestures, drag scrolling and keyboard extension. td-web supplies its
  monotonic clock and td-ui's `MULTI_CLICK_MS`. Shift-click extends
  even on a link. A click can activate a link, image or form control.
  `Ctrl+A` selects the page. Moving in find selects the current match,
  or clears the selection when nothing matches.
- **One of a selection and a focused link.** Selecting lets the
  focused link go and `Tab` clears the selection, so `Ctrl+C` copies
  the one there is (the precedence in the table above). `Escape` on
  the page clears the selection with the focus and find's marks,
  unless it stops a load or a save before publication. A page arriving, by
  any navigation, reload or history step, starts with none, a press
  held over the page before it is dropped, and the history keeps no
  selection.
- **Painting.** Each glyph between the two places is drawn on
  `SELECTED` in paper ink, as the focused link is (§10, "Painting").
  Find's current match is drawn so because it is the selection; once
  another selection replaces it, it is drawn on `INACTIVE_SELECTION`
  like every other match. A selection reaching lines far from those
  shown costs nothing until they are shown.
- **Copying.** `Ctrl+C` copies the page's text between the two places
  as §10's "Copying" gathers it. A copy holds at most `MAX_COPY`,
  td-ui's clipboard ceiling (`clipboard::MAX_BYTES`, 1 MiB), which the
  window keeps for its sends: a selection past it is
  not copied and the status row says so. The selection's text is
  measured before any of it is gathered and gathered into budget-owned
  storage retained through delivery: at most 80 inline bytes per owner,
  otherwise exact capacity and a fallible shared owner. Allocation refusal
  copies nothing, preserves the previous source and selection, and reports
  a static notice. Copy and cut feedback shares the ordinary status message:
  a later save result replaces it. Pending messages also occupy the Find
  row until the next input restores its entry. Even `Ctrl+A` on the largest
  page cannot gather more than `MAX_COPY`; this storage is included in
  §3's root.
- **No primary selection.** td-web sets no primary selection and pastes
  none on a middle click, which opens a link behind ("Tabs"): td-ui's
  widget window binds the primary selection for no handler
  (td-ui/DESIGN.md, "Widget window"), so that is td-ui's increment
  before it is td-web's (Roadmap).

**Driving.** td-web takes td-ui's driven seam (td-ui/DESIGN.md,
"Driving" and "The semantic seam"), so a test or an agent operates the
window through the verbs td-ui's other programs take. `td-web
--control-socket PATH` serves it on a private socket td-ui's binder
admits, bound before the display is connected; each turn answers at
most `CONTROL_PER_TURN` (4) requests and, while the socket is served,
waits at most `LOADING_WAIT_MS` (50 ms). `td-web --help actions`
prints the action table.

- **Actions.** `open HEX_ADDRESS` goes to an address as the address
  row's `Return` takes it, but for a session's link (§7). Every other
  action is one chord of the keys above, delivered through the key path,
  so it means what that key means where the focus is: `address`, `back`,
  `forward`, `reload`,
  `stop`, `next-link`, `previous-link`, `follow`, `find`, `encoding`,
  `page-down`,
  `page-up`, `top`, `bottom`, `select-all`, `copy`, `save`,
  `forget-cookies`, `history`, `forget-history`, `bookmark`,
  `file-bookmark`, `bookmarks`, `import-bookmarks`, `export-bookmarks`,
  `private`, `blocking`, `site-script`, `body-face`, `page-styles`, `new-tab`,
  `next-tab`, `previous-tab`, `close-tab`, `reopen-tab`, `source`, `reader` and `close`. The
  seam's inputs reach no
  clipboard, so a copy through it is refused and the status row says
  so; a paste is not one of its inputs.
- **Inputs.** A key, a press and a release go through the window's own
  paths, as td-ui's window delivers them: a press holds the button and
  tells the window the pointer no longer hovers, a move while it is
  held is the drag's and otherwise says where the pointer is, and a
  release lets the button go and says where it is. The key list opens
  from the person's keyboard and pointer only (td-ui/DESIGN.md, "Key
  list"), so a `?` through the seam leaves it closed. A press carries
  no Shift, `focus` follows the window's focus handling and the roles
  `held` name nothing. `tick MS` is the window's poll at that time on the
  window's own clock, taking what has come. An input answers `quit`
  once the window closes and `changed` when it must paint again. Every
  key, press, release, wheel turn, resize and focus loss the window
  takes asks for a repaint. A move with no button held answers
  `changed` only when the hover moved. Focus gain, `held` and a tick
  that took nothing answer `ignored`. A press while one is held and a
  release with none are dropped, `ignored`, as the window drops them. On the
  live window the display sets the surface, so its next paint undoes a
  `resize`.
- **State.** `KEY=VALUE` fields, a value's controls each a space: `url`;
  `title`, the window's; `focus`, `address`, `page`, `find`, `folder` or
  `encoding`;
  `address`, the row's whole text, however it is painted; `loading`,
  `none`, `page`, `styles` or
  `pictures`; `body`, `blank`, `page`, `picture` or `refused`;
  `status`, the response's; `back` and `forward`, the history's
  counts; `tabs`, how many are open, and `tab`, the place of the one
  shown, from 1; `reader`, `1` while a reader view is shown, else `0`;
  `link`, the focused link's address, and `hover`, the one
  under the pointer; `selection`, `some` or `none`; `query` and
  `matches`, find's; `encoding`, the encoding row's text (§5,
  "Encodings"); `styles`, `page` or `none`; `face`, `sans` or
  `serif`; `saving`, `1` while a save runs, else `0`; `private`, `1`
  in a private window, else `0`; `profile`, as
  §6's "The profile" lists; and `line`, the
  status row's text, with a link's address and a loading one's uncut,
  which find's row or the encoding row replaces
  while it has the focus and no message is shown (its text is then
  `query` or `encoding`). The reply header and fields go directly
  into caller storage in order. Reply growth and status-line formatting
  use the window's page root for reservation attempts. A refusal stops
  later fields and `state` returns `limit` for
  the whole request. The painted status row can still show the parts
  that fit.
- **What it shows.** `text`, `frame` and `frame-page` read one paint of
  the window, the one its raster takes, recorded in order into storage
  charged to §3's root, at most `MAX_RECORDED` draws (the page's
  `MAX_PAINT` and 65,536 for the two rows), and replayed; a recording
  refused answers `limit`. The window also supplies the page root's reservation
  allowance for text readback and for frame pixel storage. The page's glyphs come after its fills and
  its spaces are drawn (§10, "Painting"), as the seam's read-back of
  prose assumes. td-ui paints the seam's frame with its pinned cell
  face alone and its default theme, so with the prose faces loaded the
  page's text is drawn there in the bitmap face at the pens the prose
  laid, and in that theme. The key list drawn over the window stays outside
  the recording. A recorded picture uses the window layout's fitted pixels
  and integer magnification, including at scale two. `text` reads no picture.
- **On a host only.** td-jail's `web` allowlist admits no `bind`,
  `listen` or `accept4`, which answer `ENOSYS` there, so a socket asked
  for in the jail fails before a window appears, and the application's
  entry asks for none: a jailed td-web is never driven (§3). The seam
  serves td-web run on a host (`./install-apps`), its socket in a
  directory the person keeps private (mode 0700), with the person's
  authority over the window.

## 10. Styled documents

A page is a document tree, styled by td-css, laid out by td-layout and
painted; its stylesheets and inline pictures are fetched as subresources.
The making, laying out and painting, and the places over a layout, are
td-page's (td-page/DESIGN.md), a crate of their own so another program
can show a page, and this section governs them; the fetching, the
threads and the window are td-web's.

### Pipeline and threads

A reply shown as a page is made on the render thread (§3), one job at
a time:

1. **Decode** (§5, "Encodings"): at most `MAX_MARKUP` bytes of UTF-8,
   the body dropped. A markup page's decoded markup is copied into the
   page's budget, charged at its length, and kept, shared, for the
   page's life, so the text-only rung (below, "Cuts") can read it after
   a relayout that let the old layout go first; td-layout's styled
   document also counts it as its input.
2. **Parse** with td-html's document parser (`parse_with_budget`,
   td-html/DESIGN.md "Document tree") into an immutable tree, its byte
   limit what the page's budget admits (below, "Memory"). Its storage
   retains the supplied tree budget until the last tree owner drops.
3. **Sheets**: the user-agent sheets and the page's own (below,
   "Sources"), its linked and imported ones gathered first (below,
   "Subresources"), compiled into one `td_css::StyleSet` under td-css's
   admission ceiling, set to the sheets term the page has charged
   first, and dropped once the cascade is done: the styled document
   holds none and layout takes none. The environment is screen, the
   viewport's width and height in CSS pixels, the page's scale as
   its resolution, the window's colour scheme, and reduced motion, since nothing in td-web
   moves.
4. **Cascade**: a `td_layout::StyledDocument`, parents before children
   through td-dom's projection, `style` attributes inline, computed
   styles shared in its pool, under td-layout's page-wide cascade work
   ceiling. td-web reports no element state (td-dom's default
   provider): hover, focus and checked are false, so neither the
   pointer nor the focus ever cascades a page again (below, "Links").
5. **Layout**: `td_layout::block::layout` of the whole page at the
   viewport's width, with no window: every line is kept.

Every job carries a cancel flag, which td-web sets when the job is
superseded or its navigation stopped, and which td-layout checks
between elements as it cascades and as it lays out; so
`Escape` stops the cascade and the layout, not only the waiting for
them, and the render thread takes the next job. Decoding, parsing and
compiling are bounded by their limits but not cancelled: a stopped job
finishes the one it is in and then sees its flag. td-layout tests its
limits before the flag, and a flag set during the last element or after
layout's last read can still return the result, so td-web tests its own
flag after each step, before taking a result or stepping down on a
refusal: a step refused by a limit after its job was stopped gives the
job's cancellation, never a lower rung. td-web's own walk over a new
layout, up from each box to its nearest ancestor with geometry, reads
the flag at its first step and every 4,096 after (`WALK_INTERVAL`),
since a deep nest of elements without geometry over many boxes makes
that walk long.

The page's scale is its window's scale times its zoom factor.
The viewport, in CSS pixels, is the page pane less a cell's inset each
side, divided by the scale, and never narrower than `MIN_WRAP_EMS` ems;
a narrower pane shows the page's left and scrolls across it. The
render thread receives the validated font bytes and measures at the
page's scale. The window replays advances from those bytes at the same
scale and owns the raster faces used to paint them (td-ui/DESIGN.md,
"Measuring and wrapping").

A page then holds the tree; a markup page's decoded markup (step 1);
its sheets' text, kept so a changed environment can compile them
again, but no compiled set until §11's environment answer needs one
kept; the styled document, its pool and boxes; a table of each node's
place in tree order; and one layout with what td-web indexes over it,
made for a viewport size, a scale, a body family and whether the
page's own styles apply (`F9`). It holds no body, td-dom's index or
cascade scratch. td-web's own tables are td-alloc `BudgetVec`s in
the page's budget. The tree, sheets and styled document are immutable
and shared (`Arc`) between the window thread, which paints, hit-tests,
finds and copies from them, and the render thread, which lays them out
again; a layout is replaced whole, never edited.

**Page scripts.** The render thread can hold a
mutable document in td-js-web. It opens a route by final scheme and
host inside one window's pool. Each task scopes dispatch to that
route and its cancellation flag. The child executes only the page
or worker realm selected by the browser. Binding calls return to
the renderer through the current task's host. Native commands are
bounded by the same document, resource and origin grants as local
bindings. No browser operation accepts a heap reference. Navigation
or cancellation ends dispatch. Returning to an evicted tab uses
the ordinary reload path including any POST prompt. Changing
privacy mode invalidates the whole pool. The renderer collects
abandoned routes after its jobs and before new admissions. It hands the window an immutable
snapshot of the connected tree at each update. The stored markup
remains the original source.

`Ctrl+Shift+J` toggles scripting for the page's site within this
window. It applies after redirects by scheme and host, across ports
as for Strict cookies. The worker checks this before the scripting
parse and any external script request. A disabled site uses the
ordinary parse, with `noscript` content. Scripting snapshots hide
that content in the user-agent sheet (td-page/DESIGN.md).
The key cannot override `--no-script` or a document policy.

Changing the switch stops current tasks and any outstanding
navigation, then reloads through the ordinary path including the
prompt before sending a POST again. A download offer (§5) stays
in place without a reload. Kept pages on that site give
up their sessions and reload when next shown. The status row
names a disabled site. The window budget holds up to 64 disabled
sites per mode. A private window starts with separate choices
and discards them on leaving private mode. Nothing reaches disk.

The site menu (Ctrl+I) offers `Allow scripts from other sites here`
for an HTTPS page with JavaScript enabled. The choice starts off.
It applies to the final document's scheme and host across ports,
independently of its base URL. The same reload and retirement rules
apply. The window budget pays for these choices. Private mode starts
with none and forgets them when it ends. The trial cannot override
the site's main JavaScript switch.

Only a fetched 200 reply with one explicit `text/html` type, no
Content-Range, no encoding override and a complete decode fits this
path. Source, reader markup and td-web's own pages stay script-free.
The navigation thread parses each enforcing Content-Security-Policy
field on the final response, in order. Only a response with such a
field needs header policy storage. It uses the renderer's page pool,
under the policy limits in td-js-web/DESIGN.md. The renderer intersects
these fields with all meta policies, even ones after an eligible script,
before gathering any source or running code. A refused field or failed
allocation disables script. Report-only fields have no effect. The
browser sends no reports.

The supported CSP subset is defined in td-js-web/DESIGN.md,
"Policy-aware admission". For an inline hash check the browser takes
SHA-256, SHA-384 or SHA-512 of the exact UTF-8 source with td-primitives
and writes standard padded base64 with td-encoding into a stack buffer
of 44, 64 or 88 bytes respectively.
The ordinary origin, redirect, blocking, MIME and decoding checks
still apply. A policy cannot override the site switch. This subset
does not enforce CSP on ordinary browsing.

An admitted page can compile strings with `eval`, function
constructors and string handlers for timers. Every enforcing
policy that has `script-src` (or, in its absence, `default-src`)
must list `'unsafe-eval'` there. A nonce or a permission for script
elements alone cannot override a refusal. A policy with neither
directive places no restriction on strings. The renderer sends
the effective permission with each call into the page engine.
The code uses the page's heap, time and host permissions. It
cannot read private fields or visit records. Workers still have
no permission to compile strings. Handler attributes stay inert.

On a page with script the browser also applies:

- `base-uri`: the first `base` element with an `href` counts only when
  every policy allows its URL, at startup and after each DOM change.
  Refused, it leaves the page's
  address as the base; no later `base` takes its place. The engine
  judges the base and hands on the URL it judged
  (`StoredSession::base`, `Tree::base`), never the text, so links,
  forms, pictures, sheets, fonts, icons, scripts and `baseURI` have one
  and the same.
- `form-action`: every policy must allow a form's target and each
  redirect of its navigation, for a GET as for a POST. A refused form
  is not sent and the status row says so. The lists go with the
  navigation (`fetch::Forms`), past the page, to a retry, a parked tab
  and a retained POST sent again, and so does the upgrade below. The
  saved session has no place for them, so it leaves out a tab whose
  form's navigation was cut short. A security key is offered, and its
  answer sent, only where every policy lets a form go to the root of
  the page's origin.
- `upgrade-insecure-requests`: scripts, imports, sheets, pictures,
  fonts, `fetch`, `XMLHttpRequest` and forms that name `http` are asked
  over `https`, each redirect too, before any other rule judges them. A
  link is upgraded only to the page's own host and port, the schemes' own
  ports counting as one. An address of
  this machine is left as it is. The byte the upgrade adds leaves no
  address at the length limit on `http`: it is asked over `https` or not
  at all. A form so upgraded needs no prompt before it is sent. A host
  without `https` fails; nothing falls back to `http`.

See td-js-web/DESIGN.md for the script queue,
exceptions, DOMContentLoaded and promise checkpoints. If admission,
execution or the first snapshot fails, the ordinary parse still has
the original source. A failure after admission uses embedded styles.

Modules and external classics without `async` run in the same queue
as inline classics, in document order. Modules have distinct scopes.
Top-level await can resume in another task, including a Fetch or import reply.
The queue moves on
after the current job checkpoint. All grants including Fetch and
Web Storage follow the same rules as for classics.

Before gathering blocking sources the render thread lays out a
read-only preview of up to 64 KiB of text within an 8 MiB child of
the page budget. It uses the parsed tree, omitting hidden elements,
form controls, templates, styles and scripts. The preview has no
author styling, links or subresource requests. CSS alone cannot hide
text in this view. With no text or no room for the preview the prior
page stays. Otherwise the window advances history once, with the
answer's URL, fragment and POST restrictions. It shows the parsed
title and names the final URL in the status row. The finished layout
replaces the preview in that entry. The profile records one visit
with the final title, or the preview title if stopped. A change of
private mode settles a pending visit under the mode that displayed
it. Stopping leaves its text readable. Parking stops the wait and can keep the text with
the tab.

On HTTPS, after the policy check and before executing any code, the
navigation thread gathers non-async external classics, then the
module graph for the parsed queue. It resolves script sources and
inline static imports against the first HTML base href or the final
document URL. An invalid base precludes external sources. An external
module resolves its own imports against its final response URL.
Outside the CDN exception and site trial below, each hop must match
the document's scheme, host and effective port. These requests use the subresource
cookie rules. Every source is checked for blocking as a script and
sends no referrer. An external script with a charset attribute
makes no request.

On any admitted external classic or module, including async entries,
an `integrity` attribute requires a matching digest of the complete
response bytes, including any UTF-8 BOM. The whitespace-separated
values use padded standard base64. Of `sha256-`, `sha384-` and
`sha512-` in increasing strength, only the strongest algorithm named
counts. Any matching digest of that kind suffices. Unknown algorithms
and options after `?` do not grant a match. With no readable digest
of the strongest supported kind, even for an empty attribute, make
no request. A mismatch fails that element before its source or
imports are used. Inline script elements with this attribute are
unsupported and left out. The site information counts unsupported
forms and failed loads under their usual reasons.

A parser-inserted synchronous classic can name a CDN with a canonical
absolute HTTPS URL on another origin, a bare or anonymous `crossorigin`
attribute and an `integrity` pin as above. Every enforcing
policy must allow this source (td-js-web/DESIGN.md, "Policy-aware
admission"). Use the public CORS GET path with the document origin,
no cookies sent or kept, no redirects, the same script slots, deadline,
body and memory limits. Require the strict response checks below.
The code runs with the document's authority. Its external referrer
grants no import from another origin. This exception remains available
with the site trial off.

With the site trial on, parser-inserted classics including async
can load from another origin. A plain script uses a public GET with
no Origin and observes Cross-Origin-Resource-Policy as for a picture.
An anonymous crossorigin script needs CORS as for a font. A foreign
script with integrity must use that CORS path. Never send a credentialed
request across origins. The site permission also covers modules
in markup, including async, and static and dynamic imports. Each
module request uses anonymous CORS off origin, even without a
crossorigin attribute. An element asking for credentials stays on
origin.

The site trial also admits external classics and modules made by
`document.createElement` under the same checks. This includes
same-origin files. Capture the source and attributes the first
time the element is connected with a usable source. Serve these
requests on the import worker after parser async scripts. They
do not delay or repeat the document load event. A policy with
`strict-dynamic` in its effective element list permits these
directly created elements. Other policies still apply at each
hop. Imports receive no such permission. During a classic script,
`document.currentScript` gives its element unless the element
was in a shadow tree at the start of execution.
Generated inline text, fragment markup including `innerHTML` and
copied elements stay inert.

The initial URL and every redirect (§4) each require HTTPS after
any policy upgrade, public reach, a pass through script blocking and
permission under every enforcing policy (td-js-web/DESIGN.md,
"Policy-aware admission"). None sends a referrer. The first hop
off the page's origin and all following hops send and keep no cookie,
including a redirect back. Each script has the same strict type,
integrity, time, slot and memory checks as a local source. No
speculative requests precede these checks.

Allowing a script trusts it with the page's rights. It can read
page text, act in the person's account and send data to a public
HTTPS server. It cannot read private form edits, passwords, marked
card fields or selected files. Script element errors expose no
foreign diagnostic text.

On HTTPS, parser-inserted `async` external classics and `async`
modules, including inline modules, run as later tasks. They use the
import worker and its admission checks below, in document order after
`DOMContentLoaded` and ahead of dynamic imports. The window can
show the first layout and run timers while a script loads. An inline
classic ignores `async`.

An external module is identified by its resolved request URL, shared
across the page. Reuse requires permission for the whole redirect
chain, including intermediate hops, under the new request's own
policy and credential mode. Imports inherit no element nonce.
Inline modules remain distinct. `import.meta.url`
gives the final URL of the module or, for an inline module, the
document. It includes the query and excludes the fragment. A module
reference naming a fragment is unsupported. The same resolver
refuses a fragment on an async classic URL. This includes empty
fragments and both kinds of script-created source. A synchronous
classic strips a fragment before fetching.
HTTP admits inline classics and self-contained non-async inline
modules only.

An admitted HTTPS page can name dependencies with an inline
`<script type=importmap>` before its first module. The bounded
`imports` and `scopes` subset in td-js-web/DESIGN.md applies to
static dependencies, re-exports and dynamic imports. An unmapped
bare name fails. Maps must pass the page's inline script policy.
They grant no fetch permission and never rewrite a script element's
`src`. All mapped requests still pass the site's script permission,
CSP, redirect and response checks.

An admitted HTTPS page can request more modules with `import()`.
An inline script resolves against the original document base. An
external classic or module resolves against its final response URL.
Imports extend the same module map and use the same source checks
as the static queue. An unavailable module rejects the promise.

Only a complete 200 with a single JavaScript MIME type qualifies.
The strict response check in td-js-web/DESIGN.md applies. The only
accepted media parameter is a UTF-8 charset. Require valid UTF-8.
For a classic also require that label, a UTF-8 BOM, a UTF-8 document
or ASCII under the Windows-1252 fallback. A missing or refused source
or dependency queues an error on the affected script element and its
inline text never runs. If discovery terminates, the renderer uses
the ordinary markup fallback before any execution. The script
budget holds admitted text, including external modules retained for
later imports. The renderer sends new modules incrementally to the
document's site process (td-js-web/DESIGN.md).

The browser side of a scripting session, including its live
document, has a 32 MiB child of the page budget inside `PAGES`.
Site heaps count separately (§3). A separate tree child
bounded by `MAX_TREE_BYTES` plus metadata holds the sequence of
immutable snapshots. A task borrows the displayed document through
a shared handle. A new snapshot reuses unchanged node blocks from
that document on the same budget, without retaining the previous
snapshot. A changed document gets new tree tables and projected
controls. Paint-only refreshes can share the immutable tables.
The host uses UTC, millisecond clocks and separate keyed
hashes for engine keys and Math.random. Pages and dedicated workers
get random bytes for crypto.getRandomValues and randomUUID separately
from the system via td-primitives. The host accepts a byte count up to
65,536 per request. Failure gives no bytes and has no fallback. Only
HTTPS documents and their workers have randomUUID.

The navigator object gives the same td-web user agent as the HTTP
request. Its language is en-US, as in the engine. The browser has
no explicit offline mode. onLine reports possible connectivity
without probing the network or reading any site state. Only a page
has navigator.credentials.

The host disables compilation of strings and printing. The window
grants storage and cookies (§6) alongside DOM and events. There is
no direct script access to private form edits, the profile, files,
navigation, windows or clipboard.

Script pages expose the bounded Canvas 2D subset in td-js-web.
Each snapshot projects HTML canvas sizes and bitmaps to td-page
(`Tree::with_canvases`). Pixel edits alone can publish an update.
Startup measurements read sizes only. Measurements eligible for
publication also keep immutable pictures for scaling and clipping.
There is no network or file access through this surface. Pages
without a script session keep the element's fallback content.

A scripted HTTPS page gathers initial stylesheets after synchronous
startup and before any later task. The first snapshot supplies the
base and the sheet list. Each linked or imported sheet requires the
page's style permission (td-js-web/DESIGN.md, "Policy-aware
admission"), judged again at each redirect. Imports from inline style
elements also require no effective style directive. This includes style
text set by startup scripts. Skip all data URLs. Every hop is HTTPS
and uses public reach and stylesheet blocking. Require a 200 response,
no Content-Range and one explicit text/css type. Use the stylesheet
count and byte limits below. Start the single STYLE_WAIT interval when
the first scripted snapshot returns its sheet list to the fetch thread.
Startup may have changed both the base and the requested sheets.

A link with an `integrity` value needs one that
`subresource::integrity` reads (SHA-256, SHA-384 or SHA-512); without
one nothing is asked. The body must have a digest of the strongest
algorithm named. Such a link, and one with `crossorigin`, takes
another origin's answer only when CORS grants the page's origin:
whether a digest fits would tell a script of bytes it cannot read.
"Other sites on a page with script", below, holds for the rest.

An edit preserves the collected sheets when the judged base and every
earlier sheet input remain unchanged and in relative order
(`Sheets::preserves_sources`). A removal, reordering or change of any of
these inputs cancels pending additions and drops the collected set for
the rest of the document's lifetime. F9 preserves the set while hiding
author styles. Embedded styles update without starting new imports.

For links inserted into that list, the render thread continues the
settled collection one link at a time. When history is disabled,
resolve links against the original document URL. Decide whether
an empty collection is valid at startup, before new embedded
styles can appear. Queue at most the preserved tree's links. The
original fetch count, address and byte budgets apply across all
edits. Links beyond the fetch count still receive an error event. A link and its
imports share one STYLE_WAIT from the first poll, one outstanding
sheet slot at a time and the usual sheet worker, blocking, redirect,
policy, MIME and integrity checks. A link without a CORS request or
digest stays on the page's origin, including its redirects and
imports. Otherwise require a grant for every other origin, including
for imports. These links have no passive cross-origin mode.

An answer takes a background turn beside timers, images and script
requests. Only the render thread decodes it. After settlement install
the continuation before delivering a trusted load or error event to
the attached link. A failed or omitted import counts as an error.
Measurements in a handler use the updated cascade. Stopping the
script or leaving the document cancels the request.

Each displayed snapshot may load raster img elements including
srcset and picture candidates, and page fonts. Every hop must be
HTTPS and pass the page's image or font permission in
td-js-web/DESIGN.md, "Policy-aware admission", under the same public
reach and list blocking as sheets. Fonts declared in inline CSS
require no effective stylesheet directive.
The usual picture and font waits, slots, byte budgets, decoding and
settlement rules apply. Require status 200, no Content-Range, and
one explicit supported raster or font type. Skip data URLs and
CSS backgrounds. Inline SVG in the connected tree is the page's own
markup and needs no image permission.
Paint these drawings from their snapshot without external resources.
Stop new attempts and redirect hops when the script stops.

**Other sites on a page with script.** Pictures, style sheets and
fonts come from any HTTPS origin the page's policy allows, as they do
on a page without script; the page's own scripts are held to the rules
above. The other site learns the person's address, the time and the
URL asked, and nothing of the page:

- A request to another origin than the page's, though of its site,
  and every hop after one, sends and keeps no cookie. None sends a
  `referer`.
- A picture or sheet (`RequestPolicy::passive`) sends no `origin`
  and needs no CORS grant. `cross-origin-resource-policy` is
  honoured: `same-origin` keeps the answer from the page, `same-site`
  too off its site. It holds for the answer of each redirect, and two
  such fields count for none, as Fetch has it.
- A font (`RequestPolicy::granted`) sends the page's origin, `null`
  once a redirect has left another origin, and is used only when
  `access-control-allow-origin` names it or is `*`.

A script reads none of the bytes. An answer that is not of the
expected type is dropped, so no page, JSON or script passes as a sheet
or a picture. `drawImage` and `createPattern` take only a canvas;
there is no `createImageBitmap`, `naturalWidth`, `complete`,
`currentSrc`, `document.styleSheets` or `sheet`. No `load` or
`error` event reports another origin's image or the result of a
passive stylesheet request. Only appended links can report sheet
results under the same-origin or CORS checks above.
Performance entries cover only the page's own marks and give no
resource timings. Before exposing any such foreign results, mark
other origins' pictures and sheets, taint the canvas and hold the
rules of a sheet not granted by CORS from script. A script
does learn sizes and computed styles, as in every browser; since the
request carried no cookie, they are what the site answers anyone. No
subresource is cached, so none tells of an earlier visit.

The trial starts off. The owner plans to enable other sites' scripts
by default after a trial of classics, modules and scripts added by
script, measurements that show the memory suffices and no open High
finding on the engine or its confinement. Ask the owner before that
change. Passwords stay hidden from all scripts
(td-js/DESIGN.md, "Pages and frames"). [Embedded pages and openerless
tabs](FRAMES.md) proposes how to add frames, pending a decision.

**Scripts not run.** Every script element of the page's markup counts as
not run until it is told to have run (`left_out`), so none is missed,
whichever way the page went: a time run out, no memory, a thread not
started, a page shown without the work of its scripts, where even those
that ran count. An async one still to come counts once the page's
scripts are stopped. Not counted are an empty element, one in `noscript`,
and those of a page whose scripts td-web does not start at all: one not
answered with 200, not `text/html`, read in an encoding the person chose,
or cut short.

A script created with `document.createElement` also counts once when
it first tries to load an external script in a connected tree
(td-js-web/DESIGN.md, "HTMLScriptElement"). This includes modules
added by an inline loader. Resolve the source against the page base
and apply any HTTPS upgrade before identifying other sites in the
panel. With the trial off, make no request and give the element
an error event. With the trial on, report a refusal or failure as
for a parser async script. Load and error events expose no script
exception text.

The count is exact: a script ran only if the engine that was to run it
says so. The reason is the best known, and "did not load or run" where
a path gave none, or the text does not compile: it is another site's;
the page's policy forbids it; it is a separate file and the page or the
file is without `https`; it has an attribute td-web does not support; it
did not load, is no script or is over 4 MiB; it did not come within 30
seconds; or its request was refused. A module that lacks
an import has the reason that import was not had. A script the filter
lists block counts as a blocked request alone, and a refused `import()`
is the script's to handle. When a policy holds a rule td-web does not
know, nothing runs and that is said instead, if the page has a script.

The status row gives the count, and how many are other sites', after
the blocked requests. When memory exhaustion stops startup or a later
task, it says `script stopped: out of memory`. A rejected import can
leave the session running. The row leaves out those the page's policy forbids,
which are no loss. A script failure in the status row points to Open
in Firefox in the `F10` menu. Site information (`Ctrl+I`) gives a line for
each reason and names up to three of the other sites' hosts, which is
what its 13 rows hold. The counts live in the page's `Tally`.

Settled images with unchanged inputs and fonts with unchanged sheet
sources remain available across tasks. A task uses these resources
for both private measurements and publication. The window waits for
the task before consuming new answers. A new base affects both.

Each picture collection keeps its requests and results for one
displayed snapshot. Changed image inputs (`Tree::same_images`) or an
icon edit cause the window to match entries before retiring the old
collection. Keep a raster request or its result only if its full node
identity, selected sources and judged base survive. A removed or
changed source loses that request and its pending event. A late
answer cannot become another element's picture. All collections of
one scripted page share the same pictures budget and stop signal.
The six picture slots refill as work finishes. There is no lifetime
count of picture attempts or revisions. The ordinary per-candidate
fallback, response, decode and displayed-set limits still apply.
The status row counts missing pictures as for other pages.

For a connected HTML `img`, an eligible same-origin load or failure
can send one non-bubbling `load` or `error` event. A policy refusal
needs no request. No handler gets activation. Escape also stops the
script while a watched image or its event is pending. A successful
load waits for settlement and layout. Skip delivery without listener
interest. The window selects one result at a time in rotation with
downloads, sockets, fetch responses and timers. It makes no request
for a detached image. An event cannot expose the result of a
request that crossed origins, even on a return hop, refusal, retry
or fallback. These restrictions also apply to newly created images
and later edits to `src`, `srcset` or a picture source.

Changes to sheet sources retire the font collection. The same page
can still collect at most eight font sets and attempt 16 font fetches
including retries. A refused font set leaves system fonts.

A font fetch can disclose the page's origin, even before the remote
site grants access. The scripted document's network
allowance therefore stays in force regardless of how many fonts the
decoder can admit. When one scripted font request starts, rules already
waiting in the same revision for the exact same URL under the same
cookie policy share that reply. Each can try its own next source if it
fails. There is no cache between revisions or credential modes.

Element geometry reads (td-js-web/DESIGN.md, "Synchronous
measurements") run on the render thread. The host lays out a private
copy of the live tree and public controls with the task's viewport,
scale, base fonts and style choice. Startup reads use embedded styles
and zero scroll. Later tasks use the displayed page's scroll at dispatch
and the collected sheets when their sources still match. Reads initiate
no requests. A root in standards mode or the document's first body
in quirks mode with block geometry reports the CSS viewport for its
client dimensions. Other measurements use
`Laid::client_box`, including its limits for inline bounds.

Before measuring a box or reading computed style, rule out nodes
excluded by the live HTML projection. A descendant of an inline
SVG drawing, for example, has no separate box or declaration. Such
reads return empty geometry with the task's viewport dimensions or
no style, without building a private snapshot. The drawing itself
and children of an open shadow root can still require layout.

A task retains at most one private layout. Equal present versions
permit reuse. For a later private read with fixed picture inputs the
host may also verify the unprojected edits with LayoutSource::same_boxes
(td-js-web/DESIGN.md, "Synchronous measurements"). When a picture set
is available, changing SVG content could change whether intrinsic image
sizes are used. Require that there were no prior drawing candidates or
that the candidate lists differ and will still differ. The version
eligible for publication stays at the exact snapshot. Its tree shares
unchanged blocks with the displayed document.
The binding charges tree,
line and fragment visits. The render thread checks cancellation between
pipeline steps and during box scans. A refused measurement terminates the
task without trying fallbacks. It cannot consume pending edits or
change the window during the task.

The window dimensions, device pixel ratio and matchMedia results
come from the current layout request's media environment including
zoom. They require no forced layout. Resize and media query listeners
use the same observation tasks as box observers.

Layout observations (td-js-web/DESIGN.md, "Layout observers") run
on the render thread after registration and on publication, host
relayout or a change to the current scroll or viewport. A sample
records the root position and the inner view's movement revision
taken with the task's offsets. Moving a box therefore wakes an
observer even without a scroll listener or a DOM edit. The window
coalesces these requests with at least 16 ms between successive
deliveries. When both are ready, observations alternate with other
script work. The same foreground and input gates apply as for timers.
An unchanged view needs no wakeup. The worker can sample a matching,
clean published author layout without pictures or canvases. Otherwise
the usual private measurement and termination rules apply. A callback
edit invalidates that measurement before any subsequent forced read.

Block content sizes and offsets come from the content and padding
boxes. Intersection clips a block's border box by the same outer
overflow clip used for painting. Fixed boxes keep viewport coordinates.
Elements represented only by inline fragments have no content size
and use the union of their borders without per-fragment clipping.
An absent box is outside the viewport.

After an update task finishes with pending edits, the renderer
may publish its last private layout. This requires an exact
present version, the same view and author style choice, unchanged
sheet and image inputs and the same canvas revisions. The renderer
checks the page and only then acknowledges the snapshot. It reuses
the same tree, cascade and geometry. Each task holds its own fixed
font, picture and style inputs throughout. Startup, disabled author
styles and unsupported changes take the usual snapshot path.
A changed viewport still triggers the window's ordinary relayout.

When there is no final measurement and the task changed only canvas
pixels, the render worker may instead refresh the displayed layout
with `pipeline::canvas_page`. The task must start at the session's
clean published version. Only the canvas revision may differ at the
end. The displayed author layout must match the tree, page budget,
viewport, scale, body face and page fonts. A picture set or any
picture candidate, including an inline SVG, rules out refresh.
An intervening detached draw that changed the version also requires
one regular snapshot before refresh can resume.
The worker checks each canvas's identity and dimensions, shares
the immutable document, cascade and geometry, then fits and publishes
the new bitmaps. It acknowledges only a complete refresh against the
exact final version. A failed check or refusal takes the normal
snapshot path. Cancellation suppresses publication.

The ignored release test `measure_canvas_refit` pairs identical
300 by 150 canvas draws on pages of 32 and 1024 rows. It alternates
the order of a forced full update and a refresh over 20 pairs,
checking geometry reuse and pixels. It times the click through
publication, excluding navigation and compositor paint.

A task that only changes live text, search or checkbox values
can publish through `pipeline::control_page`. It requires the
same clean baseline, matching author layout and fixed inputs as
for canvas updates. It also requires the absence of canvases and
of selectors using :placeholder-shown.
Only the control write count may change. The worker reads each
public input again by full node identity. The display values live
apart from the markup used for selectors, intrinsic sizes and
layout. They share the document, tree tables, cascade and geometry.
A refusal falls back to a full snapshot. Cancellation and the
final version check apply before publication.

The ignored release test `measure_control_refresh` alternates 20
pairs of clicks changing a text field and checkbox with and
without reuse, on pages of 32 and 1024 rows. As with canvas it
times through publication. Separate tests compare rendered pixels
with a full snapshot, including after resize.

For both forced measurements and final publication the worker can
try `pipeline::text_layout` over a newly projected tree at the same
viewport, scale, fonts, author style choice and page budget. This
requires unchanged sheet and image inputs with no picture candidates,
picture set or canvases. Text-only changes with stable selector inputs
share the cascade. A small ASCII counter edit with matching scalar
advances can keep geometry as well (td-page/DESIGN.md). Refusal takes
the ordinary path. The ignored release test `measure_counter_refresh`
compares 20 alternating pairs of click-to-publication times with and
without reuse at 32 and 1024 rows. Pixel tests include forced layout
and fallback to full style or layout.

The window always accepts the updated tree and marks. It may skip
requesting a new frame for a background change when no marks,
editor, hover, title, history or status notes change and td-page's
paint spans prove identical visible text on shared geometry. Any
pending redraw survives. Scroll clamping during publication also
requests a frame if it moves the view. Scrolling reveals the new text.

Forced and final layouts admit the displayed snapshot's declared
charge beside their own, counting shared style and geometry once
(td-page/DESIGN.md, `pipeline::text_layout`). The same bound applies
through a full style or user-agent fallback.

`getComputedStyle` reads that same private layout. The host lends
the first box's computed declaration when td-page retains one.
For a node with block geometry it also gives the used padding and
margin on every side and the content or border dimensions according
to box-sizing. Non-applicable table margins and padding retain
their computed values. Other elements with boxes, including ordinary inline
text containers, have computed values alone. Hidden elements without
a box and detached elements have no declaration. See td-js-web/DESIGN.md
for supported properties and live reads.

The ignored release test `measure_script_application` exercises
script-enabled navigation with local replies for a page, two modules
and one stylesheet. It measures through layout and then times a click
that changes a class, reads computed width and geometry and updates
text. It reports the median and 95th percentile of 20 samples each
at 32 and 1024 rows. The times include polling the browser worker
with a thread yield between polls and no artificial sleep.
They exclude window construction, real network service and painting.
The ignored release test `measure_final_read` alternates the same
click with a variant that updates the text before its final geometry
read, reporting the two sets of click timings separately.

**Same-document history.** A scripted GET document starts with the
address after redirects and its final fragment, within the browser's
64 KiB address limit. Even with scripting off, a redirect to a different
origin drops any inherited fragment before it can enter the new
origin's history. A fragment named by that redirect belongs to the
destination. The live session owns up to 64 entries and their
state objects. Script can change the address within this origin
with pushState or replaceState, follow a fragment via location.hash
and traverse this list. It cannot traverse the tab's other pages.
Any navigation begun as a POST stays outside this grant. It retains
its original address and the usual rules for sending a form again.

The renderer passes the current address, entry number, revisions and
step counts to the window after each task, even without a DOM edit.
The window checks the original origin. Back and Forward step here
first, leaving reader view or cancelling a pending navigation when
needed. A task already running may finish before the step. One slot
holds the latest step or fragment and supersedes an old default
action. The window drops a queued fragment if its base URL changed.
It uses td-js-web's escaped_fragment to compare names and enforce
the byte limit on the complete address. A render task delivers
the resulting events. A
new push clears forward history. A followed same-document fragment
scrolls to its target. Address changes via state alone do not scroll.
The window remembers the last 64 scroll positions by entry number and
restores an anchor where it survives. Positions and current address
use the page budget. Leaving a document retains only the current
entry as an ordinary GET. A parked tab keeping its page also keeps
its live list.

The address row, link resolution, copying and bookmarking use the
current entry, also while a navigation the page began is out (§8, "What
the address row names"). An address edit in progress stays in the row
until the person finishes or leaves it. A change of address cannot
redirect the default action of a pending link click. document.URL,
document.documentURI, location and Node.baseURI follow the live
address (td-js-web/DESIGN.md). The referrer is empty. The profile
visit, form submission, cookie grant and resource requests still
use the original fetched document. A local traversal makes no visit.

**Script navigation.** Only a scripted GET document with the live
history grant can ask to navigate through location. This includes
the href setter, assign, replace and reload. A same-document
fragment stays in the renderer. A change of fragment scrolls to
the target even on a replacement. One request to leave the page
can come back from startup or from any successful task, whether
or not it changed the layout. The window validates the absolute
HTTP or HTTPS URL and separates the fragment. Reload must name
the live entry, including any address written by pushState.

Each such request uses the current tab and a fresh GET. A script
cannot replay a POST, open a tab or read a previous page's address.
The request has public reach, uses cross-site navigation cookies
even for the same host and passes the usual blocklist checks.
As a precaution this first implementation applies the page's
form-action and upgrade rules to Location as well, including each
redirect. A refused target reports the policy decision. Replace and
reload bypass the document cache and retain the current history
slot. The address row continues to name the page shown.

The window honors intervening input, browser prompts and pending
history steps before a script request. A running task cannot take
navigation away from the address row. While editing a private field,
only a click on a link or button can navigate away, even when its
handler cancels the default action. The same target must still be
under the pointer when the handler finishes. A direct form or
credential request takes precedence. The next navigation
uses the ordinary asynchronous loader and retires the initiating
script, so Escape stops a chain even if the source set a timer.
Other Location components, navigation from POST documents and
script-controlled new windows remain unavailable.

Only an admitted HTTPS page whose policy permits same-origin
connections gets `fetch`. Its references resolve
against the final document URL, independently of the element base.
Fetch and asynchronous XMLHttpRequest admit GET, HEAD, POST, PUT,
PATCH, DELETE and OPTIONS. Every hop
requires public HTTPS reach and passes the blocking check (§4).
Userinfo and unsupported schemes fail. The host supplies Origin on
all but same-origin GET. A UTF-8 text, byte, Blob, URLSearchParams or
FormData upload of up to 1 MiB reduces the 4 MiB reply limit by its
length. FormData sends a multipart snapshot of script-owned data
and public controls only. The browser never hands a chosen file to
a script or adds it to the script's upload (td-js-web/DESIGN.md,
"Asynchronous Fetch"). Native form submissions keep their own files.
The browser checks media labels for printable ASCII and refuses
leading or trailing spaces. A 301, 302 or 303 converts POST to GET
without a body or media type. A 303 also converts PUT, PATCH, DELETE
and OPTIONS. Other redirects preserve the method, body and type.

Same-origin mode and any enforced CSP require the document's exact
origin at every hop. Validate script fields again before use. Drop
forbidden request fields and user-agent in the binding and reject
a list that still contains them. The service accepts lower-case ASCII
letters, digits and hyphens in request names. Count the host's fields
against the same 64-line limit. Each line fits 8192 bytes including
framing, except the host's single Cookie field whose value may reach
48 KiB (§6, "Cookies"). Strip Authorization on a change of origin and
body fields when a redirect changes the method to GET.
Cross-origin GET, HEAD and POST are simple only with simple fields.
Use the [Fetch safelist](https://fetch.spec.whatwg.org/#cors-safelisted-request-header)
for Accept, Accept-Language and Content-Language, a single bytes
range with a start and Content-Type of text/plain or
application/x-www-form-urlencoded, optionally with `;charset=UTF-8`
(ASCII case insensitive). Also accept multipart/form-data in the
binding's form with a boundary of td-form-data- followed by 32 hex
digits. Keep the 128-byte value limit.
For each other cross-origin hop, first send an OPTIONS preflight
without cookies or upload. Keep the same slot and deadline and cap
its body at 64 KiB. Refuse redirects and non-2xx statuses. Require
the requested non-simple method in Access-Control-Allow-Methods
and permission for every non-simple field in Access-Control-Allow-Headers.
Send just their names in sorted order. Wildcards never grant
Authorization. Compare methods exactly and header names ignoring
ASCII case. Require valid HTTP tokens throughout each list.
Cache no grants.
Every cross-origin response, including a preflight or redirect,
must have one Access-Control-Allow-Origin field matching the sent
origin exactly or a wildcard. After a cross-origin hop the remaining
requests send Origin null and continue to require a CORS grant.
Credentials default to same-origin, and include has that same ceiling.
Omit sends and keeps no cookies. Neither does the first cross-origin
hop, even on another port, or any hop thereafter.
Fetch and XMLHttpRequest use the redirect limit in §4 and reject
a redirect with multiple locations. In error mode Fetch rejects
any redirect status, even without a Location (Fetch §4.4).
Neither sends a referrer.
Only the final response's headers can reach script. Always withhold
Set-Cookie and Set-Cookie2. After any cross-origin hop, allow only
Cache-Control, Content-Language, Content-Length, Content-Type,
Expires, Last-Modified, Pragma and fields Access-Control-Expose-Headers
grants. Apply the same exposure checks to long and short fields.
A wildcard grants all except the cookie fields. A
malformed list grants nothing. Deliver the bounded body unchanged. Text and JSON reads decode UTF-8, replacing malformed
sequences and stripping one leading BOM. Binary and Blob reads keep
every byte. HTTP error statuses resolve normally. Denied,
late or malformed responses reject with a network error. See
td-js-web/DESIGN.md, "Asynchronous Fetch", for the JS surface.

For same-origin Fetch GETs the host requests a public HTTPS stream
with no automatic redirects. XHR, other methods and any hop after
leaving the origin use counted replies. An intermediate stream closes
before the next hop. A bodyless status releases the socket at once.
Only the final admitted head resolves the promise. A later transport
failure errors the body. There is no retry as a counted GET.

A live body keeps the script worker and its slot, sharing the 30 s
deadline with the initial queue wait, redirects and body transfer.
The broker dial uses td-fs with a deadline of at most 250 ms. Socket
reads and writes check cancellation at most 100 ms apart while blocked.
The worker reads the first frame into its fixed 64 KiB scratch
after publishing the head. An immediate end releases even an unread
empty stream. Hold any first data there until the renderer asks.
Take further frames on demand, coalescing complete frames already
buffered locally up to that cap.
Only one budgeted chunk waits for the renderer. The worker waits for
its delivery before another pull. The render lane alone delivers
frames and settles reads. The window uses 1 ms polling through a
burst, returning to the loading cadence after 100 ms without a frame.
The window registers cancellation before posting the header task.
Rotate among ready streams. The window serves one ready class per
turn, cycling through downloads, sockets, request completions and
due timers. Aborting or cancelling the last reader closes the socket,
as does cancelling the page.

An admitted HTTPS document with this grant and no enforcing CSP
may also open WebSockets (td-js-web/DESIGN.md, "WebSocket host
interface"). Only the displayed page starts a connection. Require a
canonical WSS URL matching the document host and port. Check this
again at handoff and apply blocking (§4). td-fetch-client asks the
fetch service to enforce public reach, TLS, the opening handshake
and framing. The service must supply the requesting HTTPS origin.
Failure to negotiate this protocol fails the connection.
Permit no redirects, cookies, subprotocols or extensions.

Four worker slots per window are separate from the twelve requests.
A worker holds its slot until exit, even after cancellation. Refuse
a fifth worker. The handshake has 30 seconds on the service stream,
each write two seconds, a partial read 30 seconds and a local close
five seconds including the write. Each worker lends the render
thread one complete message at a time in a reusable 1 MiB buffer.
The queue, buffer and the single outgoing write in flight are all
charged to the script budget.

Poll active sockets on the loading cadence. Rotate among ready
sockets and alternate them with other ready requests and timer
turns. Only the render thread delivers events or hands out writes.
Closing before open cancels the handshake. Escape, navigation,
parking, changing privacy mode and stopping script signal cancellation
without waiting for the renderer or the network. An interrupted
connection reports failure when its page resumes. Publish a terminal
event only after releasing the worker slot so a close handler can
open its replacement.

A scripted HTTPS page without an enforcing header or meta policy
can start up to four dedicated workers (td-js-web/DESIGN.md,
“Dedicated workers”). The live base resolves each URL. Worker
sources require a same-origin HTTPS GET with public reach,
script blocking checks and no credentials, referrer or redirect.
Ignore response cookies. Apply the classic source checks above with
UTF-8 decoding independent of the page encoding. Refuse any worker
response with an enforcing policy. Each source is bounded to 128 KiB.
A refused load sends a generic error. The worker itself has no network
grant.

The renderer hands the window one request at a time. Worker source
requests go first, then Fetch and imports alternate when both
queues have work.
The window starts a subresource worker when a slot is free. An
import lends the worker the module map. One slot covers the new
subgraph, including all static dependencies. Only the renderer
evaluates the result and resumes the promise.
Queue storage and the copy waiting for delivery share the script
budget. The raw response goes before its slot is released. Waiting
for a slot and all redirects share a 30-second deadline. A pending
request uses the loading poll. A reply posts a task under the same
conditions as a timer, with the same layout and click handling.
Escape, starting a navigation, parking, changing privacy mode and
stopping a script cancel the current handoff immediately, even if
the render lane is busy. The worker checks cancellation and script abort
before each hop and on return. An outstanding service call keeps its
slot until it returns. A cancelled handoff on a resumed page fails.
An import returns its map even on failure. Delivery waits for the
worker to release the map, with no lock taken by the window.
Cancellation discards additions and returns their script memory.
The live session keeps a share of the transfer until delivery so a
cancelled window task cannot free the graph. The worker hands its
own share back to the render lane, including when it outlives the
session. An invalid specifier refused before dispatch needs no
worker or slot.

The window measures each page task from the render thread's atomic
start stamp on the window's monotonic clock. The stamp covers all
slices, native callbacks and promise jobs until the task finishes
(td-js-web/DESIGN.md, `PageHost::task_phase`). Loading, queuing and
network waits outside a task spend none of its time. A task running
for ten seconds triggers a status warning with the Escape key.
The warning leaves the task running. Network deadlines still apply.
While the warning is visible, Escape stops that loading document
or the current page's script, even from the address row or a field.
Prompts, choosers and edits in the status row keep priority.

A pointer click posts the hit node's identity
and generation to the render thread on the same lane
as relayout. Only one task runs on a page at once. The window polls
for its answer. A changed document gets a fresh snapshot and layout.
The window drops stale focus, selection and find positions and keeps
form edits by node identity. A link or control must lie on the hit
path at both dispatch and activation, except for label forwarding
("Form controls"). An edited anchor on the same hit path can follow
its new destination as the document's choice. A changed fallback
address during a click, a changed tree for a control, or
`preventDefault` cancels the action.
Writes only to public values preserve submit and public checkbox clicks
when the hit still matches. An explicit request made by clicking the
current editor in this case retains the editor until the request is
handled. The session compares document, canvas and control versions
to certify this case. There is no
image activation or image preview on this path. A link under an
overlay has no hover preview and its unprevented click blurs focus
as a click on plain text does.
A superseding key or press, wheel turn, paste, context action or
cancelled gesture drops a click's default action. Its running script
still publishes, but cannot send a form or open a passkey prompt with
a later gesture. Navigation or a tab switch can cancel the task.
Task cancellation, termination or refusal to publish leaves the last
layout in place and stops that session. The person can stop the
load, click, keydown, timers, Fetch or import with Escape.

Each task reports the kinds of UI events the page listens for.
The window checks this interest before delivery. Form activation,
control state and validation still need the renderer even without
a click listener. An ordinary click or page key without a listener
can take its default immediately.

The primary pointer reports entry, exit, movement, press and release
as pointer and mouse events. Coordinates are CSS pixels relative to
the viewport and page. The page gets no window position, seat codes
or compositor serial. A cancelled press can send pointercancel.
Press and release handlers can repaint before a click. The original
target must still match and a changed destination loses its default,
including a changed fallback address during a press. A layout change
discards the drag's old text anchor. UI notifications wait while a
menu, switcher, prompt or navigation takes the window.
Only the click path can offer activation. Middle and context actions
stay in the window. No pointer capture, touch or pen input is supplied.

Wheel movement at a page point reports travel in lines. The wheel
event cannot cancel scrolling. Scrolling starts immediately. The
document gets one wheel event per input and scroll notifications as
the visible page offset changes, including during the glide. Focus, blur,
focusin and focusout follow public controls and focused links, with no
private target or related target. The window holds at most 64 waiting
pointer, wheel, focus and scroll events per document. Consecutive moves
on one target combine, as do scroll notifications per target. A full
queue omits further notifications with a notice. The renderer checks
attachment and interest again on delivery.

While input delivery waits, each moved box retains a change flag.
Before a layout is discarded, the window saves only the distinct
changed node IDs, up to the same 64-target limit. This record stays
with the document until a layout is present and input is accepted.
Overflow or refusal reports the same omission as a full input queue.

A script can request focus on a public text or search field, checkbox
or link in the displayed focus ring. A blur request must name the
focused element. The window shares only that public focus and the
page offsets in CSS pixels as of the start of the task. A password,
other private editor, draft prompt, menu, drag, address row or other
window interaction prevents a script from taking the keys. Check
the original click target when its handler finishes. A button with
no form action, or a link or button whose default was cancelled, can
focus a public field and scroll. A fragment jump, form action or
validation takes precedence. A click on an editor keeps its own
default action. A synthetic click delivers an untrusted event
with no permission to navigate, send a form, choose files or request
a credential.

After publication, check the last request of each kind against the
displayed tree, including node generation, and the window's focus.
Only the shown page owns requests. New input, leaving the tab, a
navigation or a history step supersedes them. Startup requests on a
new page yield to a fragment or a restored position. A change of
focus discards held page keys and updates the editor. A key's default
edit goes to its original control before focus can change. The normal
focus and scroll events report changes in a later task.

Focus reveals the target unless preventScroll was requested. An
explicit scroll follows focus. Scrolling is immediate and clamped
to the page. scrollIntoView aligns to the top or bottom and moves
horizontally to reveal the target. It looks up block geometry directly.
For an inline, look up only the target subtree's fragments in the
layout index. Report an omission if that one request would measure
more than 16,384 candidates. Align a wide target at the left and
leave pinned targets in place. A laid block of zero width and
height still supplies a position. Neither request moves a nested
scrolling box. Scrolling by the person never waits for a script.


For an inner scrolling box the page can request a position with
scrollLeft, scrollTop, scrollTo or scroll, and a displacement with
scrollBy. Only that element's own range moves. No remaining distance
passes to an ancestor. The same task, focus and input guards apply
as for root requests. Moving a box queues a non-bubbling scroll
event on its element for a later task. A task sees the offsets at
dispatch. Its first geometry read builds a private scrolling view
of the measurement, carrying nonzero offsets by node generation.
This keeps client rectangles and scroll dimensions in the same
coordinates. Editing the document invalidates that view with the
measurement. Private editor contents and cursor positions stay in
the window.

On a scripted page, the document or a focused link can receive
`keydown` and `keyup` for printable characters, arrows, PageUp, PageDown,
Home, End, Space and Shift+Space. Browser commands (including find and
help), selection, private editor keys, clipboard commands and prompt
answers stay with the window. The native window sends the physical
position as a standard keyboard code when known, synchronized Shift,
Control and Alt, and repeat. The semantic control seam supplies a
press and repeat alone, with empty code and no release. Either Space
chord can arrive as a literal space with the ordinary Space default.

The window pairs up to 32 held public presses with their native
releases, omitting further releases with a notice. A release requires
the original target and focus in the same document. Focus loss,
keyboard replacement and browser actions can cancel the pairing.
Up to 32 key events can wait on a running click, edit, key, timer,
Fetch or import reply, charged to the window. Overflow drops the
newest key with a notice.
The window checks the original target and focus before dispatching
each waiting press or doing the default scroll. A cancelled key
does not scroll. A new browser action discards queued keys and any
pending default action.
A page key supersedes a click waiting behind a task. While a click
on a form control is pending, the window drops text, editing keys,
clipboard commands and pastes with a notice to avoid sending private
input to the previous focus. This includes printable browser commands,
the password reveal chord and selection and movement within a field.

The focused public controls admitted by td-js-web also receive
keydown and keyup. For text and search fields these are printable characters,
Space, Left, Right, Home, End, Backspace and Delete. A checkbox takes
Space. Cancellation suppresses the edit. The window applies a default
only while the target remains focused, in the ring and public.
Enter stays with the window. A submit key during a task asks the
person to try again after editing, even from another control in
the form. A delayed key never starts a submission.

Each accepted edit posts the full public value in the page budget,
after maxlength, readonly and field filtering. One input task
publishes any handler changes before the next queued key. A typed
character supplies input data. A deletion, cut or deliberate paste
supplies the resulting value alone. No clipboard object or raw paste
reaches the page. Leaving a field whose value differs from before
the first edit commits change. A checkbox
toggle dispatches input then change. Up to 32 public edits can wait
on a running task, with one more place for a final change event.
The window pays for the queue. At capacity, successive edits to the
last text field combine into its newest value with a notice. Another
field's edit is refused with a notice before changing it. An earlier
publication cannot replace a later waiting edit. Each edit runs in
order before pending presses and same-document traversal, only if
its original control is still connected and public.
Passwords, files, autocomplete purposes other than on or off, text
areas and all other control types stay local on every transport.

The render thread copies public values into each immutable snapshot,
leaving markup defaults intact. The editor, paint, validation and
submission use the same values, with local edits taking precedence
until publication. A matching user edit still counts for minlength
and maxlength, including a paste replacing the same selected text.
Untouched markup, any script assignment (including
the same text) and a reset do not. Carry the edit flag with the value
through both fresh snapshots and control-only updates.
Reset restores defaults by form owner on the render thread
without input or change events. Only on success does the window
drop the matching local edits. A reset request is refused while
the session is busy or stopped. A pending reset holds off Tab and
survives scrolling and repeated reset presses.

A scripted submit button click can be canceled through validation
or its submit event. Ordinary submit actions keep the window's
validation, chooser boundaries and prompts. In addition, a script
can request one public GET from a live click via requestSubmit.
All requests are untrusted node identities. Clear any pending
intent before dispatch and accept one only from a click task.
Discard it on a simultaneous history change, stale hit, changed
base or unsafe publication. The window checks the published HTML
form and any enabled, owned submitter. Only public text, search,
checkbox inputs, buttons and unnamed submit inputs may belong to
the form. Its effective method must be GET, its target empty or
_self and its resolved destination same-origin. Run native validation
and encode the entries from the displayed state. A failed explicit
request does not consume the default click.

A validation-only request from an ordinary submit click can focus
the first uncanceled invalid public field or submit button even on
a POST or a form containing private controls. Verify the clicked
submitter and both controls' ownership. Present native text, using
a generic message for a custom error. This path cannot navigate.
Neither request carries the user's files or passwords. Script-only FileList
assignments never reach the window (td-js-web/DESIGN.md, "Form
validation and requests").

The window keeps the next timer deadline returned with each completed
task, on the session's monotonic millisecond clock. It waits at most
until that deadline when idle and asks for at most one callback per
poll. While a task runs the usual loading poll applies (50 ms).
td-js-web/DESIGN.md, "Timers and microtasks", defines rearming,
clearing and microtask order. Timer layouts retain a focused control
that is still in the ring. A changed text area's editor follows its
markup until the person edits it. A pointer release during a timer queues one
click behind it. The window rechecks that node under the pointer
before dispatching the click.

Worker slices and page-side message deliveries run as timer turns,
round-robin among runnable workers and alternating with other due
timers. The slow-task warning measures each worker slice separately. Browser stop
and handoff cancellation apply to worker tasks and sources too.
Terminating a worker cancels its source request. No worker creates a
thread. An idle worker schedules no timer.

Only the shown page runs timers. Posting waits while the pointer is
down, a navigation or relayout is out, or a prompt or file chooser
is pending. Both the form and bookmark choosers hold off clicks too.
A task still out on navigation, parking or a pending
prompt or chooser is cancelled and its session stopped. Otherwise
a kept page's timers resume on return. A late interval fires once.

**Handover.** The render thread sends a finished layout, or page, to
the window thread, which installs it on its next turn and sends the one
it replaces back to the render thread to be dropped there; a page let
go by a navigation goes the same way. So the last drop of a large page
happens on the render thread, whose arena holds it (§3), never in a
paint. When a relayout lets the old one go first (below), the window
thread decides so as it asks and gives up its references by sending
them with the request, and the render thread drops them before it
charges anything for the new one. The same holds for everything else
the window lets go: a relayout's answer it no longer wants (a
navigation's page arriving first), the page a refused let-go relayout
leaves, and a navigation stopped or overtaken, whose answer channel,
with whatever it holds or is yet sent, is handed over whole; a fetch
thread whose answer the window no longer takes lets the document go
there too. A let-go the full lane refuses is held, `PENDING` (8) of
them, and posted at the window's next poll; only past those is one
dropped on the window thread, which takes a burst of let-goes while
one relayout runs. A post to a render thread that was lost starts
another, as a reply's submission does, and a relayout whose job ends
without answering, as one that panicked does, is answered refused, so
the window never waits on it. The window cancels a relayout it lets go
and takes its answer under the answer's lock, under which the render
thread writes it: a page made after that is written refused and
dropped there.

**Relayout.** What changed decides what is done again:

- `F8` changes the body family (below, "Faces"): a layout only.
- `F9` cascades the page again with or without its own sheets and
  `style` attributes (below, "Without the page's styles"), then lays it
  out.
- A picture arriving (below, "Subresources") changes its image's
  intrinsic size, which td-layout takes with each layout request: a
  layout only.
- A width or a scale changes the environment: the set is compiled
  again from the sheets' text, the page cascaded again, then laid
  out. MDN's cascade takes 0.6 s (td-css/DESIGN.md §8) and its parse,
  compile and cascade 1.1 s (td-layout/DESIGN.md §6), on the render
  thread while the window paints the old layout. Once td-css can say
  whether a change alters which of a set's rules apply (§11), only a
  change that does cascades again. Each relayout lays a picture
  shown at its candidate's density for the width it is for, so a `w`
  candidate's CSS size follows its `sizes`; once no relayout is out,
  the pictures of a page with candidates are chosen again for the
  width, height and scale laid (below, "Subresources", "Choosing
  again").
- A height alone lays the page out again at that height, which
  td-layout gives the root as its definite height, without compiling
  or cascading: height and orientation media queries, and lengths in
  `vh`, `vmin` and `vmax` (td-css/DESIGN.md, "Computed property
  set"), keep answering for the size the page was last styled at,
  until a width or scale change styles it again.
- A page arriving takes every step.
- For a text page, a change of face or scale counts its text again in
  the least viewport (below, "Cuts") before it is laid out, and cuts it
  further where it now passes: a round trip through a denser face can
  leave less of it shown, until it is loaded again.

A recompiled set is charged to the sheets term while it lives, and the
new styled document and layout are charged beside the old ones, which
the window paints meanwhile. td-web decides that as it asks, from what
the old ones hold and the root's headroom, not by trying: it predicts
the new output as the old output times the old viewport's width over the
new one's, at least once and at most 64 times, plus the old styled
document when it cascades again, and the new ones fit beside the old
when the tree, the old styled document, the old output and that
prediction come to at most `MAX_PAGE_BYTES` and the prediction is within
the root's headroom (`fits_beside`). When they do not, the old styled
document and layout are let go first (above, "Handover"), the pane
showing paper and the status row `laying out` until the new ones come. A
relayout refused beside the old ones is refused whole: the old layout
stays shown and the page on its rung. One refused after the old ones
were let go has no old layout to keep, and the page steps down from its
rung (below, "Cuts").

td-layout measures the whole flow on every layout (td-layout/DESIGN.md
§6): a width change of 2 MiB of synthetic markup takes 54 to 67 ms
(medians, synthetic metrics; 105 to 194 ms under a heavier load) and the
eight corpus pages 0.4 to 8.5 ms, on top of the cascade above. Measured
on the cell (a development host, release build, td-page's
`pipeline::tests::measure_pages`), seven of the corpus pages (GitHub's
not fetched) are made, parsed, compiled, cascaded and laid out at 400
CSS px, in 1.7 to 225 ms, and laid out again at 1200 px with the old
layout kept in 1.4 to 207 ms. Over the pinned faces, through the whole
window (`app::tests::measure_window`, a process a page and output),
they are made in 2.5 to 249 ms at 1920x1200 and 2.8 to 251 ms at
3840x2160, and laid out again two thirds as wide, the old layout kept,
in 2.0 to 225 ms and 2.1 to 229 ms, The Guardian's front page the
slowest; td-layout's 2 MiB shapes are made in 78 to 587 ms and laid out
again in 59 to 519 ms at 1920x1200, and in 82 to 646 ms and 89 to 521
ms at 3840x2160, blocks the slowest. So a relayout runs on the render thread,
never the window's, and a resize costs a layout of the whole page, not
of the lines shown. The window thread asks for one and goes on painting
the layout it has, at its own width, cut at the pane's edge or with
paper past it, the status row saying `laying out` until the new one
comes. Requests coalesce: a page has at most one waiting, a newer one
replacing it, and one running is cancelled by its flag when a newer one
is asked for, between elements of its cascade or its layout. The text at
the top of the pane is kept (below, "Places").

**Whole, not windowed.** td-layout can keep only the lines meeting a
window but measures the whole flow for it all the same (its windowed
and full work are identical), so a window would cost a whole pass at
every scroll past it. td-web keeps every line: scrolling is a paint,
and its memory is the layout's output, which the page's budget counts:
68.6 MiB for the costliest 2 MiB shape measured, sixteen-letter
paragraphs, 168.2 MiB for 4 MiB of 43-letter ones at the narrowest
pane, and at most 37.8 MiB for a whole corpus page, tree and styles
included.

### Memory

Pages are held to td-alloc budgets (td-alloc/DESIGN.md, "Owned byte
budgets"): a root, held by the window's `App`, whose limit is `PAGES`
(320 MiB) and room for the budgets' own control blocks, which td-alloc
charges; under it, a budget for each page made, created when its reply
reaches the render thread and limited only by the root, so a page
takes what the others leave. The page shown and the page being made
are both charged while both live, the shown one kept until the new one
is installed rather than let go when a reply arrives, which would give
the new one all of `PAGES` but leave a blank pane when `Escape` stops
it. A page's charges are held in it and returned when it drops: charges
follow ownership. The body a reply td-web does not show keeps for a
save (§5, "Saving") is shared (`Held`). When a navigation crosses
16 MiB, reserve the entire prefix capacity under the root before
growing the buffer. Keep that same charge through background
waiting and rendering. The save worker needs only frame scratch
for the remainder. Other
held replies are charged to the page budget. A save or a
td-pdf-view writer (§5, "Opening a PDF") holds a handle of it, and its
charge is returned when the last handle drops, which may be after the
page is gone and on that thread; it stays under the root's `PAGES`
throughout.

**Owned storage and declared charges.** td-html's document parser holds
its storage in td-alloc owners. td-web passes a child of the page
budget to `parse_with_budget`, capped at `MAX_TREE_BYTES` plus its
control block; it takes no second reservation for that storage. The
parser's cumulative `charged_bytes` remains a separate complexity bound.

td-dom indexes likewise use the supplied page budget through
`HtmlTree::with_budget`; they keep both array charges until dropped.

td-css owns syntax, compiled rules, compute scratch and retained styles
through td-alloc. td-web passes the sheets child to
StyleSet::new_with_budget and the page child to compute_with_budget and
StylePool::with_budget. Shared strings and custom tokens retain their
original child's admission until their last owner drops, including a
computed style that outlives its StyleSet. Dropping the set cannot return
that still-owned charge or move it to the styled term.

td-layout owns its arrays and scratch through td-alloc. td-web passes
the page budget to StyledDocument::shared and to
block::layout_with_budget. The shared styled document owns the immutable
Document without a self-referential borrow. Its arrays and retained styles
keep their charges until dropped; the temporary DOM index returns its
actual admission when construction ends. Outputs retained across resize
count against their common ancestor automatically. Its declared charges
come by owner (`StyledDocument::charges`, td-layout/DESIGN.md §2): the
tree's is the document's own, the same in every styled document holding
it, and taken once; the styled term takes `styled` alone, the input
among it; td-dom's `index` and construction's `scratch` are admitted
only while construction runs. A layout's admission starts from tree and
styled (`held()`), and its `page_bytes` adds any
`retained_output_bytes` and the output; it sees no other styled
document, so one sharing the tree, or kept beside it, is the caller's
to fold into `retained_output_bytes`.

No external reservation covers these owned arrays. Limits::bytes, or a
layout request's own Request::bytes, and Request::retained_output_bytes
still govern the conservative layout admission model, independently of
the actual shared budget. The consumer
must own its input and its additional tree-order and viewport indexes
through td-alloc as well. Any refusal follows "Cuts" below.

| Term | Charged | Ceiling |
|---|---|---:|
| tree | td-html's owned allocation layouts, including parser scratch and growth overlap | 128 MiB, `MAX_TREE_BYTES`, plus budget metadata |
| styled | owned input, boxes, CSS pool and td-web tree-order table; excludes independently owned tree and DOM storage | the page's |
| markup | a markup page's decoded markup, at its length, for the page's life; `styled` declares it again as td-layout's input | `MAX_MARKUP` |
| index | td-dom's owned arrays and construction's per-node maps, only during construction | `MAX_INDEX_BYTES` and 80 bytes a node, within the page's |
| layout | owned geometry, lines, fragments and td-web's indexes over them | the page's |
| page | tree, styled and layout together | 224 MiB, td-layout's `MAX_PAGE_BYTES` |
| sheets | their text, linked and imported sheets' kept for the page's life, compiled rules and scratch; referenced strings/tokens remain charged until their final owner drops | 40 MiB |
| pictures | inline pictures' pixels, their fitted copies, the peak of the one decoding and their bookkeeping | 48 MiB |
| fonts | the page's own fonts (below, "Web fonts"): each decoded font, at most `MAX_FONT_BYTES` (4 MiB), a WOFF's 32 KiB DEFLATE window or WOFF2 transformed stream and Brotli scratch while it decodes, the set of them (its list of their rules; each rule's descriptors stay charged to the sheets term, as computed styles' shared strings do), each measure's 16 KiB of coverage, the entries and URLs of those wanted | 8 MiB |
| chosen files | the names of the files the person chose for the page's file inputs and their open descriptors (`files.rs`), held beside the page in its budget | 32 a choice, `MAX_CHOSEN` |

The ceilings of page, sheets, pictures and fonts sum to `PAGES`, so a
page alone is refused only by its own terms and what the root holds
beside the pages: the render thread's reusable slots and lane, the
shared font data handle, each relayout's cancel flag and answer slot,
the paint order's scratch (4.5 MiB taken at the first paint, grown to
at most 18 MiB by a paint that fills it, "Painting" below) and the
window's measure caches, a few MiB in all and about 20 once that
scratch is grown, Web Storage on scripted pages (§6), the history's
POST bodies, at most 1 MiB each for
101 entries a tab (State), every tab's together held within the
window's budget they are charged to, a form body's
room while it is written (1 MiB; its files stay on disk), the tabs'
table and each parked tab's history and name, and
the pages parked tabs keep, with their chosen files, giving way to the
tab shown (Window and keys, "Tabs"), which come out of `PAGES`; and,
only while td-ui's seam reads the window on a host (Window and keys,
"Driving"), its recording of one paint, 64 bytes a draw, at most
20 MiB and 36 MiB while it doubles the last time, so a page made
meanwhile can be refused for it. The sheets child bounds
simultaneously live compilation layouts,
including scratch and replacement overlap. Source-size limits alone do
not guarantee admission: a sufficiently complex sheet can exhaust 40 MiB
before compilation finishes, and the page follows "Cuts" below. A
page's gathered sheets (below, "Subresources") hold at most 4 MiB of
text, their entries, at most twice `MAX_SHEET_FETCHES` and never
grown, and 248 KiB shared between the URLs of their requests and
their distinct redirect destinations, each at most the browser's
64 KiB. Together these fit `gather::MAX_HELD` in a child of the
page's budget. Compilation has the rest of the sheets term. Measured
(`subresource::tests::measure_sheets`, the corpus of
"Measuring and checking" with every sheet it links and imports, the least child
that compiles them found by halving), a page's sheets need at most
27.2 MiB of the term, GitHub's 23 sheets of 3.6 MiB of text, which
compile to a set of 13.7 MiB; The Guardian's inline sheets 11.7 MiB;
every other page 0.2 to 5.5 MiB. The term is 40 MiB, its room
over the corpus for hostile sheets, which it refuses.

The fonts term, 8 MiB, is taken from the sheets term rather than the
jail's margin: the corpus's sheets need 27.2 MiB of its 40. It holds
one TrueType font at its 4 MiB bound with room beside it for the wanted
fonts' entries and URLs, each measure's 16 KiB of coverage and a WOFF
decoding's 32 KiB window, and the usual web font of 20 to 200 KiB many
times over. A WOFF2 stream and its decoded sfnt must also fit together.
If they do not, the browser tries the next source and otherwise draws
the text with the remaining faces. A font's body in flight is a subresource's
(below, "The jail"), at most `MAX_FONT_BODY` (4 MiB) of
`MAX_SUBRESOURCE`. A page's fonts stay charged while anything holds
them: its layouts, the render thread's measure for a relayout, the
window's measure and its raster's faces. The page let go, by a
navigation or a relayout refused into the static notice ("Cuts"), the
window's measure goes with it, and every frame gives the window's
raster the fonts of the layout it draws, or none when it draws no
layout (a picture, a page not yet laid, a notice, a blank), so the
raster's prose faces let the old fonts' pages go at the next frame
(td-ui/DESIGN.md, "Page faces") and the term returns to the root then.

A page's pictures (below, "Subresources") are held in a child of its
budget, the pictures term: each decoded picture's pixels at its
decoded size, background pictures' among them, the copies fitted to
boxes, or to background tiles, that are not a whole multiple of that,
the working peak of the one being decoded, charged before it
begins and returned once it is kept, and their bookkeeping (each
picture's entry, its inbox with one slot per admitted picture,
each background picture's URL and the ways its styles name it,
their indices and reserved capacity ("Subresources", "Background
pictures"), a fetch's URL, the URL of a
`data:` picture being decoded, and, on a page with candidates, each
picture's choice). The set a layout lays its pictures from is on the
page's budget beside it, and copies the text of each way a style
names a background picture that has come, at most 4 MiB.
A picture being replaced (below, "Choosing again") holds its old
pixels and its replacement's at once, from the replacement's decoding
until the layouts that laid the old one go: the peak is old plus new
for each replacing entry. A choice made again while that replacement
came can briefly hold a third: the old in the layout shown, the new
in the relayout running, another decoding. All are within the term,
which refuses a replacement it has not the room for, the picture
shown kept. A picture falling below a candidate refused (below,
"Subresources") holds nothing of it: each fall is one decoding at a
time, its choice's ceiling and count a few bytes more. A copy being made
holds its pixels and the one pass
between its two in the term too. A layout's list of its fits is the
page's, charged to its budget with the rest of the layout. The
reckoned peak is the largest of the decoder's phases, each holding
what it holds once the last let go, not their sum: a PNG's gathered
stream (reserved once at its length, at most its body's) beside its
inflated rows, then those rows beside RGBA, or, reduced (a PNG past
td-ui's bounds, "Bounds" above), that stream beside DEFLATE's 32 KiB
window, two rows, a row of 64-byte sums and the reduced RGBA; a JPEG's sample
planes, padded to whole MCUs, beside RGB, then RGB beside td-web's
RGBA, a progressive frame's whole-size coefficients beside its planes
before them (td-jpeg's `Header::progressive`; a baseline frame holds
none); WebP's two 32-bit images or its macroblock planes beside RGBA;
AVIF's joined extent length (at least the body length in the estimate)
beside the codec's frames, in 64-pixel superblocks,
so a picture one pixel tall is reckoned at 64, then its planes beside
RGBA. The decoding's scratch is the pictures term's, not the window's
working allowance: the term's ceiling, inside `PAGES`, bounds both. Over
a corpus generated on the host (`cjpeg`, `cwebp`, `avifenc`, `ffmpeg`;
baseline, progressive and progressive 4:4:4 JPEG to 4000x3000, PNG,
GIF, lossy and lossless WebP and AVIF to 2048x1536, and each 8192x1 and
1x8192, AVIF's thin one as 8192x64, the same superblock row), the
resident peak's growth decoding each was 0.08 to 0.99 of its reckoning,
a 4000x3000 baseline JPEG and its progressive 4:4:4 transcode the
closest, as their RGB beside RGBA is all they hold; each format's
reckoning is pinned by
td-picture's `tests::each_estimate_is_its_decoders_largest_phase`. Measured
(`app::tests::measure_window` over the corpus below, with every
picture each page names, and `pictures::tests::measure_decoding`, a
process a picture), and before block-level and floated pictures were
laid, which the corpus's pages hold few of, a page's inline pictures
hold at most 25.3 MiB at 1920x1200, Debian's eight, seven of
them copies its sheets size to its 420 px banner, and the Guardian's
108 21.3 MiB at both outputs, drawn at their size or twice it with no
copy; at 3840x2160, where copies are four times the pixels, Debian's
take 41.1 MiB and the United States article's 47.8 MiB, which the term
refuses five of its 64 pictures for room, Debian one of its eight,
each keeping its placeholder and counted in the status row. The term
stays 48 MiB: a larger one would come out of the sheets' term, which
the corpus needs 27.2 MiB of, or of the jail's margin under
`memory-high`, and a page past it loses pictures, not its styles. The
corpus's 271 pictures (173 WebP, 67 JPEG, 29 PNG, 4 GIF, to 1282x777)
each decoded within 48 ms; the 4000x3000 JPEGs above take 0.4 to 0.7
s. Within the 48 MiB term a baseline JPEG to about 7 MP is decoded,
a progressive one to about 5.5 MP, a page's first. A
page of 24 large PNGs, twelve 1600x1200 and twelve 800x600, shows 12
and refuses 12 for room, the term holding 44.0 MiB, the process
peaking at 77.6 MiB resident at 1920x1200 and 100.4 MiB at 3840x2160.
A page's `srcset` candidates chosen at scale two to four press the
term harder: a 2x candidate holds four times the pixels of the 1x it
replaces and a 4x sixteen, so the 48 MiB term refuses more of such a
page's pictures for room at those scales, each keeping its
placeholder and counted not shown, where at scale one the same page
fits. The term is not grown for them: those measurements predate
`srcset`.

A picture reached by navigation is a page of its own, charged the shared
decoder's conservative 200 MiB peak before decoding, including the bounded
table/row overhead above its 192 MiB bulk ceiling, then shrunk to the
retained RGBA capacity. One whose working charge the root refuses is
handed back to its fetch thread with its body, which asks the window for
room: the window lets the page or picture shown go on the render
thread, the pane showing paper that holds the page's history entry,
and answers once that drop has left it for the lane (a let-go the full
lane holds is posted first; a render thread lost and not started again
takes none, and the room is then answered refused); the fetch thread
then has the picture made once more, behind that drop, and one refused
again shows §5's static notice, as one does at once when nothing was
shown to let go. Only the root's refusal of that charge asks for room,
not a failure to keep the decoded picture. The entry the paper holds
is the page's for history: a navigation that overtakes the picture's
puts it on Back, a reload loads it, and stopping the picture's shows
the page again by loading it. An entry from a download offer (§5)
remains on the paper until an explicit reload. A stopped or overtaken
reload gives the entry back to the paper before its page arrives, so a
second stop leaves the paper, saying so, its entry still held. The body
never leaves its fetch thread's slot, so `MAX_WORKERS` bodies still
bound it. Its fitted copy is made on the window thread at its
first paint at a size, the one heavy step that runs there, and charged
to the picture's budget there; a charge refused paints §5's static
notice in its place, tried again after a resize or a navigation. A
relayout's output is charged beside the one it replaces (td-layout's
`retained_output_bytes`, set from the old layout's `output_bytes`), or
the old one is let go first, as "Relayout" decides. Measured
(td-layout/DESIGN.md §6), a corpus page charges at most 37.8 MiB in all
and the costliest 2 MiB shape 115.9 MiB, so any two corpus pages fit
together, and a page is cut down (below, "Cuts") only when the page
shown leaves it too little or its own layout is past td-layout's
`MAX_PAGE_BYTES`, which 4 MiB of markup can be (up to 222.4 MiB
measured at the narrowest pane, others refused by name, not in order of
density). On the cell (above, "Relayout"), the seven corpus pages hold
0.3 to 14.6 MiB of td-alloc's owned storage at their peak and declare
0.6 to 35.9 MiB (`page_bytes`); 2 MiB of sixteen-letter paragraphs is
made in 641 ms, holds 78.9 MiB at its peak and declares 131.6 MiB, so a
relayout does not fit beside it and lets the old layout go first.

**The jail.** What td-alloc does not hold is a fixed term:

- the window, 145 MB at 3840x2160, the largest output counted for:
  §3's measured 144 MB (47 MB resident and td-ui's three 32 MB
  buffers) rounded up, as its test takes it;
- `ATLAS`, td-ui's pages for prose at sizes other than its own, 13.5
  MB: at most td-ui's `prose::PAGES` (8) atlas pages of 1 MiB with
  their key maps and shelves, and the coverage scratch they share
  (td-ui's bound; 7.1 MiB measured drawing every glyph of
  the three families at the least and greatest sizes);
- the navigations' bodies outside the root, 67 MB (`MAX_WORKERS` of `MAX_DOCUMENT`),
  a page's decoded text standing in its body's
  place (§3);
- the saves, 2.5 MiB (`MAX_SAVES` of a 512 KiB stack, a frame, a write
  buffer and a head, §5);
- the subresources' bodies, 44 MiB (`MAX_SUBRESOURCES` of
  `MAX_SUBRESOURCE`, below, "Subresources"), a sheet's at most 1 MiB
  and a picture's 4 MiB (`MAX_PICTURE_BODY`), one of them at a time up to
  16 MiB (`MAX_LARGE_PICTURE`), each held by its fetch
  thread, and so by its slot, until the render thread has decoded it;
- the four WebSocket workers, each a 256 KiB stack and 64 KiB for URL
  parsing and service setup, 1,280 KiB in all. Their buffers, queued
  writes and shared mailboxes stay in the 32 MiB script child of
  `PAGES`. No socket worker needs a cookie header or HTTP body slot;
- the stream connector group shared by navigations, script requests
  and downloads,
  capped at `SCRIPT_SLOTS` including
  late helpers. Allow four 256 KiB stacks and 64 KiB per helper
  for transport setup, 1,280 KiB in all;
- the cookie jars, 14.2 MB. Each has a 6 MiB `TERM` and 768 KiB for
  sixteen headers (`HEADERS`, §6, "Cookies"). A private window holds
  two jars, its own and the private one (§6, "Private windows"). Every
  private jar of the window is made from one pair of those terms, so a
  private jar a fetch still holds after the window left private shares
  them with the next, never a third;
- the profile's td-kv tables, 27.5 MB (§6, "The profile"): twice its
  `BUDGET` of entries with each of its `MAX_ROWS` entries' key and
  value allocations and map slot reckoned at 128 bytes, since a commit
  copies the tables a reader still holds, and the one record replaying
  or writing holds whole, at most `MAX_FILE`;
- the store of site files, 20.9 MB (§6, "Site files"): its budget,
  `origins::MEMORY`, the images waiting and one beside them with the names
  of the files, and its writer's stack;
- the bookmarks and cookies beside it, 36.0 MB, each
  the bytes of its table and what its rows are reckoned at, twice. The
  record of an import's commit, whose buffer grows to twice the table's
  bytes, and that of a replay, at most the file (32 MiB), are not in it:
  for their moment they take the margin under `memory-high` and what the
  jail has above that. The separate history store and index are charged
  inside the page root (§6, "History limits");
- the filter lists, 6.8 MB: their index's budget, `blocking::INDEX`
  (3 MiB and its control block), and the 3.5 MiB of their text it reads,
  resident once read ("Blocking");
- `WORKING`, td-layout's `WORKING_BYTES` (64 MiB): a cascade's
  candidate, wrapping scratch and the allocator's overhead, for the one
  step the render thread runs at a time, measured for layout and, for
  parsing and compiling, the resident peak's growth over a step past
  what td-alloc holds after it (`measure_sheets`, the peak reset before
  each step): at most 0.3 MiB parsing a corpus page or 2 MiB spec, the
  heap reusing what reading it freed, and at most 8.8 MiB compiling,
  GitHub's sheets.

With the root's `PAGES` (not td-ui's `prose::PAGES`) that is 145 +
13.5 + 67.1 + 2.6 + 46.1 + 2.62 + 14.2 + 27.5 + 36.0 + 20.9 + 6.8 + 67.1 +
335.5 ≈
785.1 MB,
over 20 MB below 768 MiB. The jail also allows four site processes
of 160 MiB each, 64 MiB for transport and 32 MiB for mixed text scratch.
Each of the three GPU slots holds one code page and input and output
allocations of at most 32 MiB each. The GTT limits describe the driver's
normal allocations and do not enforce a cgroup ceiling.
Each child gets a 128 MiB
allocation root, leaving 32 MiB for executable pages, two thread
stacks and allocator overhead. The channel term covers simultaneous
16 MiB TDS1 messages and their staging on the single render thread.
The renderer retains fonts and pictures. The site never receives
paint lists. In a release run of the native eviction fixture under
the bitmap face with four sites, the browser's high-water RSS was
18,524 KiB and each child used 9,312 to 9,728 KiB including shared
mappings. These small pages establish the cost of live processes
before script heaps and binding transfers approach their limits.
These are planning terms under the aggregate jail limit. A child's
512 MiB address-space limit also counts virtual mappings and does
not guarantee a 160 MiB resident bound. The jail throttles at
1,504 MiB and ends the workload at 1,632 MiB. A test,
`the_page_budgets_fit_the_jail`, holds that sum at least 20 MB under
`memory-high`, with the term ceilings summing to `PAGES` and the root's
limit at `PAGES` and its control blocks, its terms taken from the
crates' constants (`MAX_TREE_BYTES`, `MAX_PAGE_BYTES`, `WORKING_BYTES`,
the caller's sheets ceiling, the 200 MiB picture working allowance checked
against td-ui's `MAX_PICTURE_PIXELS` and the decoder bounds), and the
window's term and the jail's copied by hand and reviewed when
`web.rs` or the limits change.

**What td-alloc does not bound**, and how it is kept: td-layout's
remaining std storage, whose external charge is a conservative admission
model; glibc's arenas and
fragmentation; td-ui's buffers, atlas pages, faces and measure caches;
and the fetch client's bodies. Every heavy step but a navigated
picture's fit runs on the one render thread, and a page's last drop
happens there, so one arena keeps their
peak (§3's reason); `WORKING` holds room for what the charges leave
out; and the fixed terms are measured. The resident peak with a page
shown and one made, both at their largest, is §3's: 193 MiB at
3840x2160 with one frame buffer, about 266 MB with td-ui's three. Each
page alone peaks at 28 to 68 MiB at 1920x1200 and 51 to 90 MiB at
3840x2160 for the corpus, and at most 141 and 164 MiB for 2 MiB of
blocks, which holds 71.9 MiB of td-alloc's owned storage and declares
115.9 MiB. `memory-high` throttles before
`memory-max` ends the jail.

### Sources

A page's sheets, in cascade order:

1. td-css's `HTML_UA_CSS`, user-agent origin.
2. td-web's own sheet, compiled in (`td-page/src/page.css`), user-agent
   origin after it: td's look and what `HTML_UA_CSS` lacks. The root's
   ink is `INK`, links are `ACCENT`, `code`, `kbd` and `samp` lie on
   `CHROME`; the root's family is `"td-body"` (below, "Faces") at 16
   px, td-ui's `SIZE`. Hide `[hidden]` and closed dialogs. Open dialogs
   are blocks in flow and `mark` uses black on yellow. `hr` is a block
   with a rule; a `plaintext` element (a text page's, below, "Cuts") is
   a block in monospace with `white-space: pre-wrap` and
   `overflow-wrap: break-word`. `PAPER` is the
   canvas's default, not the root's background, so a body's background
   reaches the canvas as CSS 2.2 §14.2 has it (below, "Painting").
3. The page's own, in tree order: each `<style>` element whose `type`
   is empty or `text/css`, and each `<link>` naming a stylesheet (below,
   "Subresources"), its `media` attribute, if any, its media
   condition (td-css's `Sheet::with_media`, rather than wrapping its text in
   `@media`, which a stray `}` in it would escape), each sheet's imports
   before it; then each element's `style` attribute, inline, as
   td-layout joins it. td-page gathers imports and supplies their
   sheets in place with their media conditions and layer paths.

td-css takes no presentational attributes (`bgcolor`, `align`, a
table's `width`, `<font>`), so none applies; an image's `width` and
`height` are td-layout's. td-css's bounds hold (td-css/DESIGN.md §5):
at most 64 sheets in a set and 4 MiB of their text in all, the two
user-agent sheets included, 1 MiB each, a sheet's media lists and import
layer names counted with it. A sheet past them is left out,
in cascade order, and the status row says so.

**Colours.** The colours a page names are applied: a page looks as its
sheets say. An unstyled page draws td-web's defaults,
`PAPER`, `INK`, `ACCENT` and `CHROME`, as td-ui's palette keys, which a
test holds equal to td-ui's constants, so td-ui's themes map them
(td-ui/DESIGN.md, "Themes"). Once a page's own sheets or attributes set
any colour, td-web draws those defaults in their fixed light values,
each moved off its key by one in its lowest byte so no theme maps it,
and moves the page's own colours off the keys the same way: a page
partly styled for light ground stays legible under a dark theme, as it
does wholly styled. For `prefers-color-scheme`, td-web starts with
its saved td-ui palette and follows each palette change. Dusk and
Ember report dark and the other themes report light. Crossing between
the two triggers a fresh cascade. A `color-scheme` declaration alone
sets no author colours. Replaced controls use palette keys unless
restricted to a single scheme. An HTML `button` on a page that sets colours keeps its CSS face and
text together off the palette keys.

**Without the page's styles.** `F9` shows the page with the user-agent
sheets alone and no `style` attributes, cascading it again, for a page
whose styles hide or garble its text; `F9` again restores them. It
holds for that page until the next navigation, which starts with the
page's own styles. It is refused, the status row saying so, on a text
page, td-web's own pages, a picture and a page already on rung 2 or 3
(below, "Cuts"), none of which has styles of its own to leave out.

**Faces.** A computed family list names one of td-ui's prose families
by its first entry td-web knows, an entry it does not know passed
over: `monospace` or `ui-monospace` the monospace face on the prose
line (`Mono`); `serif` or `ui-serif` Serif; `sans-serif`, `system-ui`
or `ui-sans-serif` Sans; `Noto Sans` and `Noto Serif` themselves. So
`Georgia, serif` is Serif. A list with no such entry, `"td-body"`
among them, is the body family: Sans, or Serif after `F8`. So `F8`
changes a layout's measurements, not a style, and lays the page out
again without cascading it; on text whose own family names a generic
it changes nothing. A weight of 600 or more is bold; italic and
oblique are italic; a size is its computed pixels times the scale,
rounded to a whole device pixel and clamped to td-ui's prose size
bound, `prose::MIN_SIZE` to `MAX_SIZE` (6 to 192, `Size::clamped`),
the same size in td-layout's measuring and in the paint.
td-layout applies `text-transform`, first-line `text-indent` and
`letter-spacing` while measuring and laying out text (td-layout/DESIGN.md
§4). Small caps remain unsupported.

### Subresources

A page's stylesheets are its first subresources (§4):
each `<link>` whose `rel` holds `stylesheet` and not `alternate`
(ASCII case-insensitively), with an `href` not blank, no `disabled`
attribute and a `type` empty or of MIME essence `text/css` (a
`<style>`'s `type` empty or exactly `text/css`), each in the preferred
style sheet set: a `<style>` or such `<link>` with a `title` applies
only when it is the first such title in tree order, an untitled one
always, as no alternative set can be chosen; and each `@import` at the
head of a sheet, in the
order the cascade takes them, an import standing at its rule's place
with the media lists of its chain as its conditions, all of which must
match: the `<style>`'s or `<link>`'s `media`, then each import's list,
outermost first (a `<link media=print>` importing `x screen` applies in
neither). td-web reads a sheet's head itself (td-page's `gather.rs`), as CSS
Syntax tokenizes it, comments, strings and blocks kept whole: an
`@import` counts after leading `@charset` and `@layer` statements
and before any other rule. A later `@layer` after an import, an
`@namespace` or an unknown statement ends the import list. A string
a newline breaks is the tokenizer's bad string, its statement
going on from the newline to its `;`, and an import holding one is
malformed and skipped; its URL is a string or `url()`, escapes
undone. An import can place its rules and those it imports inside
a named `layer(name)` or an anonymous `layer`. td-css orders them
with the importing sheet's layers (td-css/DESIGN.md §3). An import
naming `supports()` is left out and counted not applied. Each fetch
is independent of media, so what is fetched says nothing of the
viewport. A `<link>`'s
URL is joined against the page's `<base href>`, else the page's URL;
an import's against the URL its sheet answered from, after redirects.
Inline pictures are each `img` whose `src`, ASCII white
space trimmed, is not blank, or with a `srcset` not blank and within
`MAX_SRCSET_BYTES` (64 KiB, a longer one counted absent), or whose
parent `<picture>` has such a `srcset` on a `<source>` before it, and
each inline drawing (below, "Inline drawings"), in tree order.
Use td-page's `all_pictures` index. Admit entries, inbox slots, repaint
records and any choices and scripted pending answers against a quarter
of the free pictures term, always attempting the first `MAX_PICTURES`
(128) when present. The estimate includes 64 bytes of shared allocation
overhead per pending answer. The term itself charges the actual storage.
For the extended list also bound repeated source inputs. Count the
bytes of `srcset`, `sizes`, `media` and `type` on preceding sources
for each img that can consult them. The prefix through
`MAX_SHARED_SOURCES` (16 MiB), or the first 128 if more, bounds both
candidate selection and comparisons for carrying individual requests.
Images outside a picture spend none of it. Keep placeholders past
either allowance and count the excess by kind of link and drawing.
Each entry has a candidate (td-page's `sources`),
chosen as the page's pictures are made, for the environment the page
is laid for, and again for another (below, "Choosing again"). HTML's
"parse a srcset attribute" reads the
`srcset`'s candidates, lazily and with no allocation, its first
`MAX_CANDIDATES` (64) considered: an `x` candidate past `MAX_DENSITY`
(1000) or a `w` past u32 is dropped as an error is. A `w` candidate's
density is its width over the `sizes` attribute's size (td-css's
`conditions::source_size`, its parse charged to the pictures term and
returned; 100vw when absent or refused), and `src` joins the set at 1x
unless a candidate is 1x or has a width, as "update the source set"
has it. Of those, the one chosen has the least density at least the page's scale,
else the greatest, the first of equal densities: the spec's text, as
Firefox has it, not Chrome's, which takes a lower density within a
geometric-mean tolerance of the screen's; td does not take it. An
`img` with no `srcset` is its `src`, chosen and fetched as before. A
picture is laid at its pixels over its density, in 1/64 CSS px
(td-page's `Inline::intrinsic`), so a 2x candidate at scale two is
laid at its own size in device pixels and drawn with no copy; a size
of 0 makes a `w` candidate infinitely dense, laid 0x0 with no ratio,
and a `0x` one is laid at 1x. A `srcset` of commas alone, with no
`src`, makes a picture that shows none, counted not shown.

An `img` whose parent is a `<picture>` first reads the picture's
`<source>`s before it, as HTML's "select an image source" has it: in
tree order, at most `MAX_SOURCES` (16) among at most
`MAX_PICTURE_CHILDREN` (256) children, the picture's other children,
its sources after the `img` and a nested picture's not its own. The
first source whose `srcset` has a candidate td-web would fetch, whose
`media`, if any, matches the page's environment (td-css's
`media_matches_with_budget`, charged to the pictures term and
returned; a list it refuses does not match, a blank one does), and
whose `type`, if any, is one td-web takes gives the candidates, and
the `img`'s `src` is no candidate of it; with none, the `img`'s own
`srcset` and `src`, as above, so a `<picture>` with no source chooses
as an `img` alone does. The source's `sizes` sizes its `w`
candidates, else the `img`'s, as HTML's text has it since whatwg/html
PR 13211, which Chromium and Gecko do not yet follow; a blank one is
100vw, not the `img`'s. A `type` is taken by its MIME essence, before
any `;`, ASCII white space trimmed and lowercased, an empty one taken:
PNG (`image/png`, `image/x-png`), JPEG (`image/jpeg`, `image/pjpeg`,
`image/jpg`), GIF and WebP; not AVIF, whose coverage is partial (§5),
nor SVG (`image/svg+xml`), whose coverage is td-svg's subset (below,
"SVG pictures"): a page that offers an SVG source before a raster `img`
has the raster shown, as one offering AVIF does, while an untyped
source, an `img`'s `src` or a `srcset` candidate that is SVG is still
painted. A source is chosen before it is fetched, and HTML tries no
other once its fetch fails, so a source td-web might not decode would
show nothing where a later source or the `img` would have shown; of
those it takes, td-jpeg still refuses arithmetic-coded, lossless and
CMYK or YCCK pictures, and an animated WebP shows its first frame.
The tree's build and the choosing each walk a picture's children once
for all its `img`s, in tree order, a source found kept for the later
ones; an `img` of a picture nested in it starts the outer picture's
walk again at its next `img`, at most the walk each `img` had alone.
td-mail reads an `img`'s `src` alone (td-page/DESIGN.md §4).
A candidate td's own bounds refuse once it has come, the pictures
term without the room to decode or keep it, or td-ui's pixel bound
refusing its size, a `data:` one too, is the picture's ceiling, and the
picture falls to the candidate just below it (td-page's
`sources::select_below`): of the ceiling's own set, the least of those
less dense than it, in the environment the pictures were last chosen
for, at least the screen's resolution, else the densest; an `img`'s own
set, none left, falls to its `src` at 1x, the `src` the set's bottom
when it is not already of it and names none of its candidates as
written; a `source`'s set falls to nothing, the `src` no candidate of
it. No URL the ceiling's refusal covers is asked again: a candidate
naming the ceiling's URL, as written, is not below it, nor a `src`
naming a candidate at or above it. "Below" is by density in that environment: a candidate as dense as
the ceiling is not below it, so with `sizes` 0 a `w` set's candidates,
all infinitely dense, fall straight to the `src`; and a holder whose
set mixes `x` and `w` candidates can order them otherwise in another
environment, so the ceiling's order holds only for a set of one kind.
A replacement refused so leaves the picture shown, and the one below
the ceiling in the environment now, chosen as it is asked, is asked
if worth asking over the picture shown, what was chosen while it was
out let go: another holder's, or a lower one of its set, as a window a
pixel wider would choose. The ceiling holds within its holder: another
holder chosen takes its own candidates, so a window flipped across a
`media` breakpoint asks each holder's again; `MAX_FALLBACKS` bounds
that. Each refusal so, a first ask's or a replacement's, may have
fetched and decoded a body, and a picture is refused so at most
`MAX_FALLBACKS` (4) times more a page's life long, then asks nothing
more, not even another holder's candidate that would fit:
a set refused whole is asked for once and four times below, then
refused for room, or as too large. A candidate the term
refuses as it is asked for, nothing fetched and nothing learned of it,
is refused for room as before, no ceiling set and none counted, and is
asked again by a later choice worth it once there is room. A candidate
refused otherwise (a failed fetch, an answer not 2xx, a body that does
not decode, one skipped or stopped) asks nothing lower, nor does a page
with no candidates, which refuses as before, its size refused as
too large. A fetched body past its limit is refused so too, a lower
candidate then tried. No `data:` URL is past it, an
attribute being at most td-html's `MAX_ATTRIBUTE_BYTES` (asserted at
compile time). A page that later frees room in its term does not take
the picture back above its ceiling until a reload.

**Choosing again.** A layout lays each picture shown at its
candidate's density in the environment it is laid for (td-page's
`sources::density_in`, a `sizes` charged to the pictures term and
returned, given the layout as the set's `Shown::at`), so a `w`
candidate's CSS size follows its `sizes` with no fetch, as a
browser's does; the set is made only for a relayout asked, not for a
resize while one runs. Once no relayout is out, its layout laid for a
width, height, scheme or scale other than the pictures were last chosen for,
each picture is chosen again for that environment: a height too, as a
`sizes` or `media` in `vh`, `height` or `orientation` follows it. The
relayout's own coalescing is the debounce: a step of a resize another
overtook, though its layout came, chooses nothing, so each settled
relayout at a new size, scheme or scale chooses once for each admitted
picture, a picture's sources walked once. A page
with no candidates chooses nothing and asks nothing. A `sizes` or
`media` td-css is refused the term's memory for, the state a page
that fills the term is in, answers nothing: the layout keeps the
density the picture was chosen at, not 100vw, and its choice stays,
the other pictures chosen, all made again by the next relayout that
comes; one refused for its syntax or a limit keeps HTML's meaning. Of
the candidate chosen anew, one the same as the picture's asks
nothing. Another holder's (a `source` whose `media` or `type` now
chooses otherwise, or the `img`'s own once none does) is asked
whatever its density, as HTML's media environment changing is a
relevant mutation. Another of the same set is asked only when it is
denser than the one shown is now: a picture shown denser stays, never
fetched lower, as browsers keep an image larger than they now need.
A replacement is asked through the same slots, in tree order with the
pictures wanted; the picture shown stays shown, and counted shown,
until the replacement comes and the next settle lays it, the old
pixels then let go on the render thread, one settle's together in one
let-go, and their charge returned as the layouts that laid them go.
One refused, for any reason, before or after it is asked, leaves the
picture shown, and an ask never started puts no answer; one refused
by td's bounds once it came is the picture's ceiling, the one below it
asked if worth it (above). A picture out
as it is chosen again, or its replacement out or come, is chosen again
against it once it is shown; a replacement refused gives way only to
a choice worth asking over the picture shown. One refused is asked
again only by a choice that would be asked over it, one refused by
td's bounds past `MAX_FALLBACKS` or `Escape` stopped only by a reload.

**Requests.** Scripted pages have the additional restrictions in
"Page scripts". Each is a GET sent `public`, following redirects as a
navigation does (§4). A subresource from another site is taken, as
pages' sheets and pictures so often are; an `http` one under an
`https` page is refused at whichever hop it appears, as browsers
refuse mixed content; the page's own site's carries and keeps its
cookies, another site's none (§6, "Cookies"); and none sends a
`referer`, so a host learns no more of the page than the subresource's
own URL. A `data:` URL is taken within the same byte bounds, decoded by
td-web on the render thread with no request: it takes no slot; its
decoding's scratch, at most its URL's length, is charged to the page's
budget, as the page's text it comes from is, and dropped once decoded,
and its decoded bytes are charged to the sheets or pictures term,
whose ceilings bound them, until the sheet is compiled or the picture
decoded. A `data:` sheet is parsed as WHATWG's `data:` URL processor
has it, its fragment from `#` left out, percent-decoded and, under
`;base64`, forgiving-base64-decoded; its type must be `text/css` and
its `charset` is its label; one that does not decode is a sheet not
applied; it counts toward `MAX_SHEET_FETCHES`, and since it has no URL
to join against, its imports are taken only when absolute. A fetched
sheet's URL is kept, as text in the sheets term, for joining its
imports and refusing cycles. The URL it answered from is stored
separately only if it differs from the request. A URL past the
browser's 64 KiB (§4) or the shared URL budget ("Memory") leaves that
sheet unapplied. A reply other than `2xx` is dropped. A sheet asks
`accept: text/css,*/*;q=0.1`, and one whose type's essence is not
`text/css` is not applied, with no quirks-mode exception, since td-web
has no quirks mode; one with no `content-type` is taken, as Fetch
takes a style sheet whose type is absent. Its text is decoded as CSS
Syntax §3.2 orders it, through td-charset: a byte order mark, the
`content-type`'s `charset`, an `@charset` rule exactly as CSS Syntax
has it (the first 1024 bytes beginning `@charset "`, a label holding
no `"` or `;`, then `";`; a UTF-16 one read as UTF-8), the
environment's encoding, the page's for a `<link>` and the
importing sheet's for an import, else UTF-8. Bounds: 1 MiB a sheet
decoded (td-css's per-input bound, asked of the service as the body's
limit; a sheet in another encoding whose decoded text passes it is left
out after decoding, the status row saying so); 4 MiB in all of the
gathered sheets' text and their imports' media lists and layer names,
a sheet arriving past it left out; at most `MAX_SHEET_FETCHES` (62,
the set's 64 below less td-web's own two) sheets linked and
imported, `data:` ones among them, counted as they are found, the
`<link>`s and `<style>` imports in tree order with the page, each
sheet's imports as it arrives, one past it left out; and imports four
deep (`MAX_IMPORT_DEPTH`), a fifth level left out, as is an import of a
URL in its own chain, which would import itself. The set then cuts
them with the `<style>` elements, in cascade order, at td-css's 64
sheets and 4 MiB with the user-agent sheets (above, "Sources"). Every
sheet not applied, a failed fetch, a wrong type, mixed content, a
`data:` URL that does not decode, a URL past `MAX_URL`, one left out,
is counted in the status row's `N of the page's style sheets were not
applied`. A page naming no sheet to gather, no `<link>` and no
`<style>` that imports, holds no gathered sheets at all. Measured on
the corpus ("Measuring and checking"), a
page links and imports at most 23 sheets, GitHub's, holding 3.6 MiB of
text, the nearest the corpus comes to either bound; the others 0 to
17 sheets and at most 0.24 MiB. A picture asks `accept:
image/png,image/jpeg,image/gif,image/webp,image/svg+xml,*/*;q=0.1`,
SVG after the rasters, AVIF decoded but not named while td-avif covers
only part of it (§5), its body at
most `MAX_PICTURE_BODY` (4 MiB, `MAX_SUBRESOURCE`), or as below, a `data:` one's
decoded bytes the same, and each hop the `deadline` of what is left of
its `PICTURE_WAIT` (30 s from its ask).

A picture the service refuses as past that is asked again for at most
`MAX_LARGE_PICTURE` (16 MiB: a photograph or a screenshot at full size),
with a wait of its own, once it has the window's one place for a large
body (`Slot::large`), which it waits for within its first wait and holds
until it is decoded. So a page of large pictures costs the jail one large
body, not one a slot, and shows them one after another. The status row
says how many of a page's pictures were too large, by their bytes, their
pixels, the pictures term or the counts, and that a click opens one
alone, where a document's bounds hold ("Bounds"), if a click does: not on
a page that runs scripts, in a link, or for a background. A drawing in the
page has no address to open, and is only said to be not shown. The row
says too how many of the page's fonts were too large. The page itself sees
a picture that failed, as before.

**Slots.** Subresources have a count of their own, `MAX_SUBRESOURCES`
(8) fetches out across the window, stopped ones included until the
service answers, as navigations have `MAX_WORKERS`; so a stopped page's
fetches never take a navigation's slot, and the next page's sheets wait
for one of these, within their `STYLE_WAIT`. Each is a thread of its
own, its slot held by the thread and given back when the service has
answered and the thread ends, whether or not anyone still waits for the
answer. A sheet's body stays on its fetch thread until it is handed to
the render thread with its slot, and one no longer waited for is
dropped there, as a stopped navigation's is. A sheet's final address
stays charged to the page root through that handoff. Fonts and
pictures pass only response data to the decoder.
Naming a fetch thread uses
the page root's reservation allowance for a navigation or sheet and the
pictures term's allowance for a picture. A fetch runs unnamed if that
reservation fails. The window holds its own handle to the page root for
navigation handoffs, relayout replies, clipboard commands and state
replies. A tighter child for a window operation can refuse its handoff
while the render thread finishes a previously queued job on its root.
Selected page text and find results still use the displayed page's term.

A sheet's answer, whether it came or was refused, holds its slot until
its page takes it, so a page never has more answers waiting than its
mailbox has places, one a slot, however fast its sheets are refused (a
page on a LAN device, whose sheets the service refuses at once, as
`public`); a page that has gone on without them drops each as it comes
and those left as it goes, so their slots free at once.

The service has `SERVICE_WORKERS` (12) workers for counted requests,
enough for all eight subresources plus four handoffs (§3). A
stream returns its worker after handoff. A cancelled or redirected
stream holds its place in the separate stream pool until its child
is reaped, so a new hop can still encounter a full pool. A sheet's fetch asks
each hop with what is left of its page's `STYLE_WAIT` as the request's
`deadline` (`applications/updates.md#td-mail-and-td-news`, "The fetch
service"), which the service
holds its exchange with the origin to; and before each hop it looks
whether its page has gone on without it, stopped, styled or past its
wait, and asks no further hop if so. So the worst a hostile page can do
is hold all eight slots, and so eight of the service's workers, until
its own `STYLE_WAIT` has passed (below, "Waiting"), plus whatever a
name lookup takes, which no deadline bounds (the service's recorded
gap), the resolver's own timeouts aside. A sheet's fetch waits that out
with its slot, as the client's reply wait lets it: given its slot back
sooner, with the service's worker still held by the lookup, td-web
could have more requests at the service than it has workers, and a
navigation could wait. The sheets of pages after it wait for a slot
that long at most,
and come too late for their own wait if it runs out first. Its
navigations are never held: measured with a model of the service's
workers (`SERVICE_WORKERS`) and a page of two more sheets than
slots, whose origins never answer
(`a_page_of_tarpit_sheets_never_holds_a_navigation_back`), the next
navigation is served while every slot is held, and its page shown
before one is free; the slots free at the tarpit's wait. With no more
workers than slots the navigation would wait that long. A sheet slower than `STYLE_WAIT` is never applied, since
its fetch is given up there; a reload asks again. The cost is the
service's: eight threads more than its default four, outside td-web's
jail (§3), each counted request's memory bounded as the service bounds
it (`applications/updates.md#td-mail-and-td-news`, which records the
worst case and that the unit has no cap of its own yet) and a sheet's
decoded body by td-web's 1 MiB limit.

Pictures take at most `PICTURE_SLOTS` (6) of the eight slots at once,
counting sheets' among them: a picture is asked only while fewer than
six slots are out, so a page's pictures leave the next page's sheets
two however long they take, and its navigation, served by its own
workers, none to wait for. While no slot is free nothing is joined or
copied for the next picture.
A picture's fetch holds its slot until the render thread has decoded
its body, or it was refused, and it ends: its thread hands the body to
the render thread in one of the handoff's slots (§3), which has one for
each fetch thread, navigations' and pictures', so a handoff never waits
behind another's. Its worst case: a page whose pictures' origin never
answers holds six slots, and six of the service's workers, for
`PICTURE_WAIT` (30 s) after each ask, plus a name lookup, and asks
no other once it is left. For example, 128 such pictures hold the
slots six at a time for up to 11 minutes. The next
page's sheets are fetched two at a time meanwhile
(`a_page_of_tarpit_pictures_holds_back_no_navigation_or_sheet`, its
pictures waiting 20 s, the next page styled within 10 s and no picture
past the six asked). `PICTURE_WAIT` gives a 4 MiB picture a little more than
1 Mbit/s. Measured by replaying the corpus's captured answers at their
captured times (below), the Guardian's 108 pictures are all laid 9.1 s
after its page is shown at two slots, 6.3 s at three, 4.9 s at four and
17.7 s at one, Wikipedia's World War II and United States articles' 62
and 64 in 4.4 s at two and 3.1 s at three. As the person decided
(2026-12-08), the subresource slots went from four to eight and the
pictures' from two to six, the service's workers from eight to twelve
and the jail's `memory-high` from 640 MiB to 672 MiB, for the four
more 4 MiB bodies out: pictures come about as fast as at four slots
or better (six is not measured yet), and sheets keep the two the
bound above gives them.

Script sources count with pictures and fonts toward `PICTURE_SLOTS`.
A navigation gathers synchronous external classics in batches of up to
four, using the window's existing script slots. It waits for its first
slot only, then takes what is free. The navigation worker and up to
three subresource threads fetch together. Each slot stays held until
its reply is copied or dropped. As with concurrent sheets, a request
sees the cookies available when it starts. Supply sources in document
order, regardless of completion order. Module graphs still load one
source at a time. Each file has at most 4 MiB of response body and
30 seconds including slot waits and allowed redirects. Each module
dependency gets its own deadline. Timing out costs that source and
its dependants. Files already received keep their places even when
another file in the batch is late. The 32 MiB script budget bounds
the number of scripts on a page. It includes the text of modules,
including those loaded later, and the request and referrer tables.
Stopping a navigation discards outstanding work and prevents execution.
Script Fetch requests share those four slots with sources
(`SCRIPT_SLOTS`). Each takes one of the six non-sheet slots too,
with the same 4 MiB body limit (td-js/DESIGN.md, "Fetch").

**Waiting.** A page waits for its sheets, as browsers hold rendering
for them, rather than being shown and restyled. The render thread
decodes and parses the page, finds its sheets and decodes its `data:`
ones (`gather::Sheets`); when none is to be fetched it styles the page
in the same job. Otherwise the page, its tree and sheets go back to the
navigation's fetch thread, which asks for each sheet wanted, in order,
as slots free, on threads of their own, none once its wait has passed;
the answers come since the last job are handed to the render thread in
one job, which decodes them into the page's sheets and finds their
imports, asked for in turn. The fetch thread holds the page between
jobs and does not drop it: stopped, it hands the page to the render
thread to drop, as every let-go goes (above, "Handover"), held when the
lane is full and dropped on the fetch thread only past `PENDING` of
those. Meanwhile the page shown stays and the status row says `loading
styles of` the URL. `STYLE_WAIT` (3 s) starts when the reply reaches
the fetch thread, or on a scripted page when that thread receives the
first snapshot's sheet list. All sheets, imports and redirects share
that deadline. At the deadline or once every sheet has settled, the render thread styles
the page with the sheets that came, in their order; one later, or never
asked for want of a slot, is not applied, the status row says `N style
sheets did not come in time; Ctrl+R asks again`, and a reload, a
navigation like any, asks for them anew: a late sheet is dropped rather
than restyling a page being read. Its fetch holds its slot until the
service gives it up at that deadline (above, "Slots"). `Escape` stops
the navigation, as it stops any (§8): the fetch thread sees it within
`TICK` (20 ms), tells the page's sheet fetches, and gives the page back
to be dropped, the page shown staying; each fetch holds its slot until
the hop it has out is answered and asks no other. A page is cascaded
once, never restyled by a sheet.
Its gathered sheets are kept with it, so a relayout that cascades again
(a resize, `F9`) compiles them again; rungs 2 and 3 (below, "Cuts")
drop them. Measured by replaying the corpus's captured answers, each
taking the time it took from the development host (2026-11-17, a fresh
connection each), every page's sheets were gathered and the page styled
within 1.3 s of its reply (Debian's, a chain of imports, and the WHATWG
specification's, whose styling alone takes 0.8 s), so none came late at
3 s; `STYLE_WAIT` stays 3 s, a slower network's margin.

**Pictures** are fetched once their page is shown, a markup page on
rung 1 or 2 (rung 3's text lays none), and asked for only while no
navigation is out, so the next page's sheets come first; those already
out are taken. Each candidate chosen is joined against the page's
`<base href>`, else its URL, as a link is; one of a scheme other than
`http`, `https` and `data` is not fetched. A `data:` one is known as such before it is joined, whatever
its length, outside the browser's network address bound. Its bound is
td-html's
1 MiB attribute (`MAX_ATTRIBUTE_BYTES`), base64 to about 768 KiB
decoded, a longer `src` dropping the page to its text (rung 3), so
`MAX_PICTURE_BODY` does not bind it. td-web keeps no cache: each `img`
is its own fetch, the same `src` twice fetched twice (in the corpus at
most five of a page's 81). On a small page even an image with no box
is fetched. On a windowed page the layout determines demand as below.
Each picture is fetched on a thread of its own, which hands a `2xx`
reply's body to the render thread; a `data:` picture is decoded by the
render thread from the page's tree, with no request and no slot, one on
its lane at a time. Each picture asked owes its page an answer: one
ended any other way, a panic or a lost render thread among them, is
answered failed as its fetch or decoding drops, so none stays out. There
it is sniffed as MIME Sniffing sniffs an image, by its signature
whatever its type, except that one whose type's essence is
`image/svg+xml` is an SVG picture whatever its bytes (below, "SVG
pictures"), and one whose type is another XML type (`text/xml`,
`application/xml` or `…+xml`) is refused; markup is never sniffed as
an SVG. A `data:` picture's type is its URL's. Decoded one at a time through the shared picture dispatch
(§5), its decoding's peak charged to the pictures term first ("Memory")
and its body dropped there once decoded; and kept as its own fit,
premultiplied in the raster's order, in place (td-ui's
`Picture::into_fitted`). It is put in its page's inbox, a place a
picture, so no answer waits for another to be taken or is lost however
fast they come, and the window takes the inbox each time it polls. A
picture whose fetch fails or is refused (an answer other than `2xx`,
mixed content, past its bound or its wait), whose body is not a picture
td-web decodes or fails to decode, or which the term has not the room
for, keeps its placeholder. The frame and `alt` text are omitted for
boxes at most one CSS pixel high or wide, apart from the frame marking
a chosen link ("Painting"). A JPEG, or a PNG that is not interlaced,
decoded at a reduced scale keeps its frame's size as its intrinsic size.

A picture taken lays the page again, not at once: those come since the
last settle are laid together by one relayout, a settle waiting until
`PICTURE_SETTLE` (250 ms) has passed since the page's last relayout
came, and while one runs, the first at once. A settle's relayout is a
layout alone ("Relayout" above), each picture's size its intrinsic
size for td-layout, a pixel a CSS px, and it keeps the reader's place
as any relayout does; a relayout for another cause lays the pictures
settled by then and no others, so what a layout shows is what its
settle counted. Each layout fits each picture to the object size that
`object-fit` gives it (td-page/DESIGN.md, inline drawings), centred
and clipped in its laid box. This is the whole box by default.
For fitting, the box below is that object in device pixels, each edge rounded as a paint places it: a box that is a
whole multiple of the picture's size, as one laid at its own size is
at any scale, draws the picture itself, each pixel a square that
multiple on a side (td-ui's `Raster::image_scaled`), with no copy; any
other takes a copy fitted to it exactly (`Fitted::fit_exact`), made on
the render thread with the layout, charged to the pictures term and
shared by a later layout that lays the same picture at the same size,
not another (a `source` switched, one painted again); a copy refused
keeps the box's placeholder. A box past td-ui's bounds (8192 an axis,
16 Mi pixels) takes a copy of each side over the least whole factor
that holds it within them and to a quarter of the pictures term
(`SOFT_COPY_SHARE`, 12 MiB of the 48), drawn at that multiple and cut
at the box's edge: a 400 px wide SVG of a 1 by 40 viewBox alone, laid
400 by 16000, is drawn from a 200 by 8000 copy at 2. The share is so
one box laid huge does not starve the pictures laid after it, its
copies being made in layout order: at td-ui's bounds alone a 7 by 5
picture laid 5000 px square at scale 2 would take a 42 MiB copy and
leave the six pictures after it their placeholders; held to the share
it is a 1667 square at 6 and all seven show. Such a box shows soft
where its copy finds that room, else keeps its placeholder, as any copy
refused does; an SVG is painted again at the copy's size, its copy
made or refused (below, "Painting again at the box"). A box within the
bounds is copied whole. Inline,
block-level and floated pictures, in a link or not, are laid and drawn
alike. A copy is made an axis at a time, in the cheaper order, so its
cost is about its source's pixels plus its own
(`Fitted::fit_exact_cost`): a 1x8192 picture laid 8192x1 takes 16 Ki
steps, not 64 Mi. A layout's copies take at most
`FIT_WORK` (32 Mi) steps, 0.13 to 0.25 s at the host's measured 131 to
246 M steps a second, a cancel read at each row; a copy past it keeps
its placeholder, is counted not shown and noted, so a layout's fitting
is bounded whatever its pictures and boxes. A relayout that keeps the
old layout shown beside it while it is made holds that layout's
copies too; one whose copies were refused beside them is laid once
more, once a want, with the layout it made kept shown beside and its
copies reused: the old one was let go to the render thread's lane
ahead of it, so the room it held is had. Painting
charges a picture its pixels within the clip as a fill is, `BLEND` (5)
times them unless every pixel is opaque: td-ui copies an opaque one
and fills an opaque scaled pixel's run at about its fill rate (1.1 to
2.3 Gpx/s on the host, sixteen overlapping 1x1 pictures scaled to
2160x2160 in 32 ms), and blends a translucent
one at about a fifth of it (0.4 Gpx/s). An opaque picture scaled by two
or three draws at 1.1 to 1.6 Gpx/s and is charged its pixels alone, so
a paint at its bound of them takes up to about 50 ms (22 pictures of
720x720 pixels drawn at 1440x1440, 49.7 ms), the slowest paint the
bound admits. Measured by replaying the corpus, a
settle's relayout takes 3 ms on average for the Guardian's front page
and 17 ms for the World War II article, the slowest, so the settles
take a few per cent of the render thread while pictures come, and 250
ms keeps a page's pictures appearing in a few batches a second.

While a navigation is out, pictures that come are taken but neither
asked for nor laid: its page is made first, and a settle waits for it
to end. A navigation started cancels a relayout of the page shown
that is still running beside the layout shown, so its page's job never
waits behind it on the render thread, and the page shown is laid again
once no navigation is out, if the navigation ends without a page; it
is laid for no other cause meanwhile. One that let the layout go first
runs on, so the page is never left unlaid while the navigation is out.
A relayout asked during a navigation when none was running at its
start runs ahead of the navigation's page on the render thread, as
before. A page of 128 1x8192 pictures laid 8192x1
is laid in a few ms, and a navigation from it is shown in 26 ms
(`a_navigation_cancels_the_relayout_of_the_page_shown`, release
build).

**Pictures near the viewport.** Above 128 admitted inline pictures or
`EAGER_BACKGROUNDS` (64) distinct backgrounds, excluding the tab icon,
ask for pictures in the viewport and one viewport above and below it.
Use the same window on a smaller page once scrolled under pressure.
While a relayout has let go of the old layout, wait for the new one
before asking for pictures on a page using this window.
Above half the pictures term use only the viewport. Restore lookahead
on a scroll below a quarter. Track scroll separately from the last
scan so layout and answer changes do not lose the pressure transition.

Use the displayed layout in CSS pixels, including the movement of
inner boxes and the page's zoom. Always include fixed boxes and the
canvas. A background is wanted if any box in range uses it. Recheck
after a scroll, layout, new choice, answer or replacement. Do not
cancel a fetch in flight. A picture outside the band waits without
holding a slot or keeping the window busy. An element without a box
counts as shown. Revisit it when a layout gives it one. Carry deferred
entries through compatible scripted snapshots even on a shorter page.

When a raster leaves the band, keep its natural size and density and
send its decoded pixels to the render thread. Batch a scroll's releases
into one lane item. If the list will not fit, release one and reconsider
the rest after settling. Relayout drops the old fitted copies. A size
without pixels follows `sizes` as the shown picture would, and goes away
when the candidate changes. On return ask through the same policy,
slots and decoder again. Keep the size through the settle that
publishes the restored pixels. Wait for a queued load event before
evicting its picture. Restoring the same picture issues no second
DOM load event. A replacement chosen during restoration still gets
its own event. Retry a visible room refusal once after a layout has
released old copies. An absent successor does not keep polling alive.
A painted SVG stays resident once admitted so scrolling cannot spend
the page's lifetime reading and painting allowances on the same image
again. Pending replacements and repaints finish before eviction.

`Escape` stops a navigation out first, then the page's pictures still
to come (§8): those not come are let go, their fetches asking no
further hop and what they answer dropped where it is put; those come
stay. The status row says `pictures stopped`, then `N of the page's M
pictures are not shown; Ctrl+R asks again`, and a reload, a navigation
like any, asks for them anew. While pictures come it says `loading
pictures, K of M shown`, and once all are settled `N of the page's M
pictures are not shown` for deferred pictures, those past memory, refused or
failed, or whose copy the layout shown refused (`the page's picture is
not shown` when it names one); one with no box counts as shown. A page
let go, overtaken, reloaded or stepped down to rung 3 lets its pictures
go on the render thread, their fetches told first, as its layouts go
(above, "Handover"). An unlinked picture, an HTML `img`, opens its
candidate chosen, else its `src`, on a click as its placeholder did,
and the status row shows that address (below, "Links"), a `<source>`'s
candidate among them; an inline drawing in no link opens nothing,
whatever `src` it is written with.

**Tab icons.** Each picture collection can use its first background
slot for one same-origin HTTPS `link rel=icon` from the document head.
Look through the first 128 children at each level from the document
to the head's links. Match the icon token in at most 128 bytes of rel.
Consider up to eight nonblank hrefs within the browser's address bound,
taking the first matching origin after base resolution. Skip links with media,
integrity, non-anonymous crossorigin or an unsupported type. No
implicit request, redirect, cookies or fallback after failure.

Use the image blocker, public picture slots and deadline, and for a
scripted page its image policy and shared pictures budget.
An edit to the eligible icon href list also revises the picture
collection. A new collection can request the icon again.
Require a complete 200 response with one PNG, JPEG, GIF, WebP or
ICO type (`image/x-icon` or `image/vnd.microsoft.icon`). At most
64 KiB of body and a square source up to 256 pixels across. In an
ICO directory prefer the smallest square at least 16 pixels across,
else the largest, breaking ties by higher bit depth. Decode one
entry at the declared size. Accept PNG or an uncompressed bottom-up
Windows bitmap with a 40-byte header, indexed (1, 4 or 8 bits) or
true colour (24 or 32 bits). Use the mask except when the 32-bit
bitmap supplies alpha. On the render thread admit decoding within
4 MiB of the pictures term and keep only the fit, charged to that term.
Its arrival redraws the strip even when the tab is parked. Other
pictures on parked pages wait for activation. The icon does not
affect page layout or its reuse, the status row's picture counts
or stylesheet lookup.

**Background pictures.** A picture a box's `background-image` names by
URL is fetched, decoded and laid as an `img`'s is, after the page's
`img`s are asked, within the same slots, `PICTURE_WAIT`, blocking (as
kind `image`), cookies (its own site's alone, and none for one a
foreign sheet names, "Cookies") and `MAX_PICTURE_BODY`,
decoded within the pictures term, an SVG one painted at its natural
size; those come lay the page again at the next settle, as pictures
do, and the status row counts them among the page's pictures. Which
are wanted is read from the layout shown, the page's first and each
after it (td-page's `Laid::background_urls`): each URL a laid box's
style names, layer by layer, so a picture only a `display: none` box,
a box of no area, one `visibility: hidden`, a form control that draws
itself ("Form controls") or an inline box names (neither of the last
two paints one) is not fetched, and one a later layout names, past a
breakpoint say, is fetched then. The box whose background the canvas
takes ("Painting", step 1) names its URLs whatever its area. Boxes
sharing a computed value, as boxes sharing a style do, are read for
it once while it recurs (td-page's `backdrop::Lately`, 64 values),
and a URL named before is found by a hash of its sheet and text
(`inline::url_key`), its text then compared; the URL text a layout is
read for is held to `MAX_URL_WORK` (4 MiB), each URL its bytes and
`URL_READ` (64) more, a unit for each entry of its hash walked past
and its bytes again for each text compared. Resolving a new key also
counts its base URL and the same hash and comparison costs for the
resolved URL. Both indices use sorted runs of power-of-two lengths,
joining the trailing runs on insertion. Lookups check equality within
each run's matching hashes. A viewport scan gets its own
`MAX_URL_WORK` allowance for names in range. An incomplete scan leaves
background demand unchanged. Once gathering spends its work, later
boxes name none. Each layout is read from its first box, so on a page
whose layouts name the same values in the same order those boxes stay
unnamed, their pictures undrawn. A `data:` URL
is its own whatever its base, never joined. Another is joined as CSS
Values 4 §4.5 joins it: one a linked or imported sheet names against
the URL the sheet answered from, after redirects (td-page's
`Sheets::answered`, by the sheet's index td-css keeps, `SheetBase`);
a `style` element's or attribute's against the page's `<base href>`,
else its URL; a `data:` sheet's only when absolute. An `http` or
`https` URL is fetched; a `data:` one, which sheets hold for small
icons, is decoded on the render thread with no request and no slot,
as a `data:` `img` is, one on its lane at a time, from its URL copied
into the pictures term, at most `MAX_DATA_URL` (16 KiB, td-css's
longest token, which a test holds them to); one of any other scheme
draws nothing. A `data:` picture waiting for the lane holds back no
`http` one after it. Whether one is foreign is its sheet's (td-page's
`Sheets::is_foreign`: had from another site, by any of its redirect
hops, or imported at any depth by one that was); a `style` element's
or attribute's is not, and a gathered sheet's with no gathered sheets
at hand is. Each URL has one entry whatever names it, but one of the
page's site once for each way it is named, as its own or as another
site's, so a foreign
sheet's box never shows a picture fetched with the page's cookies nor
holds back the page's own sheet's from them; a `data:` one, asking
nothing, is kept once by its URL alone. The ways a page's styles
name them, a sheet and text each, use at most `BACKGROUND_NAMES`
(4 MiB) of keys and text together, charged to the pictures term
("Memory"). Each network address can use up to the
browser's 64 KiB after joining, each `data:` URL up to `MAX_DATA_URL`.
Together the stored background URLs, including a tab icon, hold at
most 1 MiB. A new one that does not fit is counted not shown.
Reserve its name, request and inbox slot together before scheduling
it. If admission fails, count the first unrecorded name once and
try again when gathering the next layout.
The text of each way a URL was written uses at most td-css's longest
token. The two allowances bound the stored URLs and names together
to 5 MiB. Background entries, sorted indices, inbox slots and excess
capacity also charge the pictures term. A layout's set copies the
text of each way
whose picture has come, at most 4 MiB, into the page's budget. A page
whose `style` elements, gathered sheets and `style` attributes hold
no `url(` or `src(` (td-page's `sheets::names_url`) makes no
background pictures, so such a page with no `img` holds no pictures
at all, as before. Painted as "Painting" says ("Background
pictures").

**SVG pictures.** An SVG picture is read and painted by td-picture
(td-picture/DESIGN.md, "SVG pictures are painted"), on the render
thread as a raster is decoded, at its natural size in CSS px times the
window's scale, under the pictures term. It is held as an
`Inline::painted` (td-page/DESIGN.md §5, "The caller"): laid at its
natural size, fractions kept to 1/64 CSS px, over its candidate's
density, as a relayout lays it too, whatever pixels it was painted in;
at its natural size at scale two it draws with no copy. One with a
natural ratio and no natural size, a viewBox and no width or height,
is held as an `Inline::ratio`: laid by its ratio alone, filling the
width it has (CSS 2.2 §10.3.2's suggestion, as browsers lay it), not
in the default object size's box it is painted in. In a box that
shrinks to fit (a float, an inline-block, a table cell) a ratio alone
contributes no width, so is laid 0 there, as Blink and Gecko lay it;
under a percentage width it contributes 300, as Blink's does
(td-layout/DESIGN.md §5, "Intrinsic sizes"). svgz comes decoded by its
`Content-Encoding` (net/src/fetchd.rs). A `data:` SVG's type is its
URL's, `;base64` read with spaces before `base64` as Fetch reads it; a
raw `#` in one ends the URL there, as the URL parser has it, so the
drawing is cut short: a browser shows such a picture as broken, td-web
what td-html reads of the rest. The painting is bounded four ways:
- **Work.** Three terms, in td-page's units (at their slowest
  measured 5 ns; the corpus's median drawing at 4096 pixels spends 36
  Mi): an attempt spends at most `PICTURE_PAINT_WORK` (64 Mi, about a
  third of a second); all of one picture's attempts at most
  `PICTURE_PAINT_TOTAL` (128 Mi: an attempt at full size and the
  halvings after it), so no one picture spends its page's work; and a
  page's pictures together at most `PAGE_PAINT_WORK` (192 Mi, about a
  second). One painting spends from what the page has left and is
  charged what it spent as the spending drops, on return or as a panic
  unwinds: only the render thread spends, one painting at a time.
- **Memory.** Its drawing, the painter's scratch, layers and masks and
  its pixels are charged to the pictures term, `PICTURES`, and all but
  the pixels returned before it is put in the inbox; a refusal returns
  them all. 48 MiB admits a full-window SVG at 3840 by 2160 (31.6 MiB
  of pixels, 3.33 MiB of scratch, the drawing at most td-svg's bound).
- **Cancel.** The painter is stopped by the page's inbox's flag, set
  as its page is left, reloaded or stopped, so a page gone ends its
  painting within the painter's 64 rows.
- **Reading.** td-svg bounds each picture's reading by its own work
  (`MAX_WORK`), not by the paint work, so even 128 pictures could
  each spend it: 128 bodies of 4.7 KiB, a group of 1100 empty comments
  used 24 by 24 by 24 times, each child stepped over a unit, took about
  7 s to read, measured on this host. A page's SVG pictures, fetched and
  `data:` alike, are read within two budgets, its life long.
  `PAGE_SVG_WORK` (64 Mi) is td-svg's work, td-html's parse steps among
  it, as td-svg lends td-html what is left: so tokens costlier than
  their bytes, many short attributes a tag compared with each other, are
  bounded by it. Each is read within what is left, at most `MAX_WORK`
  (`td_picture::Paint::reading`, td-svg's `Options::max_work`), and
  charged what its reading spent, read or refused
  (`td_svg::parse_spent`): a broken or mis-declared picture costs only
  what reading it took, and only one refused for the work spends all it
  was lent. `PAGE_SVG_READ` (4 MiB) is its bodies' bytes, for the costs
  the work undercounts, such as unknown character references: each is
  charged its body's length before td-svg reads it. One past what is
  left of either is not read, shown as `Why::Failed`; a page past them
  loses the rest of its SVG pictures so, and a raster is charged
  nothing. A body td-svg refuses unread, past its `MAX_INPUT` less a
  leading byte-order mark, or not UTF-8, is refused uncharged. A
  candidate a picture falls to after `Why::Room` is read and charged
  again, so falling multiplies nothing past the budgets. A replacement
  for an SVG shown, as a `<source media>` crossing its breakpoint asks,
  is asked for and read from them too: one they refuse leaves the
  variant shown as it is. Only the render thread spends the budgets,
  charging each picture what it spent as it ends, so the window thread
  never sees one emptied by a reading under way. What they bound is work
  and bytes, not time: a unit of td-svg's work, td-html's steps among
  them, is meant to cost about what a step of td-html's tokenizer does,
  about 5 to 10 ns on this host, and its charges are calibrated to that
  (td-svg/DESIGN.md §7, td-html/DESIGN.md); the bytes bound the shapes
  whose units cost more. Their cost is the render thread's time, not the
  window's. The costliest shapes measured on this host (release build,
  `pictures` test `measure_svg_reading`, the least of five runs on a
  host loaded 13 to 14 on 16 cores), with what each unit cost: for the
  work, 96 bodies of 14 rects used 16 by 16 by 16 times, each element
  visited 8 units, 0.44 s for the 64 Mi (6.6 ns a unit); `<b>` tags of
  255 attributes cloned by td-html, a paragraph each, 0.37 s (5.5 ns);
  five of the stepped bodies 0.23 s; 255 short attributes a tag 0.25 s,
  in `<body>` tags 0.21 to 0.22 s. For the bytes, four 1 MiB bodies of
  unknown character references 0.30 s, spending 14.8 Mi of the work (19
  ns a unit), and of runs of `<` 0.28 s, spending 8 Mi (33 ns a unit). A
  diagram as a tool exports one spends about 3.7 units of the work a
  byte, and 2100 distinct SVG files on this host 3.6 (half of it
  td-html's steps; 4.6 at the 95th percentile, 6.7 at most), so 64 Mi
  holds 4 MiB of them about four times over, and five 256 KiB diagrams,
  past 1 MiB, are read.

An attempt refused for its work or room is not the picture's end: it
is painted again at half the scale, down to an eighth of the window's
(td-picture's `LEAST_SHARE`), still laid at its natural size, and only
past that shown as one that failed (`Why::Failed`), or as one the term
had not the room for (`Why::Room`). An attempt that may be halved after
is lent at most half of what is left, so a nearly spent page has a
picture painted lower rather than spent on one attempt at full size;
the last, at its least, may take all of it. Each attempt is first held
to the pixels its share pays to clear. `measure_svg_pages` (ignored;
run alone, release) paints each of these once, unbounded, and counts
how many of it one page shows under these terms, at the scale asked
and lower, before one is refused; on the host, 1.4 to 2.3 ns a unit
(the 48 px icon's 7 ns at scale 1 is its set-up, not its units):

| Picture                                  | Scale 1                      | Scale 2                     |
| ---------------------------------------- | ---------------------------- | --------------------------- |
| a 48 px icon (gradient, stroke, path)    | 0.05 Mi: 128 shown           | 0.18 Mi: 128                |
| a 600x400 diagram (40 boxes, 30 curves)  | 1.23 Mi: 128                 | 4.46 Mi: 42, then 1 lower   |
| an 800x600 diagram of 200 stroked boxes  | 3.75 Mi: 50, then 1 lower    | 14.3 Mi: 12, then 2 lower   |
| a 1200x600 hero over a gradient ground   | 17.7 Mi: 9, then 9 lower     | 70.9 Mi: 12 lower           |
| a 1920x1080 gradient ground              | 49.4 Mi: 2, then 9 lower     | 198 Mi: 6 lower             |
| 1024 translucent 2048 px squares         | 1030 Mi: none                | 4110 Mi: none               |

The table uses 128 pictures. What degrades is what passes an attempt's 64 Mi
at the window's scale, a large gradient at scale 2 above all, painted
at 1 or lower and drawn scaled; a picture drawn in many ops that passes
64 Mi there and costs 32 to 64 Mi at half of it; and what a nearly
spent page still paints. What fails is what costs past its total at
every scale, or follows once the page's work is spent.

Keeping each halving funded has costs, accepted for a page that ends
with as many pictures shown or more than spending each attempt whole
would, in every series measured to its limit:
- A picture costing C at its full scale is painted so only with 2C
  left, so a page shows about one fewer at full scale and the next
  lower: the 200-box diagram at scale 2, 12 where it was 13; the
  full-window gradient at scale 1, 2 where it was 3.
- One past 64 Mi at the scale asked in many ops, and 32 to 64 Mi at
  half of it, has spent 64 Mi of its total before it is refused, is
  lent half of the 64 left at that half, 32, and lands a halving lower
  even on a fresh page: a 1600 by 1200 picture with `viewBox='0 0
  800 600'`, a white ground and 200 stroked 120 by 60 rects spread
  over it (41.4 Mi at 1600 by 1200 pixels), at scale 2 is painted at
  0.5 for 106.6 Mi where spending whole would have reached 1; the
  table's lighter diagram stays under 64 Mi there. A gradient escapes
  this: its one op past what it is lent is refused before it spends.
- A small picture whose cost is in its shapes, not its pixels, is
  refused when the page has under twice its cost left, its pixel hold
  shrinking it no cheaper.

**Painting again at the box.** A picture laid in a box of other pixels
than it was painted in, by CSS or by its ratio alone, is painted again
at that box, so it is sharp there, as a browser's SVG image is:
- **Kept.** A fetched SVG keeps its body, at most `REPAINT_BODY` (256
  KiB), in the `Inline` (td-page/DESIGN.md §5, "The caller"), charged
  to a child of the pictures term of `REPAINT_BODIES` (4 MiB) a page;
  one past either is not kept, so not painted again, and is fitted to
  its box as a raster is. A `data:` one keeps none: it is read from its
  page's tree again.
- **When.** Once the page has been laid at one width, height and scale
  for `REPAINT_SETTLE` (250 ms, `PICTURE_SETTLE`), so a resize or zoom
  in steps paints a picture again once, at the size it ends at, and
  while no relayout or navigation runs, the first picture in tree order
  whose box's device pixels are more than one from its own on a side (a
  pixel is rounding), with no replacement out for it, and not painted
  or refused for that box already, is painted again on the render
  thread (`Lane::Repaint`), for the layout shown when it is posted. One
  is out at a time a page; the next is posted as the last comes, with
  no further wait, so many come one after another.
- **How.** Into the concrete object box (`Paint::object`,
  td-svg/DESIGN.md §2) that `object-fit` gives it, at the
  window's scale, in the box's device pixels: past td-ui's bounds, in
  those over `copy_factor`, the least whole factor holding it within
  them and `SOFT_COPY_SHARE` of the term, which the layout draws at
  that multiple with no copy (td-page/DESIGN.md §5), sharp where a
  copy would be soft. Each attempt and the picture's attempts are held
  as a first painting's, from a page's `PAGE_REPAINT_WORK` (192 Mi),
  apart from `PAGE_PAINT_WORK` so painting again never leaves a picture
  still to come unpainted, and given again whole for each width, height
  and scale the page is laid at, so many resizes never spend it out.
  Its body, kept or read again from the tree, is read from a
  `PAGE_SVG_READ` and a `PAGE_SVG_WORK` of their own, given again with
  `PAGE_REPAINT_WORK` for the same reasons; one whose kept body they
  cannot hold is not posted, and is asked again once they are given
  again.
  Its attempts are the box's halvings alone, never held lower by
  sixteenths as a first painting's are, so it comes in the box's pixels
  over the factor or twice, four or eight times it, each side rounded
  up, which the layout draws at that multiple with no copy when the
  settle's relayout lays it in the box it was painted for. One short
  of work for the box comes at the next halving below, at up to half
  the linear resolution and drawn as squares, where a hold by
  sixteenths would have come nearer the box and been drawn through a
  copy, which beside the old pixels might be refused. Its halvings go
  no lower than more than a pixel past the pixels it has on either
  side (td-picture's `Paint::least`), so none paints it no sharper,
  but for a box whose copy was refused, which any halving shows
  sharper than its placeholder; a page with less of its repaint work
  left than clearing the last halving at or above that least takes
  (`td_picture::last_halving`), its least attempt, refuses it
  unposted, its body not read in vain.
- **Shown.** Until it comes, the pixels it has are fitted to the box,
  as a raster's are. It comes into the inbox; those come are shown
  together by the next settle, which waits while one is out, up to
  `REPAINT_BATCH` (1 s) from the first come (no longer once its inbox
  is closed), so a page's pictures painted again take one relayout, not
  one each. The settle swaps each for the
  old one, keeping its natural size and density, so the relayout lays
  the same boxes, and lets the old ones go on the render thread. One
  that comes for a picture since replaced is let go; so is one for a
  box other than the one the layout shown lays the picture in, the
  window resized while it was out, at the settle, on the render thread,
  and that box is asked for after, as is the box it was painted for
  should the page come back to it: shown, it would need a copy beside
  its old pixels, which might be refused. Another picture come in the
  same settle may still move its box in the relayout; it is then
  copied there, or for one layout refused, until it is painted again
  for the new box. A replacement shown starts its painting again
  anew, whatever the one it replaced was painted for.
- **Refused.** One refused keeps the picture shown and its box is not
  asked for again: for its work, until the page's repaint work is given
  again; for anything else, for good, but for room as below. One
  painted lower than asked for its room is asked once more for the same
  box, once the relayout laying it has let the old pixels' copy go
  (below). One refused for its room while others come wait to be laid,
  or were laid while it was out, holding their old pixels, copies and
  new ones together, ends the batch: none more is posted, the next
  settle lays those come, and once all come are laid, at the relayout
  laying them or, should it be refused or taken before the refusal, at
  the next `repaint` with none running, it is asked again. Each such
  asking follows one more laid, so it ends; one refused with none come
  or laid meanwhile is refused for good. A box whose copy the layout
  refused, its placeholder drawn, is painted again for that box, at
  any halving down to `LEAST_SHARE`, though its pixels are within one
  of the box's: it needs no copy, so it is shown once it comes. Its
  placeholder shows from the relayout that refused the copy, a resize
  say, until then: `REPAINT_SETTLE` and the painting.
  Leaving the page, or `Escape` while pictures come, closes its inbox,
  which stops the painter as a first painting's; what it puts after is
  let go, and the page paints none again.

Its memory: while it paints, the term holds the old pixels, their copy
fitted to the box in the layout shown (none where the box is a whole
multiple of them, or the copy was refused), the new, and the painter's
scratch, drawing and layers; once it comes, the old, their copy and
the new until the settle; then, while the relayout lays it, the new
and the old copy, held by the layout shown beside it, and no copy of
the new where the relayout lays it in the box it was painted for,
which is drawn with none, until the relayout lets the old copy go. The
new is charged as it is painted, before the old is let go, so the peak
is the old, their copy, the new and a first painting's scratch, and in
a batch every other come and not yet laid with its old pixels and
copy: for a box within td-ui's bounds and the copy share, the copy is
the box's own size, so a box near half the term paints first at half
its scale. Such a one is asked again once, the old copy then let go
and the half-scale pixels, each side half the box's rounded up and
marked as painted for the box, drawn at 2 with none (td-page/DESIGN.md
§5; so at 4 or 8, and past td-ui's bounds at those times the copy's
factor), and comes whole, an odd box too: a 600 by 400 SVG laid 1600.5
by 900.5 CSS px at scale 2 comes in 1601 by 901 and then 3201 by 1801
pixels. Five 1000 by 562 SVGs laid 1600 by 900 at scale 1, painted
again in one batch, come whole, those refused for room beside the
batch asked again after it. What remains: a picture whose old pixels,
their copy and the new pass the term with nothing else to let go, and
no halving above the pixels it has, is refused for good and keeps its
copy (the 200-box diagram and the gradient at scale 2 below).
`measure_repaints` (ignored; run alone, release) paints each typical
picture, first painted at its natural size, again as the window would
at a 1600 by 900 CSS px box, the term holding the old pixels' copy;
each cell is the pixels it comes in, the work spent, the time, the
term held before and with the new, and for one short of room its
asking again:

| Picture                       | Scale 1                                 | Scale 2                                                                  |
| ----------------------------- | --------------------------------------- | ------------------------------------------------------------------------ |
| a 48 px icon                  | 1600x900, 15.3 Mi, 28 ms, 5.5/11.0 MiB  | 1600x900 for its work, 20.8 Mi, 42 ms, 22.0/27.5 MiB                     |
| a 600x400 diagram             | 1600x900, 6.5 Mi, 9 ms, 6.4/11.9 MiB    | 1600x900 short, 12.0 Mi, 25.6/31.1 MiB; again 3200x1800, 24.8 Mi, 30 ms |
| an 800x600 diagram, 200 boxes | 1600x900, 10.7 Mi, 14 ms, 7.3/12.8 MiB  | refused for its room, 0 Mi                                               |
| a 1200x600 hero               | 1600x900, 35.5 Mi, 70 ms, 8.2/13.7 MiB  | 1600x900 short, 41.0 Mi, 24.7/30.2 MiB; again refused for its work, 5.5 Mi |
| a 1920x1080 gradient          | 1600x900, 35.7 Mi, 69 ms, 13.4/18.9 MiB | refused for its room, 0 Mi                                               |

At scale 2 the icon is painted again at scale 1: its attempt at 2
passes `PICTURE_PAINT_WORK`, which asking again would not change. The
200-box diagram and the gradient, whose first paintings, 1600 by 1200
and 1920 by 1080 pixels, leave no halving above them, are refused
where the old pixels, their 22 MiB copy and the new would pass the
term, and keep their copy. The 1024 squares are refused at first. A
page of 64 icons laid four times their size, by the real clock
(`measure_repaint_batches`, ignored, release), is shown and painted
again whole in 0.51 s with three relayouts (its first, its pictures',
and their painting again's); 128 take the same.

The picture is a closed document: td-picture is given its bytes and no
fetcher, and td-svg resolves nothing but `#id` within it (td-svg/
DESIGN.md §6), so its `<image>`, a `<use>` or `url()` naming another
document, an `@import` and a font fetch nothing; painted again, it is
read from the body it kept or its page's `data:` URL, never fetched. A
navigated SVG is named and offered for saving as another type is, not
shown.

**Inline drawings.** Supply td-ui's `ASCII_BITMAPS` for the short
horizontal SVG text runs measured by scripts (td-svg/DESIGN.md §2
and §4). This draws printable ASCII in the same fixed cells, with a
question mark for other scalars. It uses the existing path, clip and
work limits, including on repaint. Text in an SVG loaded as an image
gets no face. SVG text has no separate page text or selection boxes.

An `<svg>` written in the page, the outermost SVG
`svg` element with only HTML elements above it (td-page's
`Tree::drawing`), is a picture of the page in tree order with the
`img`s. td-dom projects it as a leaf and td-layout lays it as a
replaced box, sized as an `img` is: its CSS size, then its `width` and
`height` attributes, then the picture's natural size, which lays a
drawing with neither at 0 by 0 until it is painted. None of its subtree
is laid as text. It is never fetched and takes no slot: once a layout
gives its box, it is posted to the render thread with its box's
computed `color`, together with every other drawing then wanted, as one
batch (`Lane::Drawings`), one batch out at a time: the render thread
paints them one after another, answering each as it is painted, so they
come together and one settle lays them, where a drawing a poll, at the
window's 50 ms poll while pictures come, would take a page's 128 icons
6.4 s and a relayout each settle. The batch is posted apart from the
images' fetches, wherever its drawings stand: an image waiting on a
slot, or on the `data:` lane, holds back none, and the images are still
asked in tree order. With no box, `display: none` as a sprite sheet is,
or a media rule hiding it, it is refused `Why::Skipped`, spending
nothing, and the status row counts it as shown; a layout shown that
gives it a box, as a resize past that rule does, wants it again. Painted
again (below), a drawing's look includes its box's color, the
computed map fingerprint for drawings that may read page variables
(`Laid::drawing_revision`), the window's scale and the exact CSS
size of its fitted object
(`Laid::laid_size`), its viewport and what its media queries read, as
well as its device pixels: a fixed-size icon whose inherited color a
breakpoint changes is painted again in it, and so is one whose box has
the same pixels at another scale or another CSS size its pixels round
alike; each from the page's repaint work. Its pixels within one of its
box's are near enough only for the viewport it was read at, and a
painting again reads that very size, not the one its device pixels
round to: a 20.25 px box recolored is read at 20.25, not 20. It is
painted in its laid box's device pixels over its copy's factor
(`td_picture::Paint::pixels`), which the layout draws with no copy,
not in the 21 that 20.25 rounds up to at scale 1, which would want a
copy, one refused leaving it blank, not asked again. A painting for a look the layout shown no longer gives it is let
go as one for another box is, and so is one for a drawing the layout
no longer lays, hidden while it was out: the pixels shown stay. A first
painting out as the look changes is laid, for its size, then painted
again. A painting again refused, for want of the page's repaint work as
any picture's is, leaves the drawing in its old look until that work
is given again at the next width, height or scale, as such a refused
picture keeps its old pixels; it is not asked again meanwhile. A
drawing is first painted at the scale of the layout that gives it its
box, and for that box, in CSS px: its viewport and what its own media
queries are of, so one laid by CSS needs no painting again. That box is
a block-level drawing's content box but an inline one's border box, its
line's replaced fragment (td-layout/DESIGN.md §4), which hit testing,
selection and its line's overflow are of too: a padded or bordered
inline `<svg>` reads its percentages and its own media queries at its
border box, and is drawn over its padding. A box with no area,
`width: 0`, is painted as such, a clear pixel and its intrinsic size,
none of the page's paint work spent on it; laid at a size, it is
painted again for its box. One given a width alone, `svg { width: 1em }`
with a viewBox as icon sheets set, is laid with no height until its
ratio comes: td-picture paints it at the box that ratio gives, as its
layout will derive it to the bit, and its answer carries that box
(`td_picture::Painted::object`), which its look takes as its viewport;
laid there, it is not painted again, and none of the repaint work is
spent (`width_only_drawings_paint_with_no_repaint_work`). It is read
once, but read again at that box when its viewport or own media were
the box's (`td_svg::Drawing::read_box`), its bytes then charged again
to `PAGE_SVG_READ` and both readings within one `MAX_SVG_WORK`. Short
of those bytes or that work, or its painting at that box refused for
the page's paint work, it comes measured, a clear pixel with its
natural size and ratio, for the box asked (`Blank::Measured`): laid
at its own box, its max-height's or another, its box is recorded with
no copy of that pixel fitted to it, nothing drawn there
(`Laid::measured`), and it is painted again for it, down to
`LEAST_SHARE`, its placeholder no detail to keep
(`a_measured_drawing_is_laid_with_no_copy_and_painted_whole`: at 3000
by 4000 a copy would hold 48 MB of its 64 MiB term and leave its
painting again half the size;
`a_narrow_measured_drawing_is_painted_again_at_an_eighth`). Until that
comes its box is blank, and the status row counts it not shown, as a
picture whose copy was refused is
(`a_drawing_measured_only_and_not_painted_again_is_not_shown`). An SVG
`img` of a zero natural side is a clear pixel at any box
(`Blank::Empty`): laid with no copy alike, but never painted again
(`an_empty_svg_image_is_not_painted_again`). A reading again takes its bytes only
when the work left can pay td-svg's first charge, the markup's length,
and a painting stopped as the page goes is stopped, not measured. One with a
height alone is given its width alike, and one with no ratio is a clear
pixel. A `height: 0` the page set with a width is not told from
an auto one there and is painted at its ratio's box too: no more than
any first painting costs, within the same budgets, and nothing is shown
of it, its box laid with no height. A min or max that the layout then
holds the box to makes another box, painted again for it. One the
layout lays in no box is painted at its natural size and laid by it. A batch short of room for itself, or for its index
of its drawings' boxes, is refused for its room at its first drawing,
never posted with drawings that lost their boxes. One a layout shows after Escape stopped the page's
pictures is stopped, never asked of the closed inbox. There `Tree::svg_markup` writes its subtree out
(td-page/DESIGN.md §6) into a string charged to the pictures term,
within td-svg's `MAX_INPUT`, a drawing past it refused uncharged; the
markup is painted as an SVG picture is, its reading charged to
`PAGE_SVG_READ` and `PAGE_SVG_WORK` and its painting to
`PAGE_PAINT_WORK`, but inline (`td_picture::Paint::inline`, its
viewBox fitted to its box by `preserveAspectRatio`, with none at its own
size in the corner, a user unit to a CSS px) and in that `color`, which
its `currentColor` is. If the drawing may use variables, both the
batch and a repaint share its box's computed custom properties for
td-svg's colors and text sizes. The same page map supplies variable
font sizes for synchronous measurements. A drawing's own `:root`
color palette, including a style
inserted under SVG definitions by a script, stays local to its
reader (td-page/DESIGN.md §6 and td-svg/DESIGN.md, “Cascade”). It keeps no body: painted again at its box, it is
written out again from the tree (`Source::Drawing`), charged to
painting again's reading as any SVG's is. A drawing refused, by those
budgets, td-svg or the term, is blank: no placeholder frame, as a
browser draws a broken one. It is a closed document as a picture is:
what it names in another document is fetched by nothing. What the page's
own CSS sets inside it (`fill`, `stroke`, a class's rules), a `<use>`
of another drawing's `<symbol>`, links in it and finding its text are
not done. To come: an inline drawing read and drawn in its content box,
as a block-level one is, its padding and border beside it, once
td-layout records an inline replaced box's padding and border without
growing its fragment, which its hit testing, selection, `alt` text and
line overflow keep as the border box.

`measure_drawing_batches` (ignored; run alone, release),
polling the window at its own pace (`wait_ms`) by the real clock, shows
a page of 128 inline 24 by 24 icons in `currentColor` whole in 0.10 s
with one relayout, and 32 the same, the least of three runs alike;
posting one drawing a poll took 6.71 s and 23 relayouts for 128, 1.90 s
and 7 for 32.

### Web fonts

When the proportional faces load, td-web supplies a static 16×16
bitmap fallback for CJK, symbols and monochrome emoji to both layout
and paint. The 52,486 glyphs in `data/wide.bin` come from td's
pinned GNU Unifont 16.0.04 (`data/README.md`). `--font-license`
prints provenance and notices. Other programs and the fixed cell
grid retain their usual fallback. Multi-scalar emoji show their
individual glyphs, with joiners and variation selectors invisible.

A page's `@font-face` rules (td-css/DESIGN.md, "Font faces") are kept
with its styled document, those of its own sheets with a source td
reads, in cascade order up to td-css's `MAX_FONT_FACES` (256)
(`Styled::font_rules`): a source of WOFF 1.0 or 2.0, TrueType or OpenType, or
of no `format()`. A rule offering only a collection, EOT or
SVG is not kept. The rules' strings stay charged to the sheets term, as
a computed style's shared strings do ("Memory"). Each rule carries the
index of the sheet it came from (td-css's `FontFace::sheet`), whose
base td-page keeps as it does for a background image's URLs
(`Styled::sheet_base`, "Background pictures").

**Fetching** (td-web's `fonts`). Once the page shown has a layout with
its own styles, the fonts its text wants (below, "Which are wanted")
are looked for once a page in their
rules' order, each from its rule's sources td reads, joined as a
background image's URL is (`subresource::sheet_url`): against the URL
a gathered sheet answered from, after redirects, as CSS Values 4
resolves a sheet's URLs against its response URL; against the page's
base for a `style` element's; and only when absolute for a `data:`
sheet's, which has no URL. A resolved address takes up to the
browser's 64 KiB, charged with the other sources to the fonts term.
The first source is asked first and each
failing one (its fetch failed or was refused, or what came is no font
that reads, or one td does not draw) giving way to the next, as CSS
Fonts 4 takes the first source that loads. A source of a scheme td-web
does not fetch, `data:` among them, is not fetched; a page wanting none, a text page or one laid without
its own styles (`F9`) asks for none. Each is a subresource as a picture
is ("Subresources", "Requests"): each hop checked by the blocking
lists as kind `font` ("Blocking"), a GET sent `public`, its redirects
followed, mixed content refused, `accept: font/woff2,font/woff,font/ttf,font/otf,
*/*;q=0.1`, its body at most `MAX_FONT_BODY` (4 MiB), its wait
`FONT_WAIT` (`PICTURE_WAIT`'s 30 s), and the page's own site's cookies
sent and kept; one whose sheet is foreign, as §6 "Cookies" has it
(had from another site at any redirect hop, or imported at any depth
by a sheet that was, a `data:` one included), sends and keeps none, as
that sheet's own imports do; a `style` element's fonts are the page's
own. Unscripted pages can draw another origin's font without CORS.
Only the glyphs reach the window. This may display a face where
browsers enforcing CORS draw a fallback. Scripted pages can measure
glyphs, so they load another origin's font only when CORS grants it,
under the stricter response and request rules in "Page scripts". This
implements CSS Fonts 4's CORS mode with same-origin credentials
(td-js/DESIGN.md, "Fetch").
Fonts take the slots
pictures take, within `PICTURE_SLOTS` ("Slots"), and are asked only
while no navigation is out. A font's thread hands a
`2xx` body to the render thread (`Renderer::font`), which decodes it
into the fonts term ("Memory") and puts it in the page's inbox, a
place a font. A TrueType font (`00 01 00 00` or `true`) or OpenType
CFF 1 font (`OTTO`) is copied,
WOFF 1.0 and 2.0 decoded by td-woff (td-woff/DESIGN.md), each held to
`MAX_FONT_BYTES` (4 MiB) and read by td-font's reader before it is kept;
WOFF 2.0 also caps the transformed stream at 4 MiB, admits Brotli
scratch from the fonts term and releases it before allocating the
reconstructed sfnt. Each decode starts with 32 Mi work units
(td-brotli/DESIGN.md). A CFF 1 page face, bare or in either WOFF,
must pass td-font's sfnt and CFF directory checks before publication.
Check and charge Type 2 programs as each glyph is drawn. A malformed
glyph may fall back to bitmap without dropping the other glyphs.
Scripted pages accept the additional MIME type `font/otf` under the
same complete-response, site and CORS checks. Collections and CFF2
are unsupported. The web package carries the IETF dictionary notice.
A source refused as any of these, too large among them, gives way
to its rule's next. A font of which none is left leaves its text in the
next font of its family list or td's faces. The status row names up to
three omitted families and counts any more. It reports the CSS rule
limit separately, giving the first family omitted there and the count.
Names display at most 32 characters each, with controls, directional
overrides and delimiters replaced. No URLs reach the row. The row also
counts families with a source too large ("Slots").

**Laid as they come.** The window takes the inbox at each poll, each
font come making a new set of the page's fonts (td-page's
`PageFonts::with`). Those come are laid by one relayout `FONT_SETTLE`
(`PICTURE_SETTLE`'s 250 ms) after the first of them, never while a
relayout runs: a layout alone, the page's text measured in its fonts
on the render thread (the relayout carries them, `Lane::Again`'s
`page_fonts`), and a relayout for any other cause lays the fonts come
by then. Until then the page is drawn in td's faces, as CSS's
`font-display: swap` draws it, whatever the rule's `font-display`
says. Each frame gives the raster the layout's fonts, or none when it
draws no layout (td-ui's `Raster::set_page`; above, "Memory").
`Escape` stops the fonts still to come with the pictures, those come
staying, the status row saying `fonts stopped` when no picture was; a
page let go, overtaken, reloaded or stepped down to rung 3 lets its
fonts go on the render thread, their fetches told first.

**Matching** (td-page's `faces`), CSS Fonts 4 §5.2 as far as td's
descriptors go: a computed family list is read in order, a family td
draws itself (a generic, `Noto Sans`, `Noto Serif`; above, "Faces")
ending it, and each of its first `CHAIN` (4) other names that names
page fonts gives a group of them: of that family's fonts, those whose
style is nearest (italic before oblique before normal for italic,
oblique before italic before normal for oblique, normal before oblique
before italic for normal), then whose weight is nearest (a weight in
its range; from 400 to 500 heavier up to 500, then lighter, then
heavier past 500; below 400 lighter, then heavier; above 500 heavier,
then lighter; nearer first within each). Every font of the group with
that very style and weight is in it, so a family split by
`unicode-range` (Google Fonts' subsets) is one group. A scalar is drawn
in the first font, group by group, whose `unicode-range` covers it and
whose character map has it (td-font's `PageFaces::maps`); none has it,
in the style's own family (above, "Faces"). There is no bold or italic
synthesis: a font is drawn in its one style. A page's fonts are
td-page's `PageFonts`: td-font's `PageFaces` and a copy of each rule,
immutable, a font more being a new set (`with`). A glyph can address
every CSS rule by its byte index. No lower rule or face cutoff applies
after parsing. Retained font bytes still share the page's fonts term.

**Measuring and drawing.** td-page's `Measure`, its wrapper of
td-layout's measure over td-font's metrics, given a page's fonts
(`set_fonts`) hands their faces to those metrics, remembers each style's chain of them
(cleared with the styles and when the fonts change) and measures each
scalar in its font (`family_of`), so td-layout lays the page in them,
its geometry and glyph ink bounds among it, and every pipeline step
takes that measure; a layout keeps the fonts it was measured with
(`Laid::fonts`). Every replay of a layout's advances measures with
the layout's fonts (`Measure::follow`, a no-op when the measure has
them): a paint follows itself and draws each glyph in the font
measured for it (`Measure::resolver`, the same choice), so a paint and
its layout never disagree; placing, selecting and hit-testing replay
through whatever `FontMetrics` they are given (td-layout's
`source::extents_until`), so their caller follows before passing its
page measure: the window takes its measure for the layout shown
through one path (`measure_of`), which follows the layout, so a click,
a drag, a word, a caret's motion or a link found over a page laid in
its fonts lands where its glyphs were laid and drawn, even before a
frame of the new layout. Which fonts map a scalar is remembered in the
measure, twice (`faces::Coverage`, 1024 places each, 16 KiB in all
charged to the fonts' budget): one for its measuring, a paint's replay
among it, one lent to each paint's resolver and given back, so neither
forgets for the other. While the page's fonts stay, a window's measure
asks a font's map about a (font, scalar) pair once, and not again
while it remembers it; the places are direct-mapped, so a pair is
asked again once another taking its place was, and a page whose text
shown holds more than 1024 pairs asks some at every paint. New fonts
forget both, a coverage given back for fonts since replaced is
dropped, and one with no places (a resolver asked while another was
out) does not replace the measure's. The window's raster draws the
fonts once given their faces (td-ui's `Raster::set_page`;
td-ui/DESIGN.md, "Page faces").

**Which are wanted** (`faces::wanted`): for each text box, its style's
groups, and for each block of 256 scalars its text holds (each plane
past the basic one a block), the fonts of the first group with a
`unicode-range` meeting the block, as CSS loads a font only for text in
its range: Latin text in a family split by subset wants the Latin
subset alone. A style is matched once while boxes of it follow one
another. The walk spends at most `MAX_WANT_WORK` (4 Mi) units, a family
compared, a scalar read and a range looked at each one; past it, what
was found is wanted.

### Places, find, selection and links

**Places.** A place in a page is a DOM position: a text node and a
byte offset in its decoded text on a scalar boundary, or before or
after a replaced element. Places are ordered by the tree-order table,
four bytes a node (1 MiB at td-html's `MAX_NODES`). td-layout lays
normal flow, tables and flex and grid containers in tree order (a flex
or grid item's lines, as a table cell's, item by item and line by line
whatever its alignment or baseline moved, a `row-reverse` row mirrored,
`order` or its grid lines placed it; an anonymous item's naming its
container and ending its paragraph, td-layout/DESIGN.md §5, "Flex",
"Grid"), puts a float's lines after
the line it was met in (td-layout/DESIGN.md §5, "Floats") and an
inline-block's after the line holding it ("Inline-blocks"; an inline
table and an inline flex container are inline-blocks here and below,
their cells' and items' lines their own), so
its
lines are in the tree order of their starts and the fragments in each
in tree order, a float's or an inline-block's lines starting and ending
between two places of the line holding it: relative offsets move what
is drawn, not the order. An inline-block's placeholder in that line
(a `ReplacedFragment` with `atomic` set) has the place before it as its
start and, as its end, its subtree's last node at an offset no piece
reaches: past every place in its subtree, so the line holds its lines'
places, and before any place after it, so a piece that follows it,
even where it is the last node of an enclosing inline-block or float,
starts on its own line. A place's line
is the last starting at or before it, or, past the last of a float's
lines, the line they lie in: td-page keeps each line's enclosing line
and its paragraph's lines before and after it (`Laid::outer`,
`Laid::joins`, for a page with floats or inline-blocks one pass over
the lines' places as a layout is taken, twelve bytes a line); a line
laying nothing (a `<br>`'s) lies where its box starts, so one last in
a float or an inline-block is within the line holding it, as the
box's other lines are. A fragment names an HTML element, or an inline
drawing by its root's `id`, but nothing inside a drawing or any other
subtree that is not HTML (`Tree::target`): a `foreignObject`'s HTML has
no box. A fragment target is the least place at or after its element among the
lines from the outermost one its place's line lies in until one
starts past it, so an empty target between two floats or
inline-blocks of a line is the line's next piece. A **paragraph**, the
unit find matches within and `Shift+Up` and `Shift+Down` move by, is a
run of one block container's lines: text either side of a child block
is two paragraphs and a preserved newline or a `<br>` ends one, but
the lines of a float or an inline-block, laid after the line it is met
in and before the paragraph's next, do not, so a paragraph goes on
past them, and their own text is paragraphs of their own. The text is
walked in tree order: a paragraph's lines in turn, and a float's or an
inline-block's lines where it lies among the pieces of its line, or,
for a float met past its line's last piece, before the paragraph's
next line, then the rest of the paragraph; a float met before its
line's first piece, or past its paragraph's last line's last piece,
lays its lines before or after them, paragraphs of their own that are
the float's text still. Find, copying and §8's keys
take that order. A selection copies what is painted selected, the
scalars starting from its start to before its end, from the outermost
line its start's lies in until a piece starts at or past its end. The
page's end is the latest along its last line's enclosing lines; and
`Tab` from the screen scans the links, whose first lines are not in
tree order past a float's or an inline-block's: a link laid as an
inline-block is first on the line holding it, by its placeholder. A
point on a line and on an inline-block's line within it, as one inside
the inline-block is, falls on the inner one. td-web
reads both from td-layout, each line naming the block that laid it
and how it ended (`Line::block`, `Line::end`, td-layout/DESIGN.md §4,
"Line ends"), not from gaps between lines.

**Find** searches each paragraph's text as td-layout displays it,
spaces collapsed, a tab taken as a space, as in the query, and a
replaced scalar as U+FFFD, with the white
space a `Wrap` end leaves between lines put back as Copying puts it
(none at an edge, nor across a `Split`) and an image's `alt` text in
its place, in tree order and not past a paragraph, nor across an
inline-block's placeholder or the place in a line where a float's or
an inline-block's lines lie, whose text is searched as its own
paragraph (above, "Places"): text either side of one is apart, as are
a float's text and its line's, so matches stay disjoint in tree order
(but where two pictures' `alt` texts stand together, whose matches may
overlap). Past a float or an inline-block the paragraph goes on, so a
match runs across the wrap of a line whose float's or inline-block's
lines lie between it and the next, as across any wrap.
It ignores case, each character looked at once (Knuth, Morris and
Pratt), so a search costs the text searched whatever the query, and
each line enclosed by others is looked at once more for each, to find
where its lines lie; at most `MAX_HITS` matches, which do not overlap.
Text with
no fragment (`display: none`) or not painted (`visibility: hidden`) is
not found, nor is a list marker, which is no fragment's text, nor generated
text (below, "Generated text"). Matches
are places, so they outlive a relayout; showing one
scrolls its line into the pane, and each is marked by the pixels its
glyphs span, the advances replayed through the layout's metrics, since
td-layout keeps no glyphs. Find and copy use text before CSS case
conversion. Where several painted glyphs represent one source scalar,
their shared source range selects them together.

**Selection** is two places, kept unchanged by scrolling, a relayout,
`F8` and a resize. A point of the pane falls on a line by its height
(an index of the layout's lines by height, which cannot be a binary
search of their order inside a table, where line order is not y order,
td-layout/DESIGN.md §5, "Tables": each run of 64 lines keeps the span
its boxes cover, which bounds how near any of them is, so the nearest
run's lines are scanned by y and then x, and then only those of runs
no further), on a fragment by its x,
and between scalars by the halves of their advances, replayed through
td-layout's `inline::replay` with the layout's metrics and the style of
the block that laid the line (`Line::block`, td-layout §3), which sets
the tab stops according to its inherited `tab-size`. Replay gives a tab
the advance to its stop and its own byte, and refuses a fragment whose
advances do not sum to its width, an untabbed one only after reporting
its scalars, so the window thread gathers a fragment's scalars before
it acts on them; left of
a line is its start and right of it its end, above the page the first
line's start and below it the last's end.
§8's keys move by scalars, words and paragraphs taken in tree order
across fragments, a step into a float's or an inline-block's text and
out of it one of its own, as between paragraphs: each key goes one way
in tree order from any place, until the page's edge, and `Shift+Up` and
`Shift+Down` past their paragraph's start or end go to the latest
paragraph start before the place or the first paragraph end after it,
a float's or an inline-block's among them; a double click
selects a word, which ends at such an edge, and a triple click a
paragraph. A scalar laid with no advance, a combining mark, is never
parted from the scalar before it: no place falls between them, a point
past the base's middle falls after its marks, the keys step over the
two as one and a word holds its letters' marks. Text not painted
(`visibility: hidden`) is not selected: the keys and a word step over
it, and a copy leaves it out. A line laying nothing (a text page's last
newline, a paragraph's last `<br>`) holds no place: a place at the end
of the line before it is on that line.

The page engine applies `user-select` (td-page/DESIGN.md, “Page
selection”). A forge command block selects as one unit. A patch's
decorative line numbers remain readable and searchable but are
excluded from the selected text.

**Copying** takes the text between the two places in tree order, a
float's and an inline-block's where they lie (above, "Places"), as it
is shown, browsers' order: a float's paragraphs, block-level, set off
from the text around it by a newline at its edges where it shows any
text and by nothing where it shows none, within the cell it lies in by
a space, as that cell's paragraphs are, none after text ending in one,
and never in place of a row's
tabs, its own paragraphs and cells parted as anywhere; an
inline-block's text in its line, a newline only between its own
paragraphs (an inline table's rows and caption are such paragraphs,
its cells parted by tabs: `one <table style=display:inline-table>`
with rows `a`, `b` and `c`, `d` before ` two` copies as
`one \na\tb\nc\td two`, a newline before its first row and none
after its last), its placeholder
no text but a piece, which keeps the separator owed before it:
fragments' painted text, neither `visibility: hidden` text
nor a hidden item's marker; after a `Wrap` end the white
space laid between its line and the next line with a fragment, read
from the source between them, or across two text nodes from the
first's tail when that is white space, else from the next's head, and
beside a replaced piece (an image, an inline-block) from the text
node on its other side, as
laid: one space where spaces collapse, the preserved run in pre-wrap,
none at an edge, and past a cut only what td-layout dropped as space,
never the tree's bytes between, which can hold hidden text or runs
that collapse; it goes before the next line's first piece shown, or,
where a float's lines lie ahead of that piece, before or after them as
its places lie, none where they lie among them. A line of spaces
alone has no fragment and no
place, so that gap is copied once, however many `Wrap` ends lie in
it. A `wbr` contributes no text. A discretionary hyphen copies as
its source U+00AD whether it was painted or hidden.
After a `Split` nothing is copied. After each paragraph one
newline, whether a newline, a `<br>` or its block ended it; a copy
ending where a line starts with text or a picture ends in that newline
exactly when the next scalar would be copied after one, so not
mid-paragraph at a wrap (where the line starts with an inline-block,
it may not yet: §11); and
for a
replaced element its `alt` text when the selection holds it whole (a
picture in a line: a block-level one, `img{display:block}` or a flex
item, which td-css blockifies, lays no fragment, so it has no place
and nothing of it is copied:
`<div style=display:flex>ab <img alt=IMG> cd</div>` copies as `ab\ncd`); at
most `MAX_COPY`, measured before it is gathered. A list item's
marker, td-layout's `MarkerFragment` (generated text naming its item and
no byte, td-layout/DESIGN.md §5, "List markers"), is copied as its
`text()` shows it at the start of the paragraph its line begins, as
that paragraph's text is, after the newline a float's edge or
paragraph owes before it, when
the selection holds that start, an outer item's before an inner one's
where they share a line; one whose item laid no line, an empty item, is
copied as a paragraph of its own, its trailing space dropped, when the
selection spans its item in tree order (it has no place of its own),
before the line after it; no place lies before the empty items ahead of
the page's first place, or after those past its last, so only a
selection of the whole page, from its first place to its last, holds
them. A marker is no
place: a point on an outside marker, left of its line, falls on the
line's start, and one on an inside marker, before the line's first
fragment, on the same start, and the keys step over it. A table is
copied as rows of cells: within a row, a cell's paragraphs are joined by
a space, whatever ended them, `<br>` included, and cells by a tab, and
each row ends in a newline, so a copied table pastes into a spreadsheet
a row a line. An empty cell lays no line, so td-web takes a row's cells
from the box tree (its `table_role` children) rather than from lines,
and an empty one between two laid cells still gives its tab; empty
cells before a row's first laid cell give none. Cells come in tree
order, as td-layout lays them (row by row, each row's cells left to right,
td-layout/DESIGN.md §5, "Tables"), and td-web tells a cell's and a row's
boundaries from each line's `Line::block` and its box parents, by
`StyledDocument::table_role`. A row or cell CSS left anonymous has no
box (td-layout/DESIGN.md §5, "Anonymous objects"): an anonymous cell's
lines name the box holding its run, so a CSS table's anonymous ones give
no cell boundary and their content is copied as the paragraphs it lays,
and cells in a row CSS left anonymous are one row by the box holding
them, so the cells of two CSS tables are two rows;
a selection that starts or ends inside a table and holds more than one
cell copies the cells it holds, partly held ones from or to its place,
with the same separators, and one within a single cell copies it as
ordinary paragraphs, joined by newlines.

**Generated text**, a `::before` or `::after`'s (td-layout/DESIGN.md,
"Generated content"), is laid and painted ("Painting") but holds
no place: a generated fragment is no piece of its line (td-page's
`text::items` passes over it), so find does not search it, no
selection starts, ends or marks in it, a copy leaves it out, and the
keys step past it. The text either side of it runs on as if it were
not there: `ab<b>cd</b>` with `b::before { content: "x" }` finds `bcd`
and copies `abcd`. A line of generated text alone, a block
`::before`'s, lays no piece, as a `<br>`'s line lays none. This is
browsers' choice too: Chromium and Firefox keep generated content out
of a selection, a copy and find. It still counts for links: the
fragment names its originating element, so a link laying only
generated text is in the `Tab` ring (scrolled to by its line), a point
on generated text in a link is that link's, and its focus marks the
generated text with the rest of the link.

**Script-edited links.** HTML anchors built by script, including
fragment markup, and those with an edited href, target or rel keep
that fact in the published tree. A change of governing base marks
all links, as does a current history address different from the
fetched address. Reader view transfers the mark to its own anchor
as `data-td-edited-link`. Only a reader view uses this attribute.
Pointer, keyboard, menu, desktop, Save link and background tab
requests all use the document's authority. They exclude Strict
cookies (§6), use public reach (§4) and cannot hand a terminal
session to the desktop (§7). An unsupported scheme opens nothing.

**Links** are `a` and `area` elements with an `href` (td-dom's rule),
joined against the page's base: the first `<base href>` in tree order,
joined against the page's address, else that address. On a page with
script the element is joined, and judged, once: when it comes to be the
first, against the address the page has then (HTML, "frozen base URL"); a
script cannot write the base element's `href`. A move in the page's
history leaves it, and all the page names, where it was, and loads nothing again. Another base,
if its text is the same too, drops the sheets, as a changed sheet link
does, and loads pictures, fonts and icons again. Without a `base`
element links and forms are joined against the address now, and what the
page loads against the address it was fetched from. A fragment's or
replaced box's link is its nearest such ancestor, a generated fragment's
its originating element's, and a point's link that of
the fragment or replaced box under it; an image with no link opens its
candidate chosen (above, "Subresources"), else its `src`, on a click,
and the status row names it while the pointer is over it. `Tab` goes through the links
in tree order that laid a fragment or a replaced box, from the
focused link, else from the screen: `Tab` the first link on a line
shown or after it and `Shift+Tab` the last on a line shown or before
it, each going round the page; a link's place
being its first. td-web draws the focused link itself (below,
"Painting"). On markup pages, input also updates `:hover` on the
pointed element and its ancestors and `:focus` on the focused ring
entry. `:focus-visible` follows keyboard focus and editable fields.
`:active` follows the primary press target until release or cancellation.
It and `:focus-within` also match ancestors. The public text and search
fields defined in "Page scripts" can match `:placeholder-shown` while
empty with a placeholder. Private fields never match. `:disabled`,
`:enabled` and `:required` follow the current attributes and tree.
Only a state the compiled sheets use asks for a fresh cascade. As with
a disclosure, the window keeps showing the old layout until the new
one comes. A layout change alone never starts a pointer feedback loop.
Script measurements and publications keep the last displayed hover,
active press and focus for connected nodes. After dispatch, discard
pending styles of the previous snapshot and reconcile input against
the new layout.
A URL's
`#fragment` scrolls to the element whose `id` it names, else to an `a`
whose `name` it names, td-html's tree keeping both. If neither matches,
try again after percent-decoding a valid UTF-8 name. Native pages with
target rules cascade again on a changed `:target` before the final
jump. The target's computed `scroll-margin-top` shifts its line down
by that many CSS pixels, within the scroll limits. If the target lays
nothing, scroll to the next fragment in tree order. If none applies,
scroll to the top.
The title is the first `title` element's text, its spaces collapsed,
at most `MAX_TITLE` characters.

**Scrolling** is by device pixels within the layout's extent (its
overflow rectangle): `Up` and `Down` a body line (td-ui's prose line at
the scale, 22 pixels at scale one), `PageUp`, `PageDown` and `Space`
the pane less a line, `Home` and `End`, the wheel a line for each row
it turns; and, when the page is wider than the pane, `Left` and `Right`
four cells across it, as the wheel does for each column td-ui reports
it turning. The compositor also reports two-finger strokes as wheel
turns. Each axis moves immediately and eases the remaining device
pixels to a stop over 112 ms. The window asks for a frame every 16 ms
while moving and catches up by elapsed time after a late frame. Another
turn in the same direction adds to the remaining distance. Reversing
direction starts from the visible position. A press, key, resize or
loss of focus stops the glide. During selection drags the wheel moves
the full distance immediately to keep the selection under the pointer.

Unwrapped lines are laid whole, within td-layout's
bounds, and scrolled to. A
line that does not wrap (`pre`, `nowrap`) past td-layout's
`MAX_LINE_SCALARS` is cut there, the rest of it to its end not laid,
td-layout counting the cut lines and placing the first (`Layout::cuts`,
td-layout/DESIGN.md §4, "Long lines"), and the status row says so;
`pre-wrap` breaks there instead, so a text page is never cut.

**Inner scrolling.** The window keeps a private view of the layout
for scrolling boxes (`td-page/DESIGN.md`, `Laid::with_box_scrolling`).
The wheel starts at the pointer. Scrolling keys start at the focused
control or link, otherwise at the pointer. A control's own key actions
still come first. A movement the box cannot take passes to its nearest
outer scroll box, then the page. Wheel rows and columns pass separately.
The first step of each turn chooses its box. The remaining steps stay
there even if the pointer moves and stop at its edge. A new layout of
the same document continues the glide on the same node generation
and pseudo-element if it still has a scroll box.
Ctrl+Home and Ctrl+End go straight to the page. Moving an offset uses
the displayed layout and requires no script task. A scroll box's
clipped content adds no extra travel to the page.

Find, keyboard focus, selection extension and a fragment jump reveal
places from the innermost box out. A relayout or script publication
carries offsets by node generation and pseudo-element. An in-memory
history entry can keep nonzero offsets in the window budget for Back
or Forward. Session files store none of them. A refused inner view
keeps the uncut layout and the status row reports that inner scroll
bars did not fit.

**The top's place.** What the reader sees is kept as an anchor: the
place where the first line reaching below the pane's top begins, and
the CSS pixels from that line's top to the pane's. Prefer a line in
flow to a sticky header or footer displaced vertically. When only a
stuck line is visible, measure the offset from its normal position. A relayout, `F8` or
a resize shows that line at that offset again. Each history entry
keeps its anchor; a reload or a history step parses the page anew, so
the anchor is used only when its node is a text node holding its
offset on a scalar boundary, as the same bytes give the same tree, and
otherwise the page opens at its fragment or its top.

**The status row** keeps §8's order. Its place is `N of M lines`: the
line of the layout the last line shown whole is, of the layout's lines
at this width. Its notes are the cuts below, the sheets not applied,
those that did not come in time, the page shown without its styles
(`F9`) and
a paint cut short.

### Cuts

td-html and td-layout return no partial result, so a page is laid
whole or not at all: no page is shown as a prefix of itself. A
refusal, by a crate's limit or by the page's budget, steps
down, each rung on the render thread:

1. The page with its own sheets. A sheet past a per-sheet bound of
   td-css's is left out in the one compilation, as if never given
   (`from_sheets` lists it in `Refused`), and the status row says how
   many were.
2. On a set-wide refusal by td-css (its compile ceiling and its
   set-wide totals, such as `MAX_COMPILED_RULES`, even when one sheet
   alone exceeds them; td-web validates the environment it passes, so
   `InvalidContext` never arrives here), td-layout's cascade work
   ceiling or any other td-layout limit with the page's sheets, the
   page with the user-agent sheets alone and no `style` attributes;
   the status row says the page's styles were refused and names the
   limit.
3. On a refusal of the tree, or of rung 2, the page as text: what
   td-html's bounded extractor gives from the kept markup
   (td-html/DESIGN.md, "Bounded text extraction"), laid as a text page
   is; the status row says the page was too large to lay out and names
   the limit. It is a poor page and says so: no links, no structure,
   one space at each block's edge.
4. On a refusal of that, a notice painted from static text, as a
   picture's resource failure is (§5).

Markup past `MAX_MARKUP` is cut before it is parsed, and the status
row says how much was shown. A relayout refused once a page is
shown, at a new width, scale or face, keeps the old layout, painted at
its own width, and the status row says the page could not be laid out
again; one whose old layout was let go first has none to keep, and the
page steps down from its rung: from its own sheets to rung 2, from
rung 2 to rung 3, and from a text page, rung 3's among them, or
td-web's own to rung 4's notice.

A **text page** takes the same pipeline: its text, its controls but
the tab dropped, follows `<!doctype html><plaintext>`, which td-html's
tokenizer ends markup at, so the page is one text node laid `pre-wrap`
in monospace, td-layout's tab stops every eight columns in place of
td-web's expansion. Its bound stays `MAX_TEXT` (4 MiB), the prefix
included, so it fits td-html's 4 MiB input, and td-layout takes it
under a raised input limit (`Limits::input` at td-layout's `MAX_INPUT`,
4 MiB). td-web cuts it by the lines it lays at its least width, not
by its source lines: where it would lay past `MAX_TEXT_LINES`
(262,144) lines in the 128 px viewport `MIN_WRAP_EMS` sets, counted by
td-layout's own sizing and breaking with the faces it is measured with
(`text::fit`, td-layout/DESIGN.md §6, "Text pages"). td-web parses and
styles the text whole within `MAX_TEXT`, counts it, and if the count
passes, builds the page again from its text up to the cut, which falls
within the source line that passes, where its first laid line past the
count would start, or, when that line's first laid line passes, at the
end of the line before. The status row's note says how many of its
source lines are shown, and that the last is shown in part when it is.
The cut is an offset in the page's text node, and
td-web's text, its newlines made LF and its controls but the tab
dropped as td-html would have them, is that node's byte for byte; it
meets `text::fit`'s precondition, no control scalar a line could not
lay as one fragment. The count is of the lines laid and of each indent
a line drops before a word that moves: a wider pane keeps such an
indent beside its word and can need one more line for it, and with
those counted no wider viewport lays more (td-layout §6), so the page
cut at the least width fits at every width. A change of face or scale,
which can change advances, counts the text shown again and cuts it
further if it now passes (above, "Relayout"); a new width needs no
count. Why 262,144: a layout's lines are charged in capacity steps
(td-layout/DESIGN.md §6, "Text pages"), 68 MiB up to 262,144 laid
lines, 136 MiB to 524,288, and refused past that, and a text page's
line holds one fragment at most, its tabs coalescing with its text. So
two layouts of a cut page, the old beside the new, charge at most 136
MiB at every width, beside a tree and styled document of at most 17
MiB measured, within the page term, and a relayout never has to let the
old one go first; at 262,145 lines one layout would charge 136 MiB and
two would not fit. Measured in the least viewport with 0.5 and 0.6 em
monospace faces (td-layout §6), the count takes 44 to 83 ms for a full
4 MiB page at 11 or 14 columns, 33 for 200,000
`aa\tbb\tcc\tdd\tee` lines, 28 for 200,000 `a\tb\t…\tj` lines, 58
to 73 for a 4 MiB page of 46-byte lines and 57 to 72 for a licence
banner and a 4 MiB minified line, half to two thirds of laying what it
keeps. Rung 3's text takes the same bounds, its controls but the tab
dropped as a text page's are. td-web's own pages, an error and the
note for a type it does not show, are markup it writes with their text
escaped, laid on the thread that makes them, a fetch thread or the
window's, being a few lines; want of memory for one paints the static
notice.

### Painting

The window thread paints from the page and its layout. td-ui gives the
raster: opaque fills, prose glyphs in Sans, Serif and Mono at a style
and a size, fitted pictures (`Image`), a clip on every draw, and the
theme's map. td-web decides what is drawn: every fill first, in this
order, then every glyph, in each paint layer in turn (below,
"Stacking").

1. The canvas: the background of the root element where its computed
   `background-color` is not transparent or its `background-image` not
   `none`, else that of the HTML body element, the root's first `body`
   or `frameset` child (CSS 2.2 §14.2, Backgrounds 3 §2.11.2): its
   colour, else `PAPER`, over the whole pane, its gradients over that
   in its padding box (below, "Gradients"), and its background
   pictures over them (below, "Background pictures"), all before the
   first paint layer, so beneath the root's negative layers
   ("Stacking"). The box whose background it is (`Laid::canvas`)
   paints no colour, gradients or pictures of its own.
2. Each box in tree order: its outer shadows (below, "Shadows"), then
   its background colour over its border box,
   then each border side as a fill of its width, every style but `none`
   and `hidden` drawn solid; one with rounded corners as below,
   "Rounded corners"; then its gradients (below, "Gradients"); then
   its background pictures (below, "Background pictures"). The box
   whose background the canvas takes (step 1) draws only its shadows
   and borders: its colour, gradients and pictures are the canvas's,
   drawn in step 1, as Backgrounds 3 §2.11.2 has it. On a
   page with floats, inline-blocks or
   flex or grid containers, boxes are ordered by how many floats,
   inline-blocks and flex and grid items (`StyledDocument::is_float`,
   `is_inline_block`, and a box whose nearest ancestor with geometry
   `is_flex_container` or `is_grid_container`) each lies in, its own counted, then in tree
   order, so an in-flow block's background after a float, an
   inline-block or a flex item does not cover it, nor a float's
   in-flow block a float within it (CSS 2.2 appendix E, floats after
   in-flow blocks' backgrounds, and inline-blocks with the inline
   content after them; Flexbox 1 §5.4 and Grid 2 §9 paint a flex or
   grid item as an inline-block, in tree order here, not `order`'s or
   placement's); the count is
   worked out once down the tree order, from each box's nearest
   ancestor with geometry. Boxes that overlap paint by depth then tree
   order, not each float, inline-block or flex item whole in turn: two
   floats, or a nested flex item's (or an inline-block's or a float's)
   descendant and a later sibling item that overlaps it, so
   `<div style=display:flex><div style=display:flex><div
   style=background:red>` before a sibling item pulled over it by a
   negative margin paints its red after that sibling, where Flexbox 1
   §5.4 paints the first item whole before the second. An inline-block's box paints here, and its lines in
   step 3 with the page's.
3. Each line paints its decorated inline boxes in opening order
   with their backgrounds and straight borders (td-layout/DESIGN.md
   §4). Text uses the baseline of its fragment. Each inline
   background has its own rectangle, even without a border.
   Leave out the inline-block border rectangles already painted
   in step 2. Transparent parts of an inline-block can therefore
   show the underlying block instead of an inline background.
   Then the grounds of what is marked, by the
   glyphs' extents, find's matches on `INACTIVE_SELECTION` and the
   selection and the link under the pointer, else the focused link, on
   `SELECTED`; the underlines, overlines and line-throughs it takes
   from itself and its ancestors, as CSS propagates them, as fills
   across the fragment, a pixel thick at scale one. The fragment's
   inherited `text-underline-offset` sets the distance from its
   baseline, percentages relative to its font size and auto one
   stroke below. A replaced
   element's picture (an inline-block's placeholder, which is none,
   drawing nothing) once its layout has fitted it, an `Image` held
   back in the fills' order and charged its pixels as a fill is (it is
   not opaque, so it covers no fill, and a later fill covering it
   leaves it undrawn), framed in `SELECTED` when its link is marked;
   else a frame in `BORDER` (`SELECTED` when its link is marked)
   holding its `alt` text, clipped to it. An unfitted inline drawing
   or a missing picture at most one CSS pixel wide or high draws
   only its link's `SELECTED` frame if marked and nothing otherwise.
   With `text-overflow:ellipsis` and non-visible horizontal overflow,
   a text line wider than its block's content reserves a final U+2026
   in the block font where the first scalar and marker fit. The
   left-to-right painter omits scalars crossing the reserved edge and
   clips inline pictures there. The marker has no DOM range. Find,
   copy and layout still see the full text. This does not implement
   grapheme grouping, right-to-left elision, string markers or hiding
   separately painted inline-block descendants.
4. The glyphs: each fragment's in its colour, face and size, marked
   ones in the theme's pairs, `PAPER` on `SELECTED` and `INK` on
   `INACTIVE_SELECTION`, which no page colour moves, so a mark is as
   legible on a dark page as on paper; a `::before` or `::after`'s
   generated fragment in its pseudo-element's style, over the tint of
   its own inline box and with its decorations, marked only as its
   focused link, since it holds no place to select or find; at most
   `MAX_STACKED` at one pen
   in a line, across the fragments td-layout splits a run into;
   an `alt` text's, its first `MAX_ALT_SCALARS` scalars; and the list
   markers', their text in their item's colour, face and size at their
   baseline, those without a line with their item's box. Each scalar
   is drawn, white space (a preserved tab and a no-break space among
   it) as a space, which every face draws blank, so td-ui's seam reads
   a page's words apart (§8, "Driving"). They are drawn
   ordered by family, then size, then the order they came in, so a
   later box's background never covers an earlier box's glyphs.

A block-level pseudo-element's box (td-layout's `BoxGeometry::pseudo`)
is painted as its element's first or last child: a `::before`'s after
its element's own box and before its children's, an `::after`'s after
its element's last descendant's, and its element's `overflow` clips it
as it does them. A line a pseudo-element's own block-level box lays
(a block, an inline-block, a float, a table, a flex or grid item),
whether its element is a block or an inline, is drawn in that box's
clip and over its ground (td-page's `Laid::line_geometry` finds the
box's geometry by the box, not by the element it names), so the box's own
`overflow` and background apply to its text, and its element's
`overflow`, and every enclosing one, clip that text as they clip the
box.

**Stacking.** A page whose boxes are neither positioned nor
translucent is one paint layer, drawn as above. Otherwise its geometry
is painted in layers, each whole (its boxes in the order of step 2,
then its lines' content and markers, its glyphs drawn before the next
layer's fills), as CSS 2.2 appendix E stacks them: a box whose
`position` is not `static` makes a layer of its own content, and a
stacking context too where its `z-index` is an integer, where it is
fixed or sticky (Positioned Layout 3 §4.1), or where its `opacity` is
below 1; in a context its own box (background and borders) comes
first, then its negative `z-index` children (by `z-index`, then tree
order), then its own content, then its positioned descendants that
make no context, its `z-index: 0` and translucent children in tree
order, then its positive children by `z-index`, then tree order. So a
positioned box, a modal or a dropdown, paints over the in-flow content
around it, its text included. A button's `::before { z-index: -1 }`
paints over the button's ground and under its label where the button
makes a stacking context (positioned with an integer `z-index`, say);
in a button that makes none it is a negative child of the context the
button is in, under the button's ground. The root context's
background is the canvas's, under every layer: the root's background,
or a body background propagated to it, is painted there alone, so the
root's negative children lie over it, while a body background the
root's own keeps apart is the body's, painted as an in-flow block's
over them. Only the background is the canvas's: the root element's
borders are painted with its in-flow boxes, over its negative children
("Out"). td-page's
`stack` finds each geometry's layers once a layout is taken, its box's
and its content's, a context's children ordered with no recursion; a
line's layer is its block's content's, a marker's its item's, and each
kind is kept by layer, with spans of its own, so a paint visits each
layer's entries meeting the damage as it visits one layer's. A
positioned inline, which has no geometry, makes no layer: its text is
its block's. `z-index` on a flex or grid item that is not positioned is
not read. `opacity: 0` paints nothing of its box or of what it holds,
as CSS has it, a tooltip hidden so staying hidden; an `opacity` between
0 and 1 orders its box as a context and its colours are composed as a
group (below), over the ground its ancestors lay, not over what a lower
layer paints beneath it, as a higher layer's translucent colours and
shadows are ("Out").

**Sticky boxes.** A box with `position:sticky` moves when a specified
inset reaches the corresponding edge of its scrolling box or the
viewport. It stops at the edge of the containing block
(td-layout/DESIGN.md §5, "Positioning"). The window updates td-page's
private scrolling view before painting or testing hits. A header's
background, links and controls move together. Its original place is
kept in flow. Without the private view the box stays there.

**Fixed boxes.** td-layout lays a fixed box against the viewport at the
page's top (td-layout/DESIGN.md §5, "Positioning"); td-page draws its
layers, the fixed box's and those of what it holds (`Laid::layer_pinned`;
a fixed box always makes a stacking context, so they are its own, and a
positioned box within it that makes none pins its own layer alone), in
the frame of the page unscrolled (td-layout's `viewport::Frame::fixed`,
the device pixel the page's origin falls on with no scroll,
`Frame::pinned`), each culled against the damage in that frame: a
fixed header or a modal stays put as the pane scrolls. Pointing takes
the scroll too (`Frame::scroll`):
a point is met on a fixed box's lines, box and controls where they are
drawn (`text::place_at_scrolled`, `line_at_scrolled`, `line_point`,
and the scroll given `generated_at`, `Laid::layer_at`,
`Laid::pseudo_at` and `Laid::control_box_at`), so its links and fields
are under the point that shows them and it covers what is scrolled
under it. A fixed box's line is shown however the page is scrolled:
showing it, focusing what it holds or a URL fragment naming it scrolls
nothing (`View::show_line`, `View::focus_entry`, td-web's
`show_fragment`), and it neither anchors the
top nor starts a step from the screen (the lines shown are the
page's). The base layout counts the fixed box at its original place
in the page extent. A private scrolling view omits fixed boxes from
page travel. td-mail stacks a message's parts in one pane, no
part a viewport of its own: it paints a part's fixed boxes in its
scrolled frame and points at them through a view whose fixed boxes
scroll with the page (`View::fixed_scrolls`), so there a fixed box
scrolls with the message, painted and pointed at alike.

**Pointing.** A point over a box of a higher layer that paints a
ground there (its background colour, its gradients within its padding
box, or a border side the point is on, shown, within the clip it is
drawn in, and not of `pointer-events: none`)
points at that layer's lines and none it covers (`Laid::layer_at`), so
a link under a modal is not reached through it; a box that paints no
ground there covers nothing, nor does the canvas's background (its
box's colour and gradients included), nor a border off the band it
draws, nor a background picture, which may be translucent, lie in a
corner of its box or not have come. A block-level control or a `button`
under such a box takes no point either (`Laid::control_box_at`), but
for a box within it, as a badge positioned in a button. A box of
`opacity: 0` takes the point, as CSS has it, its lines pointed at
though not painted. `pointer-events: none`, which td-css computes and
inherits, passes the point through what it is set on (`Laid::inert`),
as a pure-CSS tooltip or Bootstrap's disabled `.nav-link` sets it: a
box's ground, a block-level control, and each piece of a line by its
own style. A line none of whose pieces takes the point is not pointed
at; a piece that takes none gives its link only where the link itself
takes the point (a `span` of `none` in a link is the link's), and an
inline control or picture of `none` is not drawn there for a pointer,
so a link of `pointer-events: auto` in a block of `none` is pointed at
and a disabled `.nav-link` is not. Its other values (`auto` and SVG's)
take the point. A point on a pseudo-element's box that no box over it
covers, and not inert (`Laid::pseudo_at`), points at its element's
link, or at none where its element is in no link, where it is on no
line's piece or the box lies in a layer above that line's: a card's
link stretched over it by an empty `::after { position: absolute;
inset: 0; z-index: 1 }` is under the point anywhere on the card, its
title and text too, and a picture under it is not the one a press
takes (td-web's `unlinked_image`). `Laid::bytes` counts the layers'
tables, 13 bytes a geometry and 8 a line and a marker beside their
spans.

`visibility: hidden` paints nothing of its box, and a hidden item's
marker, drawn in its item's style, is not painted. td-ui's fills are
opaque, so a colour with alpha is blended by td-web before it is drawn,
over the colour of the nearest ancestor with an opaque background, else
the canvas's, which the paint knows in tree order (a float's
translucent background so over its ancestor's, not over an in-flow
block it overlaps): a translucent tint shows as a tint, not as solid
colour; a glyph's ink is blended so over the ground it is drawn on, and
a colour whose alpha is zero draws nothing.

A box whose `opacity` is less than 1 is a group (CSS Color 4,
"Transparency"): what it and its descendants draw shows as if drawn
whole and then laid at its opacity over the ground outside it. Each
colour is so composed by the paint: over the opaque background laid
within its innermost group, if any, then that group at its opacity over
the background within the next group out, and so out to the ground
under them all; a glyph is blended over what so shows beneath it. Black
text on a red box at half shows grey on pink, as browsers draw it, not
darker pink. Groups nest however deep: each step of the composition is
affine in the premultiplied colour drawn, so a ground is that map, a
factor and two colours, kept in f64 and rounded once as a colour is
shown; an inline background is laid in it as a box's is. An inline
box's opacity fades its own text and backgrounds and its inline
descendants', each colour laid at the opacities multiplied, not as one
group. A picture and a form
control are drawn as they are, not faded, and a group paints in the
layer of the stacking context its opacity makes ("Stacking"). The page
reads opacity only when some box has it
(`Styled::translucent`); on such a page every box's colour is composed
through its ground, not only a translucent one's.

**Rounded corners.** A box whose corners have radii (td-css's
`border-*-radius`, each resolved against its border box's side and
scaled down together where two would overlap, Backgrounds 3 §5.5) has
its background filled within its rounded border edge and its border
between that and its rounded padding edge, whose radii are the outer
ones less the border's widths. td-ui draws no curve, so td-page covers
the pixels (`paint/rounded.rs`): a device row at a time, each pixel
an edge crosses filled with what shows over it mixed by the share each
covers, sampled at 16 heights a row and exactly across, over the
ground outside the box; a run of pixels wholly in one part is one
fill, and the rows between the corners, outer and inner, are one fill
each part. Where the sides' colours differ, a corner's pixels take
the side on their side of the line from the outer corner to the inner
one. A box with no background fills nothing within its padding edge.
A picture in a box with rounded corners (an `img`, inline or
block-level) is drawn whole, then what the box drew beneath its
corners is laid over them: a block-level one's own rounded border and
background where they reach, the ground past them, and an inline
one's ground, as an inline picture's box draws no border or
background; each pixel a curve crosses is mixed from that and the
picture's own pixel over it, so a round avatar shows round within its
ring. The picture's radii are the border box's less the edges between
it and the picture's box. Each row visited costs its spans in
`MAX_PAINT_WORK` (below, "Paint work"), and each pixel an edge crosses
a unit (two beneath a picture; at most 512 a row an edge, the rest of
a longer crossing filled as its first pixel past them: a circle's top
row crosses about the square root of twice its radius, a flat
ellipse's far more, so a wide pill can reach it), and only the rows
within the clip and the damage are visited, so a box's height costs
nothing past the pane. A rounded box with no background, picture or
border that shows is not painted. A box's corners so cost about their
curves' length in fills, and a few fills a row more; the rows between
them a few fills in all. An inline box's background and a box's
`overflow` clip are not rounded.

**Shadows.** A block-level box's outer shadows (td-css's
`box-shadow`) are painted just before its background
(`paint/shadow.rs`); an inline box and a picture in a line cast none.
Each is the box's border edge offset and grown by its spread, its
corners' radii grown with it as Backgrounds 3 grows them (a radius
smaller than the spread less, so a square corner stays square), even
a box of no area casting its spread. A point's share of a shadow's
colour is that shape blurred by a Gaussian of half the blur radius:
for a rectangle exactly, the product of each axis's difference of erf;
within three deviations of a rounded corner, each of 16 rows' extent
blurred across and the rows weighed by the Gaussian down; a hard
shadow's share the pixel's coverage, sampled in 16 rows of its shape
as a rounded box's edge is, so an elliptical corner's shadow is the
ellipse's. At a point every shadow's colour at its share is laid over
those below it, the last listed lowest, and the one colour composed
through the box's ground and opacity groups as any colour is; it is
drawn outside the box's border edge, rounded with it, and not where
it leaves the ground as it shows, and where the box's curve crosses a
pixel the box mixes its colour with the shadows' there, not the
ground's; a rounded box that draws nothing of its own leaves its
shadow's inner edge cut at the pixel centres the box covers. A point
past three deviations of a shape is none of it, and one three within
it the whole. The falloff is sampled every quarter deviation of the
narrowest blur, at most every 8 device pixels each way, and runs of
the same colour are one fill; rows past every shape's
corners and the box's are one band each part, the box's corner rows
each its own, as its edge moves, and a cell of rows stops at the box's
top or bottom. Each row and cell is charged its work ("Paint work"),
and only the rows within the clip and the damage are visited; a box
is visited for damage its shadows reach: its entry in the index by
height spans the reach of its shadows that show, each offset, spread
and three deviations of blur. A shadow is composed over its box's
ground, not over the boxes painted before it: where it falls on an
earlier neighbour within about two deviations, as a grid of cards'
soft shadows do, it covers that neighbour's edge with the shaded
ground rather than shading the neighbour. An inset shadow is not
drawn.

**Gradients.** A box's `background-image` gradients (td-css's linear
and radial, repeating or not) are painted after its background colour
and border, within its padding edge, rounded with it by the pixel
centres within it (`paint/gradient.rs`): the background positioning
area, so a border's area shows the border over the colour. A layer's
stops are placed along its line, or a radial gradient's ray, as CSS
Images 4's colour stop fixup places them (the ends at 0% and 100%
where unwritten, a stop or a hint no further back than any before it,
those unwritten spread evenly), its percentages and lengths against
the line's length (Images 3 §3.1.1, `to` a corner at right angles to
the other diagonal) or the ray's horizontal radius, each CSS px the
frame's scale of device pixels, as are a radial gradient's centre and
size. Its colours are
interpolated premultiplied, a hint bending the way between its stops
(Images 4's interpolation hints), and a repeating one's stops repeated
along the line; one whose stops repeat within two device pixels, or
over no length, is its mean colour, as a pixel would average it. At
each point the layers are laid one over another, the last listed
lowest, and the one colour composed through the box's ground and
opacity groups, over its background colour at that colour's alpha. The
colours between two stops are stepped in levels of at most 2 in any
channel, at most 128 a segment, and a run of pixels within a level of
every layer is one fill, its ends where each layer's `t` crosses its
level's (solved along the row, a radial one's either side of its
centre, its segment found by halves of the stops): gradients down the
box are a band a level, across it a band of its rows past the corners.
At an angle, or radial, rows between the corners are taken up to 16
at a time, as many as hold a box's fills near 4,096, so a hard stop
at an angle steps that many rows; the corners' rows are taken one at
a time, as the edge moves each. The rows are made in steps, each
corner row one, and each step may make its share of the fills the box
has left, and at least one: a run past its share is made as wide as
holds it, the colour at its middle, however its levels bunch. A box's
gradients so make at most 16,384 fills where they take no more steps
than that, which a step a row at most keeps on any pane shorter than
16,384 rows. Each step and each run is charged its work ("Paint
work"), and only the rows within the clip and the damage are visited;
a gradient whose area misses them, or a list of no gradient, is not
made at all. The layers' stops are held on the window thread's stack
while a box is painted, about 62 KiB for its sixteen layers of 64
stops at most, and one layer's at a time for its ground.

A box's gradients lay their colour at its middle on its ground, over
its background colour at that colour's alpha, so its text is blended
over that, as over a background colour; the middle is found on the
device pixels paint rounds the box to, and making the gradients for
the ground costs what making them to paint does, once while the box's
ground is held for the boxes within it. The root's or the body's give
the canvas that colour, past the box's own gradient, over its
background colour or `PAPER`, charged as a ground is. An inline box's
`background-image` is not painted, and a gradient reads none of
`background-size`, `-position`, `-repeat`, `-origin` and `-clip`: it
fills its padding box once. td-css drops a conic gradient, so a
fallback colour before it holds.

**Background pictures.** A box's `background-image` layers by URL
whose pictures have come ("Subresources", "Background pictures") are
laid with the layout, on the render thread, as Backgrounds 3
§2.3–§2.9 place them (td-page's `backdrop.rs`): each sized in its
positioning area (`background-origin`'s box) by `background-size`,
`auto` taking the picture's natural size, a side its ratio gives the
other, `cover` and `contain` its ratio over the area; `round` fits a
whole number across the area, scaling the other side alike where it
is `auto`; placed by `background-position`, a percentage of the area
less the tile; and repeated along an axis by `repeat` and `round`
from that place both ways, `space` placing as many whole tiles as fit
with the first and last at the area's edges (one alone placed as
`no-repeat`). The tile is whole device pixels at the window's scale,
at least one, so `round`'s tiles may fall short of the area by a
pixel's rounding. It is drawn from the picture itself where the tile
is a whole multiple of its size, else from a copy fitted to the tile
(td-ui's `Fitted::fit_exact`, past its bounds at `copy_factor`'s
multiple), charged to the pictures term and its steps to the layout's
`FIT_WORK` after the inline pictures', shared by every tile of that
picture and size in the layout and by a later layout that lays them
again; at most `MAX_COPIES` (1,024) copies and `MAX_TILES` (4,096)
layers a layout, those past either, or refused, drawing nothing. A
tile narrower or shorter than `UNIT` (64) device pixels that repeats
along that axis, by `repeat`, `round` or `space`, is laid side by side
into one copy at least that large (`fit_tiled`), `space`'s tiles each
at its place, rounded, the clear gaps between them in the copy; so a
pane of a one-pixel tile is some hundreds of draws, not millions. A
copy so laid that would pass td-ui's bounds, which only a tile itself
longer than `MAX_PICTURE_AXIS` on its other side makes, is not laid:
the tile is drawn one a unit from its copy at `copy_factor`'s
multiple. Each layer's picture is found once while its box's computed
value recurs, by a hash of its sheet and text, the URL text a layout
reads held to `MAX_URL_WORK` as gathering's is ("Subresources",
"Background pictures"). A form control that draws itself lays none,
nor a box laid but not shown (`visibility: hidden`) other than the
canvas's box.
The layers are drawn after the box's gradients, the last listed
first, each unit a picture drawn as an inline one is, held back in
the fills' order, within the layer's clip box (`background-clip`),
which stops at the padding edge on a side whose border is drawn, the
border being drawn before them and opaque; in a box with rounded
corners, what the box drew outside the clip box's curves is laid over
each layer's corners as over a picture's ("Rounded corners"), the
pixels a curve crosses mixed with the unit at the clip box's top left.
The canvas's box (above, step 1) draws its layers over the whole pane,
not in its own box: as Backgrounds 3 §2.11.2 has it, they are sized
and positioned in the root element's box, whichever box gave them and
whatever its area or visibility, and painted over the canvas
unclipped. Its colour and gradients are the canvas's too (step 1),
painted beneath those layers, and its own box draws only its shadows
and borders. Its gradients stay in its own padding box, as any box's
do ("Gradients"), and are not repeated over the canvas: a known gap
from Backgrounds 3 §2.11.2, which sizes and repeats the canvas's every
layer as its pictures are. A gradient listed above a picture is
painted beneath it: td-ui's fills are opaque, so a translucent
gradient cannot be laid over a picture, which shows undarkened. The
background colour is painted over the border box whatever
`background-clip` says, and `background-attachment: fixed` scrolls
with the page.

Every draw is clipped to the pane
and the damage; a box whose `overflow` is `hidden` or `clip` clips its
descendants to its padding box, but an absolutely positioned one, which
its containing block's clip holds, and what lies in it (CSS 2.2
§11.1.1; a fixed one none). Boxes with a range for `auto` or
`scroll` clip their content to the padding edge. The window draws
overlay thumbs above each box's in-flow children (above, “Inner
scrolling”). A paint visits
only the boxes, lines and markers meeting the damage, through an index
by height made with each layout and charged with it: each run of 64
entries keeps the span its ink covers, and of a run meeting the damage
each entry is looked at again, a line by its box widened by the
greatest reach of its run (below), and one that does not meet it is
passed by. td-web derives that index and the boxes' tree order from
td-layout's postorder geometry. A
line's glyphs are drawn up to one em of its largest size past its clip
(the pane, or the box that clips it), td-ui's `prose::overhang` at that
size. A line of several sizes puts each piece's glyphs
on its baseline with `Metrics::top_at`; td-ui's `draw` alone
top-aligns them. Ink so passes a line's box vertically: each glyph is
drawn down td-ui's line box at its size from that top, which a tight
or overlapping `line-height` makes taller than td-layout's, and its
ink passes that by `Metrics::reach_at` at the size, so the index by
height takes for each line, and each list marker, the span of its box
and its glyphs' ink so placed, a device pixel more each way for the
pen's rounding, and culls by it. A marker is drawn on its own
baseline, td-layout's absolute `MarkerFragment::baseline`.

A paint is bounded three times on the window thread. It takes at most
`MAX_PAINT` (262,144) fills, glyphs and visits, each box, line and
marker meeting the damage counting one, so that ones laid on one
another end it though they draw nothing; it charges at most `PANES`
(8) times the pane's area in pixels: a fill what it covers within its
clip, a glyph its em square within its clip, a space nothing, as it
inks nothing; and it takes at most
`MAX_PAINT_WORK` (1,048,576) steps of other work: each entry of the
index passed by, each fragment and replaced box looked at, each scalar
replayed or measured, a tabbed fragment's bytes, which td-layout scans
whole before replaying it, and each ancestor stepped through for a
ground. Paint also charges each non-ASCII fragment by byte for direction
classification, then three steps per byte for bidirectional replay or
24 with explicit embedding or isolate controls. Past any bound it
stops, walks no further box, line or marker, and the status row says
the page was painted in part.
`MAX_PAINT` is four times the glyphs a 3840x2160 pane of 8 px cells
shows, about 62,600, so a pane of text, its lines' visits and its
fills are painted whole. `MAX_PAINT_WORK` is four steps a draw:
td-layout lays a run of more than `MAX_FRAGMENT_SCALARS` (1,024)
scalars as several fragments (td-layout/DESIGN.md §3), so a line
passes by their x those wholly before its clip and replays at most
1,024 scalars to find it, however far it is scrolled; a pane of text
meets `MAX_PAINT` first, and what meets this bound is lines laid on one
another, each replaying to its clip, at about 20 ns a step, 20 ms. The
grounds a paint blends over, the nearest
opaque background under a box, a line's block or a marker's item, and
the inline backgrounds behind a fragment, are kept down the path from
the root to the last asked for, so a paint, asking in tree order (a
pass more for each depth of floats), steps through each ancestor about
once rather than once an item, and a box
walks to its ground only for a translucent colour or on a page with
opacity. The path holds a ground for each of td-layout's `MAX_DEPTH`
levels, about 18.1 KiB of the window thread's stack while it paints.

**Paint work.** A unit of `MAX_PAINT_WORK` stands for about 20 ns of
the window thread's arithmetic, and decoration is charged by what it
computes, before it computes it: a span of a rounded edge across a
row (its corners' square roots and divisions) a unit, a crossed
pixel's shares of its row's spans a unit, an erf a unit, and sorting
a list a unit an entry.
- A rounded box's row samples its outer and inner edges at 16
  heights, 33 units with the row's own, 65 for a picture's box and
  the box beneath it; each pixel its curve crosses a unit, two
  beneath a picture, and the shadows' shares there where it lies
  over them.
- A shadowed box's row costs 2 units, 3 a shadow (its band and two
  spans) and a unit each place the row parts at, sorted, whether or
  not it samples a cell. Each sampled cell pays for each shadow's
  share. A rectangle costs 4 for its four erf, a hard shadow 16 for
  its sampled rows. In a row of cells a hard shadow costs just one
  unit where its box misses the entire pixel. A blurred shadow can
  still contribute beyond its box.
  For each of the bottom four blurred corners, store
  the spans and vertical weights at the first cell of the row in
  fixed stack space, at 3 units per sample for a span and two erf.
  Each cell costs one unit plus one per four samples for accumulation
  and one per horizontal erf. Omit an end when all its arguments
  round erf to the same limit (absolute argument at least 7). When
  both ends round to the same limit as each other, one unit suffices
  to return zero. Other layers and individual points on the box edge
  still charge 80 units a rounded corner, its 16 samples each a span
  and four erf.
  Making a box's shadows costs 3 a shadow that shows, though none of
  its rows meets the clip.
- A box's gradients cost a unit a layer and a stop to make, whether
  to paint or for a ground or the canvas; each step of rows 2, its
  span across; and each run a unit a layer, two a radial one's
  square roots, twice where a run is made wide.
- A step of a ground's walk costs a unit, and making its gradients'
  colour what making them does. A ground's and the canvas's
  gradients are the one cost charged as it is made rather than
  before: a walk is cut after the value that passes the bound, so it
  passes by at most one box's gradients, and the canvas's are made
  once a paint.
- A background picture's unit costs a unit, whether or not it meets
  the clip, beside its draw, which takes a place of `MAX_PAINT` and
  is charged its pixels within its clip as a picture is; its units are
  only those meeting the clip and the damage along each axis it
  repeats on, and its rounded corners cost what a picture's do. Units
  at least `UNIT` along each axis a tile repeats on, whether by
  `repeat`, `round` or `space`, keep a pane of them within a few
  hundred draws; a tile longer than `MAX_PICTURE_AXIS` on its other
  side, drawn one a unit, is at most a draw a device pixel along one
  side of the pane.

A shape that draws nothing, a transparent shadow or a gradient out of
sight among them, is skipped before any of it. The work bound so
holds decoration to about 20 ms of arithmetic, besides the fills it
draws, which `MAX_PAINT` and the pixel bound hold. Laid on one another
at 1920x1200, 360 boxes 100,000 px tall, rounded to pills, a border
and a background each, are cut at the bound in 27 ms; 360 rounded 1 px
by half their height, each casting 32 shadows of a 100 px blur, in 11
ms; 60 pills of sixteen repeating radial gradients in 18 ms; and 60
pills of two gradients of 64 stops bunched within 1.5% of their line,
whose runs widen to 16,384 fills a box, in 47 ms, most of it the
fills: within the worst paint below.

Eight panes is room for what a page shows: a pane of text charges
about two (ems overlap at their advances), the canvas and each nested
background one, find's and the selection's grounds one; the corpus
charges 1.0 to 3.2. It holds a paint to td-ui's fill rate over eight
panes, tens of milliseconds even at 3840x2160, where without it 2,000
boxes laid over one another filled 2,000 panes, 7.4 s a paint. A fill
a later fill wholly covers is not drawn: the last 16 fills are held
back, the oldest drawn when a seventeenth comes, and each new fill
drops, and gives back the charge of, those it covers, so boxes stacked
at one place, borders included, cost one pane. A fill refused by the
bound drops nothing.

td-ui remakes a page of another size whenever more than `prose::PAGES`
family and size pairs interleave, at up to 47 µs a glyph at the largest
sizes, which ordering the glyphs avoids. Their order's scratch,
`MAX_UNORDERED` (65,536) entries of 72 bytes, 4.5 MiB, is taken from
the root at the first paint, grown by doubling as a paint fills it, to
`MAX_PAINT` entries, 18 MiB, and kept for every later paint; where it
is refused or not grown, the glyphs past it are drawn unordered, as
they come, the fills held back drawn before each, and a paint draws at
most `MAX_UNORDERED` so and is cut past them. Pixels do not bound that:
a glyph whose em square misses its clip, its pen within an em of it,
charges none, and td-ui makes a glyph's page before it clips the
glyph, so each of those could remake a page, about 65,500 × 47 µs, 3.1
s, at worst. That is a pinned face's glyph: what a page's own fonts'
glyphs cost to cover and blend is held to td-ui's `PAGE_FONT_WORK` a
paint, about 70 ms (td-ui/DESIGN.md, "Page faces").

On the cell (above, "Relayout") a paint of a whole 1920x1200 pane of a
corpus page takes 66 to 157 µs and at most 1,651 draws, measured
before each space was drawn as a glyph, which adds a draw a space and
no pixel charge. Over the pinned
faces, the whole window (its rows included) is drawn into its buffer,
the pinned faces rasterised by td-ui's `Raster`, at 1920x1200 in 2.1 to
5.7 ms once its glyphs are in the atlas and 2.8 to 9.2 ms at the first
paint, for every corpus page and shape but many families and sizes on
one page, 27.4 ms (38.1 ms first), whose sizes overrun td-ui's atlas
pages so that glyphs are covered again every frame; at 3840x2160 8.0
to 16.4 ms (8.6 to 25.7 ms first) and many families and sizes 35.4 ms
(56.8 ms first). The hostile shapes the bounds meet take at most, first
paint, at 1920x1200 and at 3840x2160 (scale 2), medians of three on a
host under a load average of 15 (2026-11-16): 2,000 boxes laid over
one another, each a pane, 4.3 and 30.0 ms (150,000 of them, cut at
`MAX_PAINT`, 11.2 and 35.4 ms); boxes each a row lower than the last,
or their top borders, cut by pixels, 12.0 and 58.6 ms; 500,000 lines
of one glyph at `line-height: 0`, cut at `MAX_PAINT` by their visits
and glyphs, 39.4 and 87.0 ms (35.8 and 69.6 ms once in the atlas);
255,000 empty boxes in 100 nested boxes, 12.2 and 36.8 ms, or 150,000
empty list items there, cut by their visits, 22.0 and 52.4 ms, where
walking each one's ancestors for its ground took 93 and 113 ms; glyphs
of 200 px on lines 4 px apart, cut by pixels at 1920x1200, 13.4 and
37.2 ms; 20,000 fragments in 200 nested spans, 15.8 and 44.3 ms, where
walking each one's spans took 76 and 102 ms; and 2,000 lines of 1,024 scalars laid
on one another, scrolled to their ends, cut at `MAX_PAINT_WORK`, 30.8
and 50.0 ms. A fragment is replayed only to its clip's right edge
(td-layout's `replay_until`) and from the first fragment meeting its
clip, so 30 lines of 60,000 scalars at 6 px take 6.2 and 28.9 ms
unscrolled and 6.4 and 28.0 ms scrolled to their right ends, tabbed
7.0 and 30.8 ms and 7.9 and 29.9 ms, none cut, where with each line one
fragment the scrolled and tabbed ones were cut at the bound; 60 lines
of 20,000 scalars scrolled to their ends 7.6 and 35.6 ms; and a
`pre` of 464-column lines at 3840x2160 and scale one, 95 lines in the
pane, 41.6 ms, and scrolled 64 lines down 45.2 ms, whole, where
before the lines of a run above the pane spent `MAX_PAINT` first. The
worst paint is so about 90 ms at 3840x2160 and 40 ms at 1920x1200,
and a page's own fonts may add `PAGE_FONT_WORK`'s to it.
Nothing animates: a paint is a function of the page, its layout, the
view and the damage, and no timer asks for one.

**Form controls.** An `input` (a hidden one has no box), a `select`
and a `textarea` are replaced boxes (td-layout/DESIGN.md), sized and
painted by td-page's `controls` in the state their markup gives them,
since a field's value must not lay the page out again as it is typed
(a page is laid whole, in up to hundreds of milliseconds). An input's
`type` is matched in any case and never trimmed, so ` hidden ` is no
type and a text field, as an unknown type is. Each is laid at an
intrinsic size from its attributes and its own font, its 1 px frame
and padding within it: a field `size` characters (HTML's non-negative
integer, a `+` taken; 20 if none or zero; at most 1,000) of the font's
`0` wide and a line high, with 2 px and 1 px of padding; a text area
`cols` by `rows` (20 by 2) the same way; a check box or radio button
13 px square; a button `input` its label wide, with 6 px and 1 px; a
file input its `Choose file` label, a 1 px rule with a button's
padding either side and 20 of the font's `0`s wide, with a button's
padding; a
select its widest option's label and 16 px for its arrow. A page's CSS
`width` and `height` size one as they size a picture; its `width` and
`height` attributes do not, but an image button's. A select's options
are its own and its groups', at most 1,024 of its children and theirs
looked at, options or not; it shows the last marked `selected`, else
the first not disabled, itself or by its group, else none. An option's
label is its `label` attribute as written when not empty, else its
text children, comments passed by and at most 64 looked at, their
ASCII white space stripped and collapsed to single spaces (HTML
§4.10.10). A label is measured and drawn to at most 256 scalars,
control characters passed by; a text field's value as its editor holds
it (below).

A replaced control with inherited `color-scheme` of normal or both
light and dark uses td's current palette even on a page with its own
colours. A single light or dark scheme substitutes fixed neutral
colours for its ground, frame, text and placeholder. An HTML `button`
uses ordinary CSS. In the default palette a field is on `PAPER` framed in
`BORDER`, its text in `INK`, a placeholder in `LINE_NUMBER`; a submit,
reset or plain button `input` on `CHROME`, its label centred (its
`value`, else `Submit` or `Reset`; an image button its `alt`); a file
input on `CHROME`, `Choose file` from its left, a rule in `BORDER`,
then the one file chosen's name, `N files` for more, else `No file
chosen` in `LINE_NUMBER`; a password's value as one
bullet a scalar, a
line break no scalar of it; a check box or radio button filled within
3 px when `checked`; a select its chosen option's label, kept clear of
its arrow's 16 px, and the arrow within its frame; a text area its
text (the person's once typed), else its placeholder, a line a row from
its first in sight (below), as many as its
box shows. A one-line control's line is centred down its content box.
Its text is drawn within its padding and charged as glyphs are, a
button's label measured first charged too. A `button` element is
td-page's sheet's inline-block, framed in `BORDER` on `CHROME`, its
label in `INK`, its content laid as its label. A block-level control,
as an inline one, is painted over its border box: the page's CSS does
not restyle a control, its border, padding and background are
td-page's. A field's, a select's and a button input's text stands on
its line's baseline with the text about it: td-page gives td-layout
each one's own baseline, its border and padding and its font's ascent
below its top, half of any height it is laid past its own lower, as
paint centres its line (td-layout/DESIGN.md §5, "Block flow and
replaced elements"). A check box's and a text area's bottom sits on
the baseline, as a picture's does.

A control laid takes focus as a link does: `Tab` steps through the
page's links and controls together in tree order (td-page's
`Laid::focusables`, which a view taking controls walks; td-mail's
walks its links alone, and a page with no control keeps no ring but
its links), and a click on one focuses it. A block-level control lies
on no line: it is pointed at by its border box within the clip paint
draws it in, the last painted where two overlap, and `Tab` scrolls that box
into the pane, down and across, its top and left first where it is
taller or wider; with none
focused `Tab` starts from the line at or below its top. A `button`
element, which td-page's sheet lays as an inline-block, is in the
ring as a control is (`controls::ringed`): pointed at and shown by
its border box as a block-level control is, a point on its label or
its padding its own before a link it is in, and framed over that box
when focused; one the page's CSS makes inline (`all: unset`, say) is
laid as an inline-block, as browsers lay a button, so it keeps a box
and its place in the ring. A control
taking no input is not in the ring: a disabled one (its own
`disabled`, or a disabled `fieldset`'s outside that fieldset's first
`legend`, which the tree marks in its one walk), drawn in the
placeholder's grey, and one laid but not shown
(`visibility: hidden` or `collapse`). A focused control is framed in
the selection's colour, twice as thick; a control is never held as
hovered, so a focused link keeps its mark under the pointer. It takes
its own keys before the page's: `Space` toggles a check box and
checks a radio button, clearing the others of its group (the same
non-empty `name` and the same form, its owner as below says),
laid, shown, disabled or not; `Up` and `Down` step a select's option,
passing disabled ones, itself or by its group, and stopping at its
ends. A click acts as `Space` does, and steps a select on, round from
its last option to its first; it never follows a link the control is
in. A control's `href` is no link's: neither shown nor followed.
Clicking a label focuses its
usable control. It checks a radio, toggles a checkbox or activates a
button or file chooser, leaving a select's current option alone.
An explicit `for` takes the first matching ID in the same tree scope,
otherwise the first labelable descendant supplies the control.
An interactive child or image takes its own click, consistent with
image hover and middle-click. The label adds no tab stop.
On a scripted page, dispatch the label hit first. If uncanceled, give
the associated control a separate cancelable click. Recheck the original
hit, label association and control in the focus ring before forwarding
and again before native activation. A tree change cancels forwarding.
Neither stage redirects input intended for the new focus to a field
that held focus before the click.

`Space`, `Enter` or a click on a file input asks td-portal's trusted
file chooser for its files (`pick.rs`; applications/portals.md, "Caller
authentication"), on a thread of its own, one choice at a time, the
status row saying so meanwhile: td-web connects to the session bus,
negotiating descriptor passing, and calls `OpenFile` modal, titled
`td-web: a file for HOST` (`files` for a `multiple` one), HOST the
page's host when made of host characters, cut to `TITLE_SITE` (48)
cells (§8, "Addresses cut to fit"), else `a page`, with its
`multiple` and td's `td.descriptors`, and no filter. The input's
`accept` is not asked: td-portal filters by no kind but all files, and
a filter's label is words the trusted dialog shows, which no page
writes; so the dialog shows no words a page chose but its host. The
portal answers with one `td.portal.Chosen.File` signal a file, each
carrying that file's read-only descriptor, which td-web takes through
td-ui's safe receipt, each receive within its frame so a descriptor is
the frame's that carried it, then the Request's `Response`. Each file is
kept as that descriptor (`files.rs`) and read when a form sends it, a
step at a time, so neither a file nor a form has a size bound here. A
choice holds at most 32 files, td-portal's `MAX_SELECTIONS`, half of the
descriptors the session bus queues for one connection
(applications/bus.md); td-web keeps at most 512 open in all its tabs
(`MAX_OPEN`), half of what the process may open, and says so past them.
A file's name is its last path element, control characters
dropped, at most 255 bytes, and its type known by its extension (a
short table of common ones), else `application/octet-stream`. A file
out of order, from another sender, not a regular one, a count unlike the
files taken, a refusal or a failure leaves the input as it was and
says why; a cancel leaves it as it was. Chosen, the files replace what
the input held; they are held with the page's other changes, dropped
with the page, its form's reset or a relayout's step down to another
tree, their names zeroed as they drop, and never logged. A page let go
while its choice is out tells the chooser, which closes the Request
and its dialog, and `Escape` on the page lets a choice out go so, a
portal that never answers holding nothing. A choice let go whose
thread still waits, on a stalled bus's connect, opening or Hello
(each of which looks whether its page went), is counted until it ends,
and no other choice starts meanwhile, a press saying so: the chooser
threads stay one. The input shows the one file's name, `N files` for
more, else `No file chosen`.

What the person changed is held for the page shown, in its budget,
and dropped with it or when a relayout steps down to another tree, a
form's own when it is reset (`forms.rs`); td-page paints each control
as it holds it
(`controls::State`), else as its markup gives it. A radio checked is
one change for its whole group, the others read as cleared through
it, so a change is one write: refused for memory or past 4,096
changes, it says so in the status row and changes nothing. The status
row shows the hovered link's address, else the focused link's, cut to
fit (§8, "Addresses cut to fit"); a control has none. `Enter` on a
check box, radio button or select does
nothing.

A control's form, its owner (HTML §4.10.17.3, `controls::form_owner`),
is the one its `form` attribute names, wherever the control lies: the
first element in tree order with that ID when it is a `form`, else
none, so `form=""`, an ID no element has, or a first one that is no
form puts it in no form. A control with no `form` attribute is its
nearest `form` ancestor's. The tree finds each named control's form
in its one walk and, only on a page with one, one walk more, the
attributes sorted (`Tree::named`). A form's controls
(`controls::owned`) are those it holds that name no form, a nested
form's passed by, and those anywhere that name it, in tree order:
they are its entries, its default button, the fields that block its
implicit submission and what its reset restores, and a radio's group
is its form's within one tree. Radios in distinct shadow roots or
the light tree cannot clear each other. The focus ring keeps the page's tree order, a form's
controls where they lie in it.

A focused text field is edited in place, as browsers do: td-ui's
`EntryModel`, the address row's editor, holds its text, caret and
selection. The editor follows the focus: before and after each input
and at each poll's end the window gives the focused field one, while
the page has
the window's keys, and lets it go, its caret with it, once the focus
leaves the field by `Tab`, `Escape`, a click or a selection elsewhere,
the address, find or encoding row taking the keys, or a relayout hiding the
field. It takes its keys before the window's, so `/`, `Space` and the
letters are its text; `Ctrl+A`, the arrows with `Ctrl` and `Shift`,
`Home`, `End`, `Backspace`, `Delete`, `Ctrl+C`, `Ctrl+X` and `Ctrl+V`
act on it; the page's own moves are a single line's (`Ctrl+Home` and
`Ctrl+End` its ends, `Shift+Up` and `Shift+Down` selecting to them);
`Tab`, `Escape`, `Up`, `Down` and the window's keys pass to the page,
and `Enter` submits its form (below). Its text is the person's once typed,
else its markup's `value` with what one line and HTML's value
sanitization drop (control characters, line and paragraph
separators), at most 4 KiB. A read-only field moves and selects but
takes no text (`readonly` is no range's or colour's); `maxlength`, read by
HTML's rules for non-negative
integers, counted in UTF-16 code units and only on the text-like types
(HTML §4.10.5, §4.10.18.4.4), stops typing (a selection counted as
replaced) and cuts a paste; a paste replaces the selection, whatever it
brings.

Each change, and only a change, is written into `forms.rs` in the
page's budget, so typing never lays the page out again; each field's
text lies in one buffer of 4 KiB made at its first change, which a
rewrite zeroes past the new text and a drop wholly, best effort as
td-ui's editor is, so typing leaves no copy behind. td-page draws the
field's text in the page's own font, scrolled so the caret stands at
its right edge once past it, in runs of paint's glyph bound until
past the field's right edge, the selected ones as the page's
selection's on its band, and the caret a CSS px of the control's ink;
each walk of the text is paint's work. A click puts the caret at the
column nearest it through the scroll the field was painted with
(`controls::field_hit`): its caret's while it was being edited, else
none. A change refused for room puts the editor back to what the
forms hold and says so.

A focused text area is edited as a field is, its editor td-ui's
`EntryModel::lines`, whose text keeps line breaks and whose `Home`
and `End` are its caret's line's. `Enter` is a line break, never a
submission; `Up` and `Down` move a line, keeping the caret's column
or the shorter line's end, to the text's ends from its first and last
lines, `Shift` selecting; `Ctrl+Home` and `Ctrl+End` go to its ends.
A paste keeps every line, a CR LF one break and a lone CR none
(`area_scalars`:
a field's scalars on each line, `\n` between, at most `MAX_AREA`,
64 KiB, of the first 256 Ki scalars; a tab is none, as in a field).
Its buffer in `forms.rs` is `MAX_AREA` made at its first change; the
editor is filled and a paste typed in chunks of 256 bytes, so 64 KiB
costs a walk of the text a chunk. `readonly` and `maxlength` hold
whatever `type` its markup gives it, which a text area does not have.
Its lines wrap at its box's width (`wrap=soft`, the default, and
`hard`; `wrap=off` does not wrap): a row ends after the last space
that fits, else before the scalar that does not (a word longer than
the box broken), a row holding one scalar at least and spaces hanging
past the edge rather than starting a row (`controls::AreaRows`, in
the page's font; a word carried to the next row is measured again
there, so a scalar at most twice). Only a space (U+0020) is a place to
break, not a hyphen or another space. A wrapped area's `Up`,
`Down`, `Home` and `End` move by the rows it shows, as browsers' do:
a row up or down at the caret's place across, the text's ends past
its first and last rows, and its row's start or end, a wrapped row's
end before its last scalar since the next row's start is that column
(`controls::area_step`, over the box laid for it,
`Laid::control_extent`); unwrapped, they are the editor's line
motions. Unedited, it is painted from its markup's first row, as many
as its box shows, each line bounded as the whole text is while edited,
the rows above the clip passed by, each row's walk charged to paint's
work. Edited, it is painted from the rows of the lines its editor
holds (`controls::area_lines`, bounded across them as `area_scalars`
is), from the row that puts the caret's on its last whole row once
below it, unwrapped rows scrolled across as the caret's line is as a
field's; each row's text, selection band and caret drawn as a field's
(`controls::Shown`), and a click finds the row under it, one drawn in
part included and the last drawn for one below them, and the column
through that scroll (`controls::area_hit`), past a wrapped row's end
before its last scalar. It is sent as the person left it, else as its
markup's text, `hard` sending no breaks of its own yet; it is not
scrolled by the wheel yet.

A password shows bullets, and its editor stays masked whatever is
shown, so it never copies or cuts and says so; `Ctrl+Shift+H` shows
its characters, on the page alone, until the focus leaves it, when it
is masked again. A paste's first line goes in at the caret, over the
selection; `Ctrl+V` asks the clipboard, whose answer comes as a paste.

A button pressed, clicked or given `Space` or `Enter` while focused
(an enabled one, inside a form), does as its type says
(`controls::press`): a submit button, an `input` of type `submit` or
`image` or a `button` element whose type is `submit`, none or
unknown, submits its form by itself; a reset button resets its form,
sending nothing: each change the person made to a control the form
owns let go (`Forms::reset`, a typed text's buffer zeroed as it
goes), so each is as its markup gives it again, and a field focused
after takes its markup's text; a plain one (`type=button`) does
nothing. A key a button takes is not the page's, so
`Space` on one never scrolls. A form is submitted by a submit button
so pressed, or by `Enter` in
one of its text fields, as HTML's implicit submission does: by the
form's default button, its first submit button (which, disabled,
submits nothing), else by the form itself when it holds at most one
field that blocks implicit submission. Its entries are HTML's entry
list (td-page's `controls::form_entries`): the submittable controls it
owns in
tree order, each as the person left it (`forms.rs`) else as its markup
gives it, a disabled or nameless one, an unchecked box or radio and a
button not the submitter passed by; a file input is an entry of each
file chosen, else one of no file. The
method, action and encoding are the
submitter's `formmethod`, `formaction` and `formenctype` before the
form's `method`, `action` and `enctype`; an empty or absent action is
the page's URL (a blank one
is a reference, resolved against the base), another
resolved against the base, one not `http` or `https` refused. A GET
goes to the action's URL with its query the entries urlencoded in
UTF-8 (td-url's `form_urlencoded`, WHATWG URL §5.2), whatever its
encoding, and the action's
fragment kept, as a link the page followed (its cookies so, §6),
refused past the browser's 64 KiB (§4) including that fragment.
Searches and GET forms count the complete encoded address while
writing to a bounded, growing buffer. A POST goes to the action's URL with the same
entries as its body in the form's encoding (`submit.rs`), matched in
any case, another or none urlencoded: `application/x-www-form-urlencoded`
in UTF-8; `multipart/form-data` as HTML's "multipart/form-data
encoding algorithm" writes RFC 7578's parts, each a
`Content-Disposition` naming its entry, a name's LF, CR and `"`
written `%0A`, `%0D` and `%22` and nothing else escaped, a file's part
its file name so escaped, its `Content-Type` (a type and subtype of
HTTP token characters and nothing more, else
`application/octet-stream`) and its bytes, a file input's no file a
part of an empty file name typed `application/octet-stream` and no
bytes, the parts delimited by a
boundary of
`td-web-form-` and 16 hex digits of a hash (FNV-1a) of a random number and
a salt, the next salt tried while the fields hold the boundary
anywhere but its delimiters, eight in all, then the form refused; a
file's bytes are not searched, since no page can foretell the number; or
`text/plain` (HTML's "submit as entity body" names no charset), a
line `name=value` an entry, nothing escaped. A file sends its name,
its line breaks CR LF, and a file input of no file an empty value, in
a GET, an urlencoded and a plain body, as HTML's name-value pairs make
it.

Only a native form submission can use the person's choices. Drop a
selection when the input disappears or changes form owner. If any
enabled entry would send a chosen file's name or bytes, the window
asks for confirmation after checking the destination. It shows the
full origin, warns about plain HTTP and never prints a file name in
the prompt. If the origin does not fit, widen the window and submit
again. The next fresh Enter sends that prepared submission while the
page has focus and the full prompt is visible. Any other key cancels
it. A repeat cannot confirm. The same cancellation rules as for a
password apply. An empty file still sends a name. An input without
a selection needs no confirmation. Neither a script's FormData nor
requestSubmit can use a selection. A 307 or 308 cannot forward a
confirmed POST to another origin.

The body goes with its encoding's type as the fetch service's
`content-type` header (no `content-length`, which the
service sets). Its fields make at most `MAX_FORM_BODY` (1 MiB): they are
held in memory and in the history, and the refusal says so. They are
written into room of
it made once, which is zeroed once the body is copied out at its
length. A multipart body's files go out between them, read from their
descriptors 64 KiB at a time as a `bulk` request (applications/updates.md),
each step with seven minutes to pass, while the status row says how much
of how much is sent and `Escape` stops it. A file whose length or
modification time is no longer that of the choice is not sent whole: the
request is broken off, so the site gets no complete form, and the page
says to choose it again. Its first hop is asked as
a link the page followed is and its cookies so (§6), its redirects as
"Network" says. Its answer's history entry keeps the body and its type, in
the window's
budget, moved to it as the page is left, and zeroes it when the last
entry holding it goes. A body carrying chosen file names or bytes is
zeroed and released when the answer is shown. A reload of that
answer sends nothing and says the files are not kept and are to be
chosen again on the form's page; a history step to it is made, sends
nothing, and shows td-web's own page saying so in the answer's place,
its entry still the answer's, so history past it stays reachable both
ways. Otherwise a reload of that answer, or
a history step to it, sends the form again only once the person says
so, its own prompt waiting on `Enter` as the password prompt does (any
other key or act of the person's not sending it). Its answer is saved
only as it arrived, a kept reply: never fetched again to save. A
`dialog` form goes nowhere. A form that carries a password with a
value to a host not this machine's (`localhost` itself, a loopback
IPv4 address written as one, or `::1`; not a name under `localhost`,
which the network's resolver may answer, nor a name whose first label
is `127`) over plain `http` waits: the status row says the password
would go unencrypted, and the next key is the prompt's only while
that prompt is what the person sees (the row still says it, the page
has the keys; a navigation begun lets it go): `Enter` sends it, any other key does
not; any other input but the pointer's moving (a paste, a press, the
wheel) lets it go unsent, and a key once the prompt is gone is the
window's. On a scripted page reached over `https`, every submission
to plain `http` waits so, including one to this machine. The wait is
judged as a submission is sent, a script's included, by the form's
controls and target then. No script reads a password field, on any page
(above; td-js/DESIGN.md, "Pages and frames"), so none carries away what
this wait guards.
Line breaks in every entry's name and value are CR LF,
as HTML's "create an entry" makes them; an option disabled by its
group is never sent; a `multiple` select sends the person's choice
where they made one, and the markup's selected options else.

Before a form is sent its constraints are checked (HTML §4.10.20,
td-page's `validity::first_invalid`), unless the form has
`novalidate` or its submitter `formnovalidate`: a form one of whose
controls does not satisfy them is not sent, its first such control in
tree order is focused and shown (a field given its editor), and the
status row says why, as a browser's tooltip does (`the form is not
sent: fill out this field`). Only a candidate is checked: a control
the form owns that is neither disabled, in a `datalist`, read-only
(but a check box or radio button), a hidden input nor a button; and,
as the person left it, else as its markup gives it:

- `required`: a field or text area empty (an email's or URL's ASCII
  white space stripped first), a check box not checked, a select whose
  chosen option is none or its placeholder (its first option, the
  select's own child, with an empty value), or a `multiple` one or a
  list box (`size` past 1) with none chosen; a radio group (the form's
  radios of one non-empty name, a radio with none alone) of which one
  is required and none checked, a disabled one counting, its first
  candidate the one focused;
- `minlength` and `maxlength`, on a text field's types and a text
  area, in UTF-16 code units, on a text the person typed alone (a
  markup's value past them is not theirs to mend);
- a number field: a typed text that is no valid floating-point number
  (`enter a number`), else as empty; its `min` and `max`, read by
  HTML's rules for floating-point values and said as written; and its
  `step` (`any` none, one not positive 1), from its `min`, else its
  markup's `value`, else 0, within a rounding of 10⁻⁹ steps;
- an email field: a valid email address, or with `multiple` a comma
  list of them; a URL field, read leniently: a scheme and a `:`, and a
  host after any slashes for `http`, `https`, `ws`, `wss` and `ftp`.

Not checked, a form they would refuse going and its server answering:
a `pattern`, which is a JavaScript regular expression, to be checked
through td-ecma-regex once it lands (td-js/DESIGN.md, "Regular
expressions"); a date or time input's
syntax, `min`, `max` and `step`; and
a required file input, td-web choosing no file. A radio group's
members are kept, sorted by name, in the page's budget for the check;
refused that, the form is not sent and the status row says so. A
check leaves no copy of what the person typed: a password's text,
and any other field's but an email's, a URL's and a number's, is read
where it lies; those three are read through a copy on the stack,
zeroed as the check ends.

### Out, and the security posture

Not shown, each a later amendment: script beyond "Page scripts"
(§1; td-js/DESIGN.md); forms beyond
focusing, checking, choosing, typing and submission (§10,
"Form controls": a `pattern` checked, and a date or time input
checked); of positioning
(td-layout/DESIGN.md §5, "Positioning"), a fixed
box staying put in a message td-mail shows (td-mail gives td-page no
unscrolled origin of its own, "Fixed boxes"), a positioned inline's own
containing block (its block's is taken) and layer, `z-index` on a
flex or grid item that is not positioned, a point on a box with a
ground positioned within a link (a thumbnail's `inset: 0` overlay)
reaching the link (the box covers the link's lines and is no link
itself, so the point reaches none), the root element's borders
under its negative children (they are painted over them, its
background alone being the canvas's), and a group of `opacity`, a translucent
colour and a shadow of a higher layer composed over what a lower layer
paints beneath them rather than over their ancestors' ground
("Stacking"): td-ui's fills are opaque, so each is laid over that
ground and hides what lies under it (a fixed or sticky header's
`box-shadow` blanks a band of the content below it, a visible
`position: fixed; inset: 0` translucent backdrop the page) until
td-ui composes a fill over what is drawn; content a page hides with
`opacity: 0` for its script to fade in stays hidden with script off.
Honouring `opacity: 0` keeps tooltips and menus hidden at
that cost; flex layout's reversed lines and columns
(`wrap-reverse` laid as `wrap`, `column-reverse` as `column`), a
column's wrapping and shrinking, `order` in a row wrapping onto
lines or a column
and `last baseline` (td-layout/DESIGN.md §5, "Flex"); grid's `dense`
packing (laid sparse), baseline self-alignment (laid at the start), a
grid's last baseline, `order`, subgrid and masonry (td-layout/DESIGN.md
§5, "Grid", "Departures"); floats and inline-blocks, inline tables,
inline flex and inline grid containers among them, are
td-layout's
(td-layout/DESIGN.md §5, "Floats", "Inline-blocks"), their boxes
painted after the in-flow boxes around them ("Painting") but their
lines with the page's, not each painted whole as CSS 2.2 appendix E
does. Other limits include table layout beyond
td-layout's automatic one; of generated content
(td-layout/DESIGN.md, "Generated content"), counters and images in
`content`; the `quotes` property, which td does not compute, so every
`open-quote` and `close-quote` shows the English marks and a page's
`q { quotes: none }` is not honoured; `::marker`, `::first-line` and
`::first-letter`; inline corner radii and shadows; when a block
leaves an empty slice, continuation of a pseudo-element's inline
margins, borders and padding, as any inline box's; presentational
attributes; a page's fonts beyond "Web fonts" (CFF2, shaping,
synthesis); an inline box's background picture and
`background-attachment: fixed` (below, "Background pictures"), and
leaving out the pictures of a box of `opacity: 0`, which paints
nothing but whose pictures are still named, fetched and laid, counted
against the background URL allowance and `MAX_TILES`; and transforms, which
td-css does not compute; SVG and MathML, outside td-dom's projection;
frames, `object`, `embed`, `video` and `audio`; and `:visited`, which
td-css never matches.

**Time.** td-css bounds each element's matching (`MAX_MATCH_STEPS`)
and its `var()` substitution (`MAX_SUBSTITUTION_COMPONENTS` and
`_BYTES`), not a page's, and substitution costs no match steps. Review
measured 1.3 to 6 ms an element against 2,000 to 10,000 universal
`:not()` rules, 22 s for 5,000 paragraphs, and 1.7 to 3.1 ms an
element where every element takes a `var()` of 30,000 to 40,000
tokens, 33.7 s for 20,000 paragraphs: minutes at 2 MiB or at
`MAX_NODES`, again at every resize. td-layout's page-wide cascade work
ceiling (`MAX_CASCADE_WORK`) sums both, with the declarations, custom
names, inherited custom entries copied and attribute scans each element
costs, as td-css's `ComputeStats` reports them; the costliest page it
accepts cascades in about 3.5 s on the development host, and its
costliest element, which bounds how late a cancel flag is seen, takes
17 to 21 ms (td-layout/DESIGN.md §3 and §6). With its layout work ceiling
(`MAX_LAYOUT_WORK`) it is sized so a page costs the render thread a few
seconds at most; a page past it steps down (above, "Cuts") rather than
being endured, and the cancel flag ends superseded or stopped work
between elements. On the cell (above, "Relayout"), 5,000 universal
`:not()` rules over 5,000 paragraphs are refused by `MAX_CASCADE_WORK`
and the page laid on rung 2, 1.58 s in all (1.9 to 2.5 s through the
window over the faces). A `var()` of 30,000 tokens on every element of
5,000 paragraphs is refused by `MAX_CASCADE_WORK` too, rung 2 in 1.2 to
1.3 s; 1.5 MiB of custom properties in one sheet is left out by
td-css's `MAX_INPUT_BYTES` (1 MiB a sheet) and the page made in 69 ms,
and 0.9 MiB of them, inherited by every element, applied in 61 to 64
ms. td-html's hostile shapes step
down to text: one-letter paragraphs in 62 quotes by `MAX_NODES` in 212
to 235 ms, list items in 62 by `MAX_WORK` in 269 to 282 ms.

No new syscall: td-css, td-dom and td-layout are `no_std` computation
in td-web's process, so its allowlist (§3) is derived as before and
does not change. td-css follows no URL: a `url()` reaches td-web from
`@import` and `<link>`, above, from a background image's layer, which
td-css computes with the index of the sheet that names it and td-web
fetches as a picture ("Background pictures"), and from an
`@font-face` source, which td-css lists with its face and the same
sheet index (td-css/DESIGN.md, "Font faces") and td-web fetches as
"Web fonts" says: with no CORS while no script runs, since no font's
bytes are readable by a page and only its glyphs are drawn, and in
CORS mode on scripted pages
(td-js/DESIGN.md, "Fetch"). td-css skips the
other properties that would hold one (a cursor, a list-style image);
a custom property keeps a `url()` among its tokens, and nothing
fetches it but a background image it is substituted into. While no
script runs, every subresource request is `public` (§4) and of the
kinds above alone. A page's scripts add `fetch` and
`XMLHttpRequest`, whose reach td-js/DESIGN.md, "Fetch", gives. A
`data:` URL makes none. No executable memory (§2).

### Measuring and checking

The opt-in `popular_sites` tests in `tests/control_process.rs` open
GitHub, Google, Hacker News, Wikipedia and an X post in fresh profiles.
Each checks for a successful page and visible text, allowing up to a
minute after navigation for scripts. A JavaScript warning or an empty
app shell fails the check. The X post needs a module added at runtime
from another site and is expected to fail until that works.
These checks make live requests, run separately from the offline gate
and can also fail on changed content, language or access restrictions.

With a running td-fetch service at `$XDG_RUNTIME_DIR/td-fetch/socket`
visible in the trusted test root, run from the repository root

```text
cargo build --frozen --manifest-path td-compositor/Cargo.toml --bin td-compositor
TD_TEST_COMPOSITOR=$PWD/td-compositor/target/debug/td-compositor TD_TEST_TRUSTED_ROOT=1 cargo test --frozen --manifest-path td-web/Cargo.toml --test control_process popular_sites:: -- --ignored --test-threads=1
```

The figures in this section come from these programs, release builds over
the pinned faces (`./install-fonts` into a scratch `XDG_DATA_HOME`), a
process a page, output or picture, at 1920x1200 and 3840x2160:

- `app::tests::measure_window` drives the whole window in-process and
  gives make, relayout and paint times, owned storage and the resident
  peak;
- `subresource::tests::measure_sheets` finds the least sheets term that
  compiles a page's sheets;
- `pictures::tests::measure_decoding` holds a decoding's reckoned peak;
- `measure_fractional_font_wraps_at_4k` compares first-line wraps between
  scales two and four.

They read the corpus: td-dom/DESIGN.md's pages, the WHATWG HTML and
ECMAScript specifications cut to 2 MiB, SANE's list of backends and long
Wikipedia articles, each with every sheet and picture it names, captured
to scratch and replayed through `fetch::tests::Corpus`. No capture is
committed. The in-process measurements also take td-layout's 2 MiB shapes
and hostile markup and sheets.

`tests/control_process.rs`, the gate's native case, runs td-web as a
process under a headless td-compositor over a mock td-fetch service, at
1920x1200 and 3840x2160. The window fills the output but for
td-compositor's frame, fetches a page and its picture and reads back as
its words over the control socket; the compositor's capture has the digest
of the seam's frame, both on the cell face (`TD_UI_FACE=bitmap`); the
seat's Tab and Return follow a link, and Ctrl+Q closes the window. The
headless compositor supports only scale one, so scale two is checked
in-process and has no compositor capture.

## The forge's review site

td-web is to use td-forge's private review site, served through
td-https on its own origin (td-forge/DESIGN.md, "Paired private
review" and "Private review CGI"; td-forge/OPERATOR.md, "Review in a
browser"). This section is the parity inventory: what each page and
interaction asks of a browser, and what td-web does with it. The
opt-in `qualify_forge_review_site` (INTEGRATION.md, "Forge
qualification") drives the window through a real local forge: it
pairs, browses, comments, shares feedback, queues and cancels advice,
exercises the decisions and signs out. The CGI profile edits builders.
The opt-in `qualify_td_web_https` drives the approve-and-land scenario
through a local td-https gateway with a test TLS client.

**What the site asks.** Every page is server-rendered HTML under
`default-src 'none'; style-src 'unsafe-inline'; base-uri 'none';
frame-ancestors 'none'; form-action 'self'`, with `nosniff`,
`no-store` and `Referrer-Policy: same-origin`. Every state change is a
native `application/x-www-form-urlencoded` POST of at most 1024 bytes
to `/` or `?`, its submitter a `<button name value>`, and the forge
refuses one without an exact `Origin: https://HOST` (a present
`Sec-Fetch-Site` must say `same-origin`). The session is the host-only
`__Host-td-review` cookie, `Path=/; Secure; HttpOnly; SameSite=Strict`,
set with `Max-Age` and expired by an empty value at `Max-Age=0`. Pages
answer `400`, `401`, `403`, `404`, `405`, `409`, `422`, `500` and `503`
with bodies, which td-web shows (§5). A successful decision, comment,
or builder POST answers `303` with a query-only relative
`Location`, with a fragment for `share`, which td-web follows as a GET.
The passkey challenge page, the open page's console and a file's page, for the
keys that lead to the next file, each carry one inline classic script admitted
by its SHA-256 in `script-src`. A file's page does without it too.

| Page or interaction | Needs | td-web |
| --- | --- | --- |
| Sign-in and pairing (`/`) | POST forms, `Origin`, the session cookie, a 401 body | works: pairs over SSH, keeps and sends the cookie, signs out |
| Queue, PR (`?pr=`), commits (`&commit=`) and files (`&step=&file=`) | GET links, fragment jumps, flex, grid, custom properties, `<details>`, `position:sticky`, a negative `text-indent` in `ch`, and on a file's page `[` and `]` by `element.click()` | shown, including native disclosures (§8); the bar of links can stick, a wrapped line goes on at the edge, and the keys do nothing, since no script leads to another page |
| Decisions (approve and land, land, defer, changes, reject) | named submit buttons in POST forms | qualified for each decision, including land after CLI approval |
| Line comments | hidden input, `select`, `type=number` and `required` text, POST | works: filled, validated and sent |
| Builders (`?builders`), keys (`?keys`), reports, history, mirrors | GET pages | shown |
| Live log (`?log=`) | `<meta http-equiv=refresh content=2>` | timed reload while shown (§4, "Reach"), Stop or Escape to cancel |
| Passkeys (`passkey=register`, `passkey=signin`) | script under the hash policy, WebAuthn | external USB FIDO2 key on installed td, with the browser prompt below |
| Sending comments with changes requested (`share`) | named submit buttons in POST forms | qualified through delivery to the task |
| Builder edit (the CGI profile's `?builders` form; the paired site shows none) | hidden input, `type=number` with `min`, `max` and `required`, POST | qualified for invalid input, a save and a stale edit |

Plain text in `<bdi>` isolates Hebrew and Arabic runs within each
source fragment. The arrow between names stays outside. Copy keeps
source order (td-page/DESIGN.md, "Bidirectional prose").

The forge declares `color-scheme:light dark`. Replaced controls follow
the td-ui palette, including after a live theme change. An explicit
single scheme fixes the colours of replaced controls only.

### Website key prompt

The installed browser supports the forge's single discoverable ES256
credential flow (td-js-web/DESIGN.md, td-fido/DESIGN.md). Plug in
one external USB key with a configured PIN and scoped permissions
before using it. Keys may be changed while the browser runs. To register,
approve the proposal separately through the forge operator command.
SSH pairing remains available.

A live button click on a scripted HTTPS page with local form policy
can propose a request. Bind it to the exact DNS host at the default
port. Require the form's challenge and optional user handle and a
single hidden passkey response field. The browser constructs and hashes
the client data. A page cannot supply its own origin or sign for a
parent domain. The .invalid namespace is reserved.

The window replaces the page and chrome with an opaque prompt naming
the operation and full host. Only after painting can Return proceed.
Show retries before taking one printable ASCII PIN of 4 to 63 bytes.
Page input pauses and driven input cannot operate the prompt.
Escape, focus loss or a two-minute deadline cancels the request.
This is a browser prompt, outside the site's process. It has no
system secure-attention privilege. The installed browser can access
the admitted keys directly (WORKLOADS.md, "Browser hardware security
keys"). Its HID worker runs in the browser jail. The page process has
no device access. Never type the PIN into the web page.

Only the public result goes to the site. At the successful promise
checkpoint, accept form.submit() for the original live form with the
exact encoded reply as its sole field. Require a same-origin POST
to / within 1024 bytes and drop the body after navigation. The
qualification fixture uses the real script and server with a
temporary test key in place of hardware.

## 11. Roadmap (not normative)

What a document browser of NetSurf's or Dillo's reach needs, roughly in
order; each is its own design amendment when it starts:

- **Foundations.** The cookie jar (§6, "Cookies") is built: the jar;
  navigations, their redirect hops and saves sending and keeping its
  cookies; subresources of the page's own site sending them, another
  site's none; and `Ctrl+Shift+Delete` forgetting them all. Later, a
  pinned public suffix list letting a parent domain's cookie reach its
  hosts, and clearing one site's cookies. Then forms, and more
  concurrent fetches (eight subresources out, six of them pictures;
  §10, "Slots"), both built.
- **Forms**, as the user decided (2026-12-06): GET and POST submission
  both; text fields edited inline in the page, as browsers edit them;
  a reload or history step that would send a POST again asks first; a
  password field masked, a key showing its value, and a submission
  carrying a password over `http` asked before it is sent, but to
  `localhost` (which the fetch service refuses anyway, so in practice
  every `http` one is asked). In increments: controls laid and painted
  as their markup gives them (§10, "Form controls"), and a one-line
  control's text on its line's baseline (td-layout), and controls in
  the focus ring, a box checked, a radio chosen, an option chosen
  (§10, "Form controls"), a field edited inline (td-ui's
  `EntryModel`, painted in the page's font), a key showing a
  password's value, a GET submission and a POST one (its redirects,
  its cross-site cookies, its history entry and the prompt before it
  is sent again; §4, §6, §10 "Form controls"), and a text area edited
  by its lines and its lines wrapped at its box, and `button` elements
  in the focus ring, pressed by a key or a click, reset, the `form`
  attribute, and constraint validation but `pattern`, all built. File
  upload, as the person decided: a file input's files are chosen in
  td-portal's trusted file chooser, which shows the person's whole
  home, and only the files the person picks there reach td-web, each
  as a read-only descriptor the portal passes over the bus, for that
  form's submission; a confinement change applications/portals.md
  states ("Caller authentication"). td-web reads each as the form is
  sent and holds none of it; a POST body holding a file's bytes is not kept in
  history, a reload of its answer saying its files must be chosen
  again. Built: the file input, the portal's chooser serving td-web
  with descriptors, td-web's client and its files, and a form's
  `multipart/form-data` and `text/plain` encodings ("Form controls").
  td-authd publishes the chooser's read-only home view at boot
  (td-authd/DESIGN.md, "Portal file preparation"). If that fails,
  file inputs and bookmark import report the chooser's refusal.
- **Encodings.** Built (§5, "Encodings"): the XML declaration, read for
  XHTML, for XML shown as text and for HTML with no `<meta>`; Big5,
  EUC-JP and ISO-2022-JP in td-charset; and the person's choice of
  encoding (the HTML Standard's user override), a row naming it, kept
  with the page in the history. To come, set aside as the person
  decided (2026-12-08): detection for unlabelled pages in a legacy
  encoding, which windows-1252 misreads, and a UTF-16 page with no mark
  told by its first bytes.
- **More faces.** Kerning from `GPOS`, then Noto's CJK (CFF
  collections), colour emoji and variable fonts, each waiting for
  td-font's reader, which td-ui's faces use, to take that form
  (td-font/DESIGN.md §4).
- **Layout beyond normal flow**, as td-layout gains it, including
  find across an inline-block's edge (a browser's
  text runs on into it), a copy ending where a line starts with an
  inline-block taking the newline its first text would, then the rest
  of flexbox (`wrap-reverse` and `column-reverse`, a column's wrapping
  and shrinking, `order` in rows wrapping onto lines and columns,
  laying a grown or stretched item's content again past two nested
  re-lays and at the line `align-content` grows) and the rest of grid
  (`dense`, baseline self-alignment, `order`, subgrid);
  the rest of generated content (counters, `quotes`,
  `::marker`).
- **Pictures.** AVIF sources once its coverage is whole; navigated SVG. For inline
  drawings: the page's CSS reaching inside one (`fill`, `stroke`, class
  rules), which needs SVG properties in td-css and per-element
  overrides in td-svg; a `<use>` of another drawing's `<symbol>`, as
  sprite sheets are used, its referenced elements written out with the
  drawing, bounded; links in a drawing; finding and selecting its
  text.
- **More of saving**: a name and place
  chosen through td-portal's FileChooser, which today admits Firefox
  alone; saving the page as shown (its text) beside its source.
- **Evidence in the image.** A boot oracle that grants `web` a writable
  Downloads through `td-ctl`, starts td-web, saves a reply it does not
  show and a page, and checks from the human's side each file's owner
  (1000), mode (0600), name and bytes; then the same with an `ro` row
  and with the row revoked, each refused with nothing written and the
  status row naming the grant. The guest test in §5 covers the browser's mount
  checks. A full deployment still needs the jail and grant lifecycle.
- **Driving in the image.** td-web takes td-ui's seam on a host (§8,
  "Driving"); an oracle booting it driven needs td-jail to bind a
  private socket directory into the `web` jail and `bind`, `listen` and
  `accept4` in its allowlist
  (`applications/jail.md#per-application-allowlists`;
  `unsafe/td-jail.md`), with the probe's witness.
- **HTML mail.** td-mail shows a message's HTML through td-page
  (td-page/DESIGN.md §4), styled, with the pictures its `cid:` URLs
  name among the message's own parts through td-picture, SVG ones
  painted, and nothing fetched from elsewhere, nothing an SVG names
  among it, its links opened in the configured browser
  with their real target shown first, or with Shift held in the other
  one, which td's mail package makes td-web through the portal's
  handler option (§7), its pages made and its pictures decoded on a
  thread of td-mail's own, where a message's inline `<svg>` is painted
  too, as td-web paints one (§10, "Inline drawings"), at the boxes its
  first layout gives, and one painted for a box of no area, measured
  only, once more at the box the page laid with it gives, within the
  message's picture bounds; the parts
  it asks for are those the `img`s td-page lists name, never a `cid:`
  URL a drawing's `<image>`, a `url()` or a link holds. To come: remote
  content only when asked for; and an SVG part, or an inline drawing
  once painted, painted again at the box it is laid in after a resize
  or a change of scale, as td-web paints one, rather than fitted soft
  from the pixels first painted.
- **Blocking beyond requests.** Element hiding by the lists' `##`
  rules, generic and a site's, with `#@#` exceptions, as a user-agent
  sheet of `display: none !important` within a bound (td-adblock counts
  those rules and does not read them); and a pinned public suffix list
  deciding a request's party (td-adblock/DESIGN.md, "Party"), as the
  cookie jar's roadmap item would decide a site. The network filters currently
  separate tenants under `co.uk` and `github.io` and use the last two
  labels for other DNS names. This approximation can group unrelated
  sites on other shared suffixes and never authorizes cookie sharing.
- **Primary selection**: the page's selection offered as the primary
  selection, and a middle click off a link pasting it into the address
  row, once td-ui's widget window binds it.
- **More of tabs** (Window and keys, "Tabs"): a `target` naming a
  browsing context, and `<base target>`; a page made in the tab shown
  that a kept page crowds, its pictures among it, tried again once the
  kept page is let go, rather than at the next reload; tabs reordered
  by dragging.
- **More of the reader view and the source** (Window and keys,
  "Reader view", "Source"): leaving out of the reader view what the
  page's sheets hide (`display: none`), which it writes out; joining the main
  text's siblings that score well, as Readability does; its pictures
  shown rather than named; a text page's text, and a reply td-web does
  not show where it is text, as its source.
- **Environment changes**: td-css saying whether a changed width or
  scale alters which of a set's rules apply, so a resize that crosses
  no breakpoint lays a page out again without cascading it (§10).
- **Owned budgets** in td-css and td-layout, each replacing
  its declared charge in §10's memory with storage held in a td-alloc
  budget.
- **Toward replacing Firefox.** Paragraph-level ordering across markup,
  full shaping and becoming a link handler (§7). Bidirectional prose
  within a source fragment uses inherited HTML direction, Unicode 17
  classes and contextual Arabic forms (td-page/DESIGN.md).
