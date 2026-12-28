# Embedded pages and openerless tabs

**Proposal for owner decision.** No part of this proposal enables
frames. [The browser](DESIGN.md) currently lays no frame, and
[the scripting rules](../td-js/DESIGN.md#navigation-and-windows)
keep tabs without openers. Those rules remain in force until each
implementation changes its owning documents and tests together.

## What to decide

I recommend trying direct HTTPS frames with a separate, initially
off, per-site switch **Allow embedded pages here**. Choose it for
the outer page's final scheme and host. Follow the script switch's
in-memory model. Hold up to 64 enabled sites per mode in the window
budget. At capacity let the person turn off another site. Write
nothing to disk. Private choices start empty and end with the private
session. Turning the switch on enables a **Load** action for existing
placeholders without reloading the page or fetching anything. Turning
it off stops fetches, revokes live children and their messages, and
clears their temporary data before repainting.

The important trade is sign-in state. I recommend giving an embedded
provider a fresh session and letting a person open the provider as a
top-level tab when it needs an existing login. A payment widget can
collect a card number and return a token. A challenge can return its
answer. A login widget cannot silently learn whether this browser
already has an account with the provider. A site needing a shared
login cookie or direct DOM access between documents may fail.

Keep tabs openerless. Defer cross-tab replies. A password, passkey
or callback-redirect login in another tab cannot report success
back to the widget. This keeps the browser free to release a parked
page and avoids preserving a privileged connection across redirects.
A widget that sends its initial ready message to a wildcard target
will need the parent to initiate the exchange with an exact origin.

| Decision | Recommended trial | Cost to a page |
| --- | --- | --- |
| Which documents | One level of HTTPS iframe, isolated even at the same origin | No nested challenges or shared DOM |
| Admission | Refuse sandboxed frames and enforce X-Frame-Options alongside frame-ancestors | Some widgets allowed by other browsers stay blocked |
| State | No cookies, temporary storage per outer document and child origin | A login may need a tab |
| Interaction | Choose each frame to load and activate it in a browser view | An extra action before typing or clicking |
| Capacity | Reserve the outer slot in the four-process pool | At most three distinct scripted frame origins at once, fewer under pressure. Unload one to try another |
| Memory | Share up to 48 MiB of the existing page budget among frames | Large widgets may refuse to load or be released for the outer page |
| Communication | Origin-checked messages between a parent and its immediate children | No opener, wildcard handshake or cross-tab reply |
| Rollout | Review the trial separately before widening it | Turning on external scripts by default does not turn on frames |

## What the person sees

The browser draws a placeholder in each iframe's layout box. With
embedding disabled it shows the requested host and a way to the
site setting. With permission, each frame still waits for its own
click on **Load** in browser chrome or the equivalent keyboard
action. Show the requested origin there first. Until that action,
make no DNS query, prefetch or connection for the frame. Bind
the action to the outer document, element generation and resolved
HTTPS URL. A changed source requires a new action. On refusal the placeholder gives a short reason such as
"Site disallows embedding", "Blocked by your filter" or "No room for
another embedded page". Browser chrome lists every frame's requested
and final origin and its status. Provide **Unload** for each loaded
frame and **Retry** for each refusal. Unloading releases its route
and returns its process slot once the last sibling using it has
gone and cleanup has finished. Page code gets the same completion
signal for refusal and load, with no error details or response data.

In the browser's frame list, show **Site information** for both
the outer site and each child's final site, including a script-free
child. Show the exact target of each control. Allow changing JavaScript
and **Allow scripts from other sites here** by scheme and host, and
blocking by host. The external-script control appears with its own
trial. Explain global disablement and any rule from the other site
that still blocks the load. Use the ordinary site settings for this
window and privacy mode. A child-site choice also applies to visits
to that site in a tab. Verify the displayed site and document
generation before applying a change. Invalidate affected sessions
as in Site information. Unload affected frames for another explicit
click. Retain ordinary outer-page reload and POST confirmation rules.
The person need never visit a frame address in a tab to change it.

The address bar keeps the outer URL. An inactive child has a
browser-drawn border and a label with its final host. After loading,
clicking or activating the frame by keyboard opens a focused view
controlled by the browser. It consumes the event. It cannot also click a
button inside the frame. The view shows both origins including unusual
ports, a close control and a separate **Open in tab** action. Escape
restores the outer page and focus. A person can inspect and leave a
frame even if its script stalls.

Only this focused surface can receive trusted child input. The browser
composes it above the page with an opaque backing and its own hit
testing. No outer clipping, overlay, transform, transparency or
pointer capture applies. Freeze the outer presentation and reject
outer input while it is active. Changing a frame's source, moving
or hiding its box, replacing an ancestor, or navigating either document
cancels focus, queued pointer events and activation. A new origin
requires a fresh confirmation. Scripts cannot send focus, keyboard input or a
gesture from the outer page to a child. This prevents an
overlay or a moved target from turning a click on the page into consent
inside a payment surface. It cannot prevent a page drawing a fake
form of its own. The origin label in browser chrome is essential.

## Loading and containment

The browser owns the frame tree, slots in the outer layout, network
requests, grants, origins, focus and composition. Each document gets
its own layout and identity. A child sees its own URL and viewport,
its own controls, a parent and top proxy and the origin of a message
it receives. It has no referrer, ancestor URL, outer selection or
history. The parent sees the element and attributes it set, the
outer box and a messaging proxy. It cannot read the final URL,
DOM, form values, child scroll, text, pixels or storage. Keep those
pixels out of page-readable canvases and snapshots. Never resize a
box automatically from child content. A provider can request a size
by message. Visibility and timing remain possible side channels.

Start with HTTPS outer and final child URLs and public addresses
only. At each of at most five redirects check the target again,
including HTTPS, public reach, filters and the outer document's
effective CSP frame policy (frame-src, then child-src, then
default-src). Send no referrer. Require a complete successful HTML
response. Refuse attachments, opaque or local URLs, srcdoc, inherited
blank documents and nested frames. Evaluate every enforced child
frame-ancestors policy against the full ancestor chain before
creating a child route or running any script. For the trial also
honor X-Frame-Options DENY and mismatched SAMEORIGIN even alongside
frame-ancestors. This is deliberately stricter than CSP precedence
and may block widgets that send both. Reject ambiguous framing policies
and sandbox combinations we cannot enforce. A sandbox never grants
anything by itself. Until its individual restrictions can be enforced,
leave sandboxed content blocked. Implement and test these checks in
the browser's policy parser before enabling the trial.

A child can propose a navigation only for itself. A new document
requires its own click in browser chrome with a fresh destination
display and the same policy checks. A redirect may continue within
the approved origin under those checks. Ask before following a
redirect to a new origin. Never resend a password on a redirect.

Use the [site pool](SITES.md) and the existing confined launcher.
Give script-free frames their own layout without reserving a site
process. They have no script messaging endpoint. For a script-bearing
child, extend the site process key to include the outer
document generation, privacy generation and child **origin**, including
port. Never share its process with a top-level document. Give the
child its own task grants. The child can submit a reference from
its own granted table only. Browser state chooses the actual target
and validates the live document, sequence, operation and bounds.
A compromised child must be unable to select another document's
grants or supply the origin accompanying a message.

Keep the pool's four processes, one active transaction and the
existing page, child and transport budgets. Reserve one process slot
for the foreground outer document even if it currently runs no
script. Reuse an eligible process or evict a parked site through
the pool's existing revocation path. Protect the outer document and
its loaded frames from eviction for another frame. When a fourth
distinct scripted origin needs a slot, show a refusal with the
list of frames the person can unload. Siblings at one origin still
share the site's 32-route bound. Do not block the window or reenter
the trusted renderer from a callback.

The outer tree bounds placeholders by its existing `MAX_NODES`
(262,144 nodes in all). Page through the live frame elements in
browser chrome, materializing only the visible rows. Each attached
element can have at most one loaded document, script-free or
scripted, subject to the shared memory bound below. Every frame
document and subresource request uses one of the window's eight
`MAX_SUBRESOURCES` slots, including through cancellation until the
worker ends. Release the document fetch slot before starting child
subresources. Preserve the four navigation slots (`MAX_WORKERS`)
and the service's twelve workers (`SERVICE_WORKERS`).

Use a single revocable allowance for all embedded layouts, surfaces,
message queues and temporary state under the existing 320 MiB
`PAGES` root. Set a fixed trial ceiling of 48 MiB, leaving the
264 MiB `KEEP_RESERVE` for a new page and its sheets plus 8 MiB
for fonts outside this ceiling. Each child gets at most what
is left of this 48 MiB and the existing resource limits. On refusal
show which frame ran out of room. The parent has priority.
Before refusing a parent layout for lack of room, cancel embedded
work, release children on the renderer and retry the layout once
after release. Never repeat a request or script
task for this. Leave placeholders until the person reloads each
frame.

Cancel outstanding work and discard affected routes, queued events
and surfaces on detach, death, clear, privacy change or navigation.
Parking always releases embedded sessions. Keep the ordinary
`MAX_KEPT` and `KEEP_RESERVE` rules for the parent. Show a fresh
placeholder on return without replaying a POST.

## State and scripts

For the trial, a framed request sends and accepts no cookies, even
when the frame names the outer origin. The same rule covers redirects,
script fetches, form submissions and subresources. document.cookie
reads empty and writes have no effect. Bind session storage, local
storage and IndexedDB to an in-memory partition keyed by privacy
generation, outer document generation and child origin. Siblings of
that origin share it while attached. Last detach discards it. Never
migrate it into the persistent site files. Clearing either site
revokes the affected partitions and open handles. Exclude embedded
responses from history caches and session restore.

**Network prerequisite.** Today a public HTTP/2 request can reuse
a connection to the same origin across outer sites and privacy
modes. The browser cannot turn off that pooling via HTTP headers.
Before the trial, extend `td-fetch 1`, `td-fetch-protocol`, the
client and `td-fetchd` to require a fresh connection for every
embedded request, including redirects, forms and subresources.
An older service must reject the request before network access.
Amend [the fetch service](../applications/updates.md) and
[HTTP/2 sharing](../net/HTTP2.md) with that change. Future reuse
would need a separate decision and partitioning by outer site and
privacy generation.

A script downloaded by a document runs with that document's
authority. An embedded document receives its own, narrower grants.
Honor global script disablement, the outer site's disablement and
the child site's preference. The separate trial for scripts supplied
by other sites starts off and is intended to become the default only
after its own review and owner decision. Embedded pages cannot bypass
it. Intersect the two sites' script, external-script and blocking
preferences. The outer page's CSP governs admission of the frame.
Apply the child document's own CSP to its scripts at every hop.
For example, an outer script-src limited to 'self' still allows a
frame admitted by frame-src to load its own provider's CDN when
the child's policy and both sites' preferences permit that request.
For script requests enforce HTTPS, public addresses, filters and
no cookies or referrer. Keep the browser's script-type checks,
including mandatory JavaScript labeling for other-site scripts.
A same-origin script needs no integrity pin. Check integrity when
supplied and refuse unsupported forms before execution. With the
other-site switch off, the existing pinned exception alone admits
a cross-origin script, a synchronous parser-inserted classic with a
supported pin, anonymous CORS and no redirects. With permission
at both sites, admit unpinned scripts only at the stage their own
trial allows. Require CORS for cross-origin modules and for classics
using crossorigin. Never send credentials for those requests.

Passwords stay hidden from every script, including same-origin code
and HTTPS pages. Preserve the existing guard across type changes,
form serialization, paste, composition and input events. Only the
browser's form submission path sends the value. Require a visible
destination and confirmation in the focused browser view before
sending a framed password. Refuse a change of destination after
confirmation. No file picker, passkey, clipboard read, download,
fullscreen request, WebSocket, dedicated worker or other delegated
permission from a frame in this trial. Offer a top-level visit
for those flows.

## Messages and new tabs

Use postMessage for explicit communication. The parent sees the
same contentWindow proxy for the lifetime of an attached element.
Its closed property stays false for an unclicked placeholder,
refusal, script-free frame, loaded or unloaded frame and across
child navigation. It becomes true permanently on element removal
or outer document departure. Reattachment creates a new proxy.
A scripted child can address the outer document through parent or
top. Expose only identity comparison, postMessage and closed. Access
to other properties fails. The proxy carries no navigation, focus,
script execution or DOM authority.

Keep the browser's route binding separate. Revoke it whenever
either document changes. Bind each send to the endpoint generations
at send time. A post to an inactive endpoint goes through the same
sender-side validation and queue as an active one. Discard it at
dispatch, even if a new child has since loaded.

Require an exact HTTPS target origin parsed by the browser. The
omitted target or slash means the sender's own origin. A wildcard
or invalid target throws SyntaxError synchronously. Never tell
the sender whether a particular target matched.

Reuse the [worker message codec](../td-js-web/DESIGN.md#dedicated-workers)
and its graph and wire limits, including undefined, non-finite
numbers, cycles and sparse arrays. Reject transfers and shared
memory. Unsupported values, more than 4,096 visits or more than
262,144 UTF-16 units throw DataCloneError. Wire and queue overflow
throw RangeError synchronously.

Give the parent its own outbound FIFO. Reserve a separate FIFO
for each distinct scripted child origin within the outer document,
even if that origin matches the parent.
Each gets 32 messages and 1 MiB of encoded payloads, at most 256 KiB
per message. Reserve these allowances and their bookkeeping under
the shared frame ceiling before admitting each sender. Up to four
queues require at most 4 MiB of payload space. A full child queue
can affect only sends from that origin. Rotate delivery fairly among
senders. Free the sender's slot on dequeue before checking whether
the destination matches or has a route.

Queue delivery as a later task after the sending transaction ends.
Preserve order per pair. At delivery recheck both routes, generations,
permissions and the recipient's exact scheme, host and effective
port. Drop a stale or mismatched message. Construct event.origin
from the committed sender origin at send time and event.source
from the bound return proxy. Recipients must check source and origin,
validate the data and bind a response to their own one-use challenge.
A message conveys no user activation or proof of a completed payment.

Keep the existing window rules in top-level documents, including
transient activation for window.open, its null result and no opener.
In frames, window.open returns null and opens nothing. Links and
forms cannot target another context. For a separate visit, only the
person's **Open in tab** action in the focused view can open a tab.
Show the requested HTTPS origin and URL before confirmation. Send
no top-level request before confirmation. Open a foreground GET
under cross-site navigation rules, without a referrer or a copied
POST body. Apply normal top-level cookie, storage and redirect
policy. Parking the outer tab ends the embedded session. The new
tab receives neither a proxy nor any embedded state. No postMessage
crosses tabs.

## Evidence before enabling the trial

1. Use two public test origins, two ports at one host and a local
   destination. Verify zero requests for visible frames before
   permission and after permission until each is clicked. Count
   requests at blocked redirects. Test parent CSP, child ancestor policy, framing headers,
   sandbox refusal, third-party scripts and private-window isolation.
2. Drive a payment widget and a challenge in a confined child. Check
   for no credential bytes in script callbacks or parent events,
   and no state shared with the provider's top-level login. Check
   the partition after detach, clearing either site and restart.
3. Try overlapping, transparent, tiny, moving and recently navigated
   frames with mouse and keyboard. Verify the activation click does
   nothing in the child. Verify Escape and the trusted origin label
   while the child is hung.
4. Exchange a challenge and response. Navigate each endpoint between
   enqueue and delivery, reuse a route slot, send malformed payloads
   and exhaust queue space. Verify order, exact origin matching, no
   borrowed gesture and no cross-document delivery.
5. Verify no request before **Open in tab** confirmation, including
   with an existing login. Check redirects, cancellation, no
   opener, no replies, no form replay and ordinary parking under
   memory pressure. Test blocking window.open inside a frame.
6. Fill three scripted origins. Try a fourth, unload one and retry.
   Verify a script-free frame takes no site process. Kill a child
   and exhaust the shared frame budget during parent relayout.
   Check the parent recovers and no grant or queued message survives.
7. Count origin connections using HTTP/1.1 and HTTP/2 across frames,
   resources, outer sites and privacy modes. Verify a fresh connection
   for each embedded request and no network access on an older
   service. Test separate outer and child CSPs, each site's script
   preferences and rejection of wildcard messages. Measure peak
   charges and request independent confinement review before widening
   the trial.
8. Fill one origin's queue while another delivers a payment token.
   Verify independent admission, fair draining and codec errors.
   Compare proxy identity, closed and posting behavior before loading,
   after refusal and unloading, and in script-free frames. Change
   the child's site settings without a top-level visit. Confirm
   unchanged global restrictions, no automatic child requests and
   no access to WebSockets or workers.
