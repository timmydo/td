# td-js-web

This crate implements the first page bindings of td-js/DESIGN.md,
"Web bindings". It uses td-js, td-html, td-dom, td-css, td-json and td-url
on the caller's content thread. It has no system, network, profile
or window access.

## Isolated realms

Prepared::isolate routes the entire execution of a prepared document
to its site. The caller supplies a fresh document key and a synchronous
transport valid only for that document on the rendering lane. Site code
never falls back to a local engine. Embedders without a route keep
in-process execution.

The browser owns the DOM, scheduling, storage, geometry, timers,
resource policy, URL resolution and request tickets. Site children own
all script heaps, including platform setup and dedicated workers. No
site callback selects the host document or a grant. Each call borrows
only the environment for the current task. Requests and results cross
through the [binding protocol](../td-js/BINDING.md). Data brands and
the weak-key collection step stay with the heap. The host grants wrapper
collection only during its own sweep callback and requires the pass
to finish before resuming unrelated bindings. A host termination
ends service even when the child reports success. Overlong import
specifiers travel as empty strings, which the loader also rejects.

One site child holds at most 160 realms with an aggregate caller budget.
Each page realm has a 96 MiB ceiling for execution, parsing,
compilation and shared code. Its runtime heap including the
module table is limited to 64 MiB within that ceiling. A document
also has up to four 8 MiB worker heaps numbered in creation order.
A worker's compilation and code charge its heap. The child discards its realms
together on document release. Workers cannot inherit the page binding.
The caller supplies clocks and engine random words inside the child.
Web Crypto draws use a separate host binding (Navigator and randomness).
String compilation stays off. The normal VM slice and job rules apply.

Only a page command may override that default. Each command has
one realm index, operation, dynamic-import flag, string compilation
flag and 64-bit fuel count. Each flag takes one byte, zero or one.
The renderer intersects the host grant with the document's policy
before setting the string flag, including on the built-in setup
commands. The child checks the current flag and its own host's grant.
Neither permission carries to the next command. Both are denied in
worker slots and absent a host.

The parent supplies admitted module graphs with
their resolved edges. Each module table has a 32 MiB limit. The page
table is a child of the runtime heap budget so that execution can use
its spare capacity. Worker tables charge the site budget directly.
Before execution the parent sends only new
identities, in order, each with its resolved edges and the length of
its admitted source. A refused unit allocation leaves the graph
unchanged. The child collects the idle heap and retries that unit
once. Its body follows in chunks of up to 64 KiB.
Execution requires a complete transfer. Releasing inline roots clears
their source and edges in the child too. No later import reuses a
released identity. Imports return a referrer and UTF-16 specifier
for the ordinary host checks. Callback registration keeps a single
private root per realm. No heap reference crosses the channel. Each
message fits 16 MiB. The child reports the outcome, cleanup flag,
boolean result and whether its last script or module began
(`td_js::Begun`). Failed exchanges terminate the task.

## Content channel

`content` defines window-owned routing and a bounded protocol for
separate site processes. It starts no processes by itself. The
window supplies the launcher, process owner, memory budget and
measured process limit (at most 32). The owner ends its child on
drop. The window must clear the pool at either privacy transition.

Choose the site from the admitted document's final canonical URL,
matching scheme and host across ports. Every launch gets a fresh
connection identity held on the window side. Each document has
one route with one outstanding task or paint. Document and request
numbers are nonzero. Loads, clicks, timers and paints use fresh
numbers that never wrap. Stop and release name the most recent
request, even on an idle route. At capacity drop the
least recently shown site before launching another. Background work
never refreshes this order. A failed launch leaves the slot empty.
On disconnection retire that peer and all its routes. Reloading
starts a fresh instance. No heap state is recovered.

TDC1 uses 32 header bytes in little-endian order. Four magic bytes
precede a u32 tag, u64 document and request numbers, and two u32
arguments. Load (1) prefixes the final URL and decoded markup with
their byte lengths, limited by td-url and 2 MiB respectively.
Click (2) carries signed pane coordinates. Timer (3), paint (4),
stop (5) and release (6) have no arguments. Stop invalidates a
pending reply. Release consumes the route. Site replies are a slow
warning (7), task completion (8), paint (9) or failure (10).
Completion bits 0 and 1 say dirty and default prevented. Bit 2
enables the second word as milliseconds until the next wakeup.
Only paint carries a reply body, a TDP1 stream with length in the
first word from 16 bytes through 9 MiB. Unused fields are zero.

Write each packet as a unit. Read exactly one header, validate
direction and lengths, then use the parsed header for routing and
Sites::admit before buffering a reply body. On stale replies, drain
exactly the declared bytes under a deadline or disconnect. Use the
connection's original Peer and Sites::accept on the complete reply.
Never select a peer by a number from the wire.
The caller still owns admission and resource limits, a read deadline,
termination of a misbehaving peer, and td-page paint validation with
the window's request number and pane. This initial channel has no
authority to request network, storage or window operations.

## Admission and tasks

The browser admits the reply, including its provenance, media type
and header policy, and supplies the script budget, hash key, clocks,
deadline, cancel flag and policy on compiling strings. A browser uses
`Session::load` only on a reply without a Content Security Policy
header. Any HTML meta Content Security Policy in the parsed tree
declines the session too. The caller then uses its ordinary script-off
path, as it does if there is no eligible script.

The default session parses the whole document with scripting on. It copies the
text of nonempty inline classic HTML scripts in tree order before
executing any of them. The queue excludes templates, external scripts,
modules, nomodule scripts and data blocks. Editing, detaching or
replacing text never puts another script on the queue or changes code
already queued. A script runs as one task, its promise jobs drained
before the next. An uncaught script exception increments the error
count and the queue continues. Deferred scripts see document.readyState
as interactive because parsing has finished. The lower-level Page
starts in the same state. Session then dispatches DOMContentLoaded
and runs the [end of parsing](https://html.spec.whatwg.org/multipage/parsing.html#the-end)
lifecycle for admitted resources.

Once the queue and all parser-inserted async elements have settled,
the session changes readyState to complete, dispatches readystatechange
on document and then load on window. Both events are trusted,
non-bubbling, non-cancelable and non-composed. The legacy target
override gives this window load event a document target. Its path
contains only window. Each dispatch runs through a job checkpoint.
Script-created elements, dynamic imports, Fetch, timers and
outstanding top-level await promises do not hold up load. The caller delivers clicks separately.

Each task runs in slices of 50,000 fuel. Session resumes on the same
thread, checking the host between slices as well as at the engine's
checks. The caller can stop a task with cancellation or a deadline.
Termination permanently closes the page to execution and snapshots.
The browser drops the session and keeps the last published page.
The lower-level `Page` interface accepts already
admitted source and lets the caller choose when to resume.
`Page::run_module` borrows a closed, host-admitted module graph
during linking. A suspended task needs only the page to resume.
A bare page refuses dynamic imports.

`PageHost::task_phase` lets the embedding publish task state to its
window or control thread. A task reports `Started` before its first
host stop check in `Page::step`, then `Suspended` at the end of each
unfinished slice. Its start remains in effect through resumes, promise
jobs and the detached-tree pass. `Finished` closes the interval on
normal completion, uncaught exception or termination. The embedding
can service controls between slices and use its cancellation flag to
stop the next one. Notifications grant no access to the live page.
Setup of the private binding, admission, resource gathering and idle
polls without a task are outside the interval. Session and storage
preflight checks can stop a page before a task starts with no
notifications. A caller dropping a suspended Page must also discard
its recorded start.

The host can time an active task from the published start even while
a native callback holds the content thread. `SLOW_TASK_MS` (10 s) is
the suggested warning interval from td-js/DESIGN.md, “Suspension”.
The host chooses its deadline and when to request a stop. The binding
reads no extra clock values to issue notifications.

A host can opt into modules with `Session::prepare_scripts`
and supply the document URL for `import.meta.url`. The fixed queue
interleaves these modules and classics in tree order, using the
same page and distinct module environments. An immediate rejection
counts as a script error. A top-level await still pending at its
job checkpoint does not hold up later tasks. The host gets no
notification for a later unhandled rejection. Async modules stay
outside this queue.

With `Session::prepare_module_graph` and external admission,
`Prepared::gather_modules` asks a host
`script::ModuleSource` for the external entries and static dependencies.
This stage precedes execution, runs at most once and never calls the
classic source interface. The host resolves script src and inline
dependencies against the document base. An external module uses its
final response URL for import.meta and relative dependencies. An
unmapped bare name, invalid UTF-16 or refused resolution fails the
importer. The host checks every URL and response under its own
network policy.
Without admission, inline modules still run but imports cannot resolve.

Each inline element has its own identity. External modules share by
canonical request URL, including failed fetches. A keyed index of
external requests maps each URL to its unit. A work list follows
parsed module requests, including re-exports. A second work list
follows reverse edges from failures, marking each affected importer
once with the original failure. A load failure dispatches
an error on every affected script element, including through cycles.
Syntax, link and evaluation errors follow the engine path. The realm
cache shares live bindings across entries. Before DOMContentLoaded the
queue releases all cache roots except for externally addressable
modules on pages with a dynamic import grant. Only classics can be external
under the simpler `prepare_scripts` API. Cancellation or termination
during gathering leaves the queue unexecutable.

The page budget pays for module identities, edges, decoded source text,
pending elements and classic referrers. Each external source admits
up to 4 MiB. An inline source that grows past the engine limit in HTML
decoding gives a syntax error on either engine.
A body can request 256 distinct static imports, with 64 KiB of UTF-8
per reference and URL. Requests past those limits fail as resource
errors. Exhausting memory during gathering prevents partial startup,
including on queues of only classic scripts.
A host may read `Prepared::preview_title` and call
`Prepared::preview_text` before gathering. The latter copies
bounded text from the parsed tree, skipping attributes, the head,
foreign trees, scripts, styles, templates and form controls. It
applies no style sheets and starts no additional requests.

## Import maps

With external module admission, preparation considers the first
inline HTML `script` with type `importmap` before the first module.
The same nonce and exact text digest checks as for inline scripts
apply. No external map is fetched. The parsed table stays with the
graph even if its element or the document base changes. Script-created
maps and merging later maps are unsupported.

The [HTML module specifier resolver](https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-module-specifier)
applies to static dependencies, re-exports and `import()`. Normalize
URL keys and targets in `imports` and `scopes` against the original
document base. Look up a reference from the importing script's
final response URL or the inline base. Try matching scopes from most
specific to least, then the top-level imports. Within each, prefer
an exact name, then the longest matching slash prefix. A matching
null or invalid target or a suffix that escapes the target prefix
fails without fallback. Unmapped URLs keep their ordinary resolution.
The host still checks every request, including mapped addresses.
No table applies to script element source attributes.

Only td-url's browser addresses without fragments qualify as URL
keys or targets. A map has at most 64 KiB of text, 16 levels and
4,096 td-json arena tokens. The normalized names, targets and scope
prefixes together have at most 512 KiB. Reject the whole table on
a format or limit error, duplicate or colliding normalized keys,
unsupported URL keys, or an integrity attribute or nonempty integrity
map. An empty integrity object declares no hashes. Sort the normalized
entries once per table and check adjacent keys for collisions.
Budget exhaustion during preparation or resolution terminates as
for the rest of the module graph.

## Dynamic import

After static gathering an embedding with external admission can call
`Prepared::enable_dynamic_import` with an optional fetch allowance.
With `None` the page budget alone bounds the number of sources.
`Prepared::supply_at` requires external module admission and records
classic referrers. An empty final URL, one over 64 KiB or a failed
reservation refuses the supply, leaving the request open. Inline
sources and classics supplied without a URL use the initial document
base. A module uses the same base as its static imports.

The embedding takes the oldest pending import from the idle session
and returns it in a later task. One opaque `ImportRequest` at a time
owns the page's module map. The worker can extend it through the same
`ModuleSource` checks, without access to the realm or live document.
Before gathering, `ImportRequest::is_rejected` lets the embedding
skip the worker for an already refused reference.
Only new modules require parsing here. Only misses can spend a fetch.
A skipped or refused request rejects the promise.
Cancellation discards additions and keeps the spent attempts charged.
An embedding must return the request even after failure, or drop the
session. The session checks ticket identity and, when applicable, the
original storage grant before it runs any code. Resolution, evaluation
and promise handlers run on the realm thread.

## Parser-inserted async scripts

`Session::prepare_async_scripts` includes async external classics
and async inline and external modules on externally admitted pages.
The embedding enables the import queue as above. Async sources are
captured at parse time. Async elements alone do not set `has_external`, which
indicates work to gather before startup.

After DOMContentLoaded, `take_import` gives out these entries in
document order before dynamic imports. One worker at a time gathers
and returns them. They share the module map and any host fetch
allowance. `ModuleSource::fetch_classic` separately
admits classics up to 4 MiB each. The host sets transfer limits.
An inline classic still runs in the ordinary startup queue.

A load failure dispatches a non-bubbling error at the original
element. A fetched external script dispatches a non-bubbling load
after its initial job checkpoint, even after a script exception.
Pending targets root their detached component and its listeners until
dispatch. A removed element can still receive its resource event.
The last parser-inserted async element releases the document's
load delay after its own
resource event and pending promise jobs, also on failure.

## Policy-aware admission

`Session::prepare_with_policy` extends the async entry point. The
browser passes all enforcing response fields to `script::Policy` and
confines script requests and redirects to the document's HTTPS origin,
apart from the anonymous pinned classics below. A separate entry
point enables the site's opt-in trial.
The binding intersects the fields and every HTML meta policy in the
parsed document before releasing any script reference. Other entry
points still decline any meta policy. The host never supplies
report-only fields. A response field may contain a list. Each meta
value accepts HTML whitespace and must contain a single policy.

For [CSP3 script checks](https://www.w3.org/TR/CSP3/#directive-script-src),
the first occurrence of a directive wins within a policy. The element
list falls back to script-src and then default-src. A same-origin
HTTPS request can match self, wildcard or the HTTPS scheme. A script
element may also present a matching nonce under td-html's start tag
checks. Inline text may match a SHA-256, SHA-384 or SHA-512 source.
Compute each requested algorithm once per script across all active
policies. Each policy must independently allow it. The host callback
writes the standard padded base64 digest of the exact UTF-8 bytes to
be executed. Other hashes never grant access. Host patterns
apply only in the site trial below.
Nonces, hashes and strict-dynamic disable unsafe-inline. Strict-dynamic
also disables URL matches. Its grant for script-created elements
is limited to the site trial below.
An element nonce cannot by itself admit any dependency. The document
blanks nonce values before scripts or snapshots can see them.

Only the two policy-aware entry points admit an external script with
an `integrity` attribute. An inline element with one is unsupported.
Same-origin classics and modules still need the policy checks above.
Async entries capture the attribute with the source at parse time.
For async scripts and all external module entries, `ModuleSource`
must opt in to checking metadata before a request and comparing
response bytes before use. Both checks default to refusal. The host
supplies the complete UTF-8 text with any BOM retained. Remove one
leading BOM for parsing, transfer and execution. Check each element
even on a module map hit, caching digests by algorithm with the
unit. A mismatch fails only that element. A newly fetched mismatch
enters no map and supplies no imports. The page budget covers the
digests and retained metadata too.

`Prepared::next_with_integrity` offers the untrusted metadata with
each non-async classic reference. Outside the trial a foreign source
also needs explicit
empty or anonymous `crossorigin`, no charset and a canonical absolute
HTTPS URL. Each enforcing policy with an effective script list must
allow that foreign URL by wildcard, HTTPS scheme, complete canonical
HTTPS origin (an optional final slash is allowed) or matching nonce.
Strict-dynamic
disables the URL matches. The host requires anonymous CORS and
forbids redirects on that foreign path. For every pin it validates the
metadata before making a request and verifies the original bytes
before supplying the script (td-web/DESIGN.md, "Page scripts").
The original `next_source` never offers integrity-bearing sources.
`Prepared::pending_classics` previews
the references and integrity metadata in `next_with_integrity` order
so a host can overlap downloads. The same checks apply to each request.
Previewing leaves the cursor and permission to supply unchanged. Only
the most recently requested node can receive its checked source.

For an HTTPS document with site permission the browser instead calls
`Session::prepare_cross_site`.
Each external classic or module in markup, including async, gets a
snapshot of its CORS mode and which policies its nonce satisfied
before the nonce is hidden. The two sets of at most 32 policies fit
one 64-bit mask. ScriptRules keeps the URL part of each rule on the
page budget. It also records which effective element lists include
[strict-dynamic](https://www.w3.org/TR/CSP3/#strict-dynamic-usage).
Only the host's one-shot proof of direct creation below admits an
external classic or module as non-parser-inserted. This satisfies
just those lists, even across redirects. It grants no import.

Each policy unsatisfied by the element must admit the URL via
the same CSP3 matcher as for pictures. This includes bare hosts,
subdomain wildcards, ports and paths. Paths apply only on the
initial request. The browser rechecks all policies on each redirect,
including redirects back to the document's origin.
The browser still enforces integrity, CORS, public reach, blocking,
redirect limits and response checks (td-web/DESIGN.md, "Page scripts").
Before resolution of an async classic, a module or any import the
host must accept the per-hop checks via `ModuleSource::begin_script`.
An import uses anonymous CORS and no element grants. Each entry in
the module map keeps the union of policies for which some URL in
the chain failed to match and whether any hop left the document's
origin. A hit needs its own permission for each such policy and
for crossing origins. Without this record the module cannot enter
the map. A redirect refused for this element's grants or credential
mode cannot cache a failure for another element.

A denied element stays out of both queues. If connect-src or its
default disallows the origin, no Fetch binding is installed. String
compilation requires the host grant and unsafe-eval when script-src
or its default is present. A sandbox header, Trusted Types or
require-sri-for disables script for this page. A meta sandbox is
ignored. Unsupported syntax can refuse the page. Other directives do
not supply script permissions.

`Prepared::rules` gives the page's base-uri and form-action lists
beside those of `resources`, matched the same way. Neither falls back
to default-src, and both use the first occurrence in each policy. The
engine applies base-uri itself: to startup requests, script URL
resolution, `baseURI` and what it hands on, also for a base acquired
dynamically. Only the first `base` with an `href` is
judged, once, against the address, without its fragment, that the
document has when that element comes to be the first: at startup, or as
scripts take out, put in or move it or one before it, also in one call
and to the same place. A script can write no `href`, so none changes. A
move in the history leaves the base as it was. The URL judged is what is
handed on, parsed: `Prepared::base` and `ImportRequest::base` give it or none,
where the document's address is the base, and `StoredSession::base` and
`LayoutSource::base` give that address too, or none without a `base`
element. A snapshot keeps the element, so a host takes the base for one
from there and does not read the element's `href`. The host applies
form-action to the initial target and all redirects of a form's
navigation; `Resources::forms` is what it keeps for one that outlives
the page. `Prepared::local_forms` tells of a list of exactly `'self'`.

Under upgrade-insecure-requests `Resources::upgrades` holds, and
`FetchRequest` and `ImportRequest` say so too. The host asks every
`http` address over `https`, each hop, before it judges it
(`Resources::upgraded`), and a link followed only at the page's own
host and port (`Resources::followed`). block-all-mixed-content adds
nothing: no HTTPS page is granted an `http` request.

The host counts the script elements of the markup that do not run by
exception: `PageHost::scripts` gives how many there are (`Step::Found`,
empty ones and those of a `noscript` aside), then each that ran
(`Step::Ran`), and how many still wait for their turn, which only async
ones do once the page has started (`Step::Waiting`). All others do not
run, whichever way the preparation, the gathering or the start ended.
Only the engine that ran an element says so (`Begun`), the same for the
local one and a site's. An element that throws has run; one whose text,
or that of a module it needs, does not compile has not, nor a module
that is not given what it imports.

What is told of the reason is the best known, and a path that ends early
may tell none. The preparation tells it of an element it does not offer
(`PageHost::left_out`, `script::LeftOut`), with its source where that
resolves: forbidden by a policy, external where the page or its source is
not over `https`, or with an attribute not supported here. If such an
element's source is of another origin, that is told instead, except of a
digest a policy forbids; another origin's source that nothing here
refuses is offered, and it is the host that refuses it. The page's own
host over another scheme is not another site's: `LeftOut::away` alone
judges that, for the preparation as for the host. Of a page whose policy
does not read, that is told once.

Of an element offered, `ModuleSource::lost` tells the first reason met
(`script::Loss`) in its source and the modules it needs. The module graph
keeps the reason with the module that failed, and one that needs it fails
through it, so that a second element that names either is told the same
without another request. A refusal for its origin, of the reference or of
a redirect, names that origin.

`Prepared::resources` lets this host load startup sheets, pictures and
fonts (`script::Resources`). It holds each policy's effective lists:
for sheets the first style-src-elem, falling back to style-src then
default-src; for pictures img-src and for fonts font-src, each falling
back to default-src. connect-src has no say in them.
`Resources::admits` judges one URL, and the host asks it for every
hop, telling whether a redirect led there. The host also holds each hop to
HTTPS and public reach. Every policy must allow the URL.

A list is matched as CSP3 has it ("Does url match source list"): the
wildcard; schemes, `http` standing for `https` too; `'self'`, the
page's origin and, for a page over `http`, its `https` one, on the same
port named or on the two schemes' own; and
hosts with an optional scheme, leading `*.` for one label or more,
port or `:*`, and path. A path ending in a slash names all below it,
any other itself alone, percent-decoded piece by piece; after a
redirect paths do not count, so that no answer tells where another
site redirects. An IP address is no domain: the wildcard alone, a
scheme and `'self'` match it, but no host source, `https://*` among
them, except 127.0.0.1 written out. An expression that does not read
as the grammar has it, its path too, a nonce, a hash and any
other keyword match nothing, so nothing unread widens a grant. A
nonce on a link grants no sheet. `Resources::of` a policy that refused
a field allows nothing.

An effective stylesheet directive also disables imports and faces from
inline style elements; `Prepared::inline_style_imports` reports that
narrower permission. These checks apply to requests. Local styling of
the document remains independent of policy.

The header and meta sets each admit at most 32 policies and 256 nonce,
digest or HTTPS origin keys. Header values share 256 KiB of ASCII
input to match the browser response head. Meta values share 64 KiB.
A refusal is sticky and prevents the whole scripting parse from being used.

## Script elements and response types

`script::classify` takes an HTML element and returns a borrowed
description of a classic or module script candidate. It checks the
type, legacy language and paired for/event attributes under HTML's
[script preparation rules](https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element).
It skips nomodule classics and distinguishes a missing src from an
empty one after URL trimming (C0 and space). It records async and the
requested CORS mode. Modules always use CORS. The returned source
reference is unresolved and untrusted. The caller chooses connected
elements in document order and tracks whether each has already
started. `Session::load` admits only its inline classic subset.

`script::check_response` checks a final status and the complete
sequence of response header fields, including repeats. It reuses
td-h1 token and whitespace rules. It refuses statuses other than
200, any Content-Range, malformed field lines, multiple Content-Type
fields, a comma anywhere in that value and an invalid or wildcard
type or subtype. The MIME essence precedes the first semicolon.
The host owns parameter handling and body decoding.

As in td-js/DESIGN.md, "Script execution", image, audio, video and
text/csv never qualify. A classic may have an absent or non-JavaScript
type. Modules and nosniff require a JavaScript MIME essence. As a
conservative restriction, any X-Content-Type-Options field imposes
that requirement, including unknown or conflicting values.

These checks neither fetch nor execute. An embedding that loads
external sources must separately check policy including CSP,
integrity, origin and every redirect, apply the byte limits, check
completeness and decode the body. `script::check_strict_response`
requires a JavaScript type even on classics. td-web uses this check
for scripted pages (td-web/DESIGN.md, "Page scripts").

`Session::prepare_classics` lets a caller explicitly include external
classics in a `Prepared` queue. Meta policy checks precede handoff.
Async, integrity and charset attributes on external scripts exclude
them from this subset. The caller reads the base and next source,
applies its policy and can supply decoded text for the most recent
node once, charged to the parsed tree's budget. Skipping a request
leaves it unanswered. `Prepared::start` consumes the queue in document
order, dispatching an error on each unanswered element and draining
microtasks between entries. `Storage::start` does the same with an
explicit storage grant. Neither entry point installs Fetch.

## Timers and microtasks

`Host::now` for a web session is monotonic milliseconds on one
timeline across tasks. `Session::next_timer_ms` returns an absolute
deadline on that timeline. The caller chooses when to wake the page.
`run_due_timer` runs at most one due timer, with the same slicing,
cancellation and publication rules as a click. A late interval fires
once and rearms from the new time. The caller controls background
throttling and freezing.

FinalizationRegistry cleanup shares the wakeup path. A session
reports an immediate deadline while the engine has a cleanup queue.
Due timers take priority. Otherwise one cleared cell can run as a
separate page task, with the usual host grants, cancellation, error
counting, checkpoint and snapshot rules. Unregistering the last cell
can leave one empty wakeup. A busy or frozen page can delay cleanup
indefinitely.

The private dispatcher owns a binary heap ordered by deadline and
insertion order, and a map from positive timer ids to heap entries.
They live in the traced script heap. A cleared timer releases its
callback and arguments. Both clear functions share the same id space.
The native binding remembers a clock origin and the next deadline.
The queue computes times relative to that origin to retain integer
precision. Timeout and interval delays use signed 32-bit milliseconds
clamped at zero. After five levels of timer nesting, a new delay is at
least four milliseconds. The nesting level stays active across
slices and through the task's microtasks, then resets when the task
ends. Function handlers run with the window as
receiver and the supplied extra arguments. String handlers use the
realm's indirect eval under the host's compile-strings policy.

`queueMicrotask` uses the engine's promise FIFO. The dispatcher holds
the original reaction method and a private fulfilled promise with
an own undefined constructor to bypass page species hooks. Callback
errors count with listener errors and leave subsequent tasks runnable.

The dispatcher schedules animation frames through that same
deadline heap. The first request sets a wakeup 16 ms later. A batch
runs before publication as one task with a shared timestamp from
the same whole-millisecond clock as `performance.now()`, relative to
platform setup. Removing the last callback withdraws the wakeup.
A callback can cancel another in the running batch. A new request
inside one always goes to the next batch. Frame handles are separate
from timer handles. The current scheduler drains microtasks after
the batch and has no display refresh signal. Ordinary timer and
event tasks can still publish independently between frames.

User Timing uses that same clock. `performance.mark` accepts a finite
nonnegative startTime. `performance.measure` takes optional mark names
or a dictionary with start, end and duration. Endpoints can be finite
nonnegative milliseconds or the most recently recorded mark of a given
name. A duration supplies one missing endpoint. Otherwise start defaults
to zero and end to the current clock. Both methods structured-clone
detail before publishing an entry. getEntries, getEntriesByType and
getEntriesByName return fresh arrays in start time order, stable on
ties. clearMarks and clearMeasures drop only entries of their own type,
optionally by name. There are no resource or navigation timing entries.
clearResourceTimings checks its receiver and returns undefined, leaving
the user timing entries intact.

## Navigator and randomness

Pages and dedicated workers read the user agent the host supplies for
requests through `PageHost::user_agent` (empty by default). The language
is the engine's fixed `en-US`. The frozen `languages` list has just that
one entry. `onLine` stays true because the browser has no offline mode.
It makes no connection test and reveals no network state. Only a page
receives the credentials binding.

The page and worker installers expose a subset of the
[ECMA-402](https://tc39.es/ecma402/) date and number formatters.
Both default to `en-US` with Latin digits. Calendar output is
Gregorian in UTC. The date formatter also supports Spanish, using
Spain's day-first order, weekday initials and 24-hour clock by
default. The first supported request selects the calendar locale.
Spanish variants fall back to `es` when they do not match `es-ES`.
The basic language tag check accepts up to 256 entries of up to 255
units each. `supportedLocalesOf` reports English requests for both
formatters and Spanish requests for dates. There is no host locale,
time zone database or external locale data input.

Both constructors work with or without new. Each keeps a private
record in its own realm, captures the intrinsics it needs and
returns a stable bound format function. `formatToParts` uses the
same fields as format and `resolvedOptions` returns a copy. Values and
work use ordinary engine limits. No new native operation is exposed.

`Intl.DateTimeFormat` supports individual date and clock fields,
weekday and month names, dateStyle, timeStyle, the four hour cycles
and up to three fractional second digits. An unsupported time zone
or invalid date throws RangeError. `Intl.NumberFormat` supports
standard and compact decimal, percent and basic currency output,
grouping, sign display, minimum integer digits, and either fraction
or significant digit limits. Compact defaults use the more precise
of zero fraction digits and two significant digits, including for
currencies. It rounds the decimal spelling of a
Number or BigInt, ties away from zero. Other inputs use Number
coercion. Locale extensions, format ranges, full language tag
canonicalization, localized pattern matching, full currency data
and other rounding modes remain outside this subset. The engine's
existing toLocale methods are unchanged.

Both expose the random methods of [Web Crypto](https://www.w3.org/TR/webcrypto-2/).
`crypto.getRandomValues` returns the same integer typed array, including
clamped and BigInt arrays. The binding checks the actual view and its
writable fixed buffer with the realm's captured intrinsics. A non-view
or a detached, immutable or resizable target raises TypeError. Floating
point arrays and DataView raise TypeMismatchError. A request over 65,536
bytes raises QuotaExceededError. An empty view needs no draw.
`crypto.randomUUID` draws 16 bytes for a version 4 UUID only on a
document with a final HTTPS address and in its HTTPS workers. A changed
base cannot grant it. There is no SubtleCrypto.

Only the requested count leaves the heap for a draw. The host checks
the count again, charges work and reserves a fresh reply buffer on the
binding budget. `PageHost::fill_random` must fill the whole slice with
system randomness or refuse. Its default refuses. On refusal the binding
discards the buffer and raises OperationError. It never falls back to
the engine's random words. Only after success does the realm copy the
bytes into the destination view's exact range.

## UTF-8 text

Pages and dedicated workers expose TextEncoder and TextDecoder
without a network or storage grant. Only UTF-8 labels are accepted.
TextEncoder replaces unpaired surrogates and produces a fresh
Uint8Array. encodeInto writes whole scalars to a Uint8Array's visible
range, reporting UTF-16 units read and bytes written. It rejects
immutable or resizable destinations, even after transfer. A detached
fixed buffer has no room and both counts are zero. Each call accepts up to 2^22
UTF-16 units and writes at most 4 MiB, stopping at the smaller of
this limit and the destination size for encodeInto.

TextDecoder accepts fixed ArrayBuffers and views, rejecting detached
or resizable inputs. Each call accepts up to 4 MiB including any
pending bytes. The stream option retains at most three bytes from a
potentially valid incomplete scalar. A non-streaming call flushes
that prefix. By default decoding replaces malformed sequences and
strips one initial BOM per stream. The fatal option throws TypeError
and resets the decoder on malformed input. The ignoreBOM option keeps
the initial BOM. The host measures UTF-8 output before reserving it
and polls for interruption during conversion.

## Binary strings

In page realms, `btoa` encodes code units up to 255 with standard
padded base64. `atob` accepts the standard alphabet with optional
padding, ASCII whitespace and discarded low bits. Invalid input
throws InvalidCharacterError. Both limit input to
4,194,304 UTF-16 code units, charge conversion work and
use the host's budgeted text scratch.

## In-memory Blob and File

The page can construct Blob and File objects from an iterable of
strings, fixed ArrayBuffers, typed arrays, DataViews and other blobs.
This implements the in-memory subset of the
[File API](https://www.w3.org/TR/FileAPI/). There is no chooser access,
filesystem lookup, object URL, stream or synchronous
reader. A File's name and last modification time are metadata only.
The default time comes from the host wall clock.

The constructor converts its arguments before snapshotting buffer
contents. A view contributes only its visible bytes. Detached sources
supply no bytes and resizable sources throw TypeError. Text uses
UTF-8 with replacement for lone surrogates. Native line endings
convert CRLF and CR to LF within each text part. Byte strings stay
unchanged. Type labels fold to ASCII lowercase. A label containing a
character outside printable ASCII becomes empty. A byte slice
returns a Blob with a separate type label.

A private WeakMap keeps the bytes in fixed ArrayBuffers on the script
heap. Two blobs may share a private snapshot. The binding never gives
that buffer to page code. The promise methods text(), arrayBuffer()
and bytes() return a UTF-8 decoding with one leading BOM removed, a
fresh buffer and a fresh Uint8Array respectively. Work runs in the
calling task and promise reactions use the engine's job queue.

Each Blob and File holds at most 4 MiB. Each text part, name or
option string is limited to 4,194,304 UTF-16 units before flattening.
Exceeding a limit throws RangeError. Temporary copies, joins and reads
also spend the script budget and an allocation refusal terminates the
page. UTF-8 decoding first measures the output, including replacement
characters, and retries the scratch reservation after a collection.
Host copy and conversion loops check cancellation and deadlines.

FileReader reads those same in-memory objects with or without a
Fetch grant. The platform installs Blob once and shares its private
accessors with Fetch when enabled. readAsArrayBuffer returns a fresh
copy, readAsBinaryString one code unit per byte, and readAsText the
same UTF-8 decoding as Blob.text(). Encoding labels are converted
but only UTF-8 is supported. readAsDataURL uses the Blob type or
application/octet-stream and padded base64. Conversion reserves the
bounded output on the page budget and polls between chunks.

One read may be active on a reader. Starting another throws an
InvalidStateError. The page task queue delivers loadstart, then a
second task reports progress for a nonempty source and completes the
read with load or error. ProgressEvent carries loaded and total
bytes. abort() removes a queued task, clears the result and fires
abort synchronously for an active read. A terminal event gets a
loadend unless a handler already started another read. Empty reads,
abort, error and their loadend events report zero bytes with
lengthComputable false.

## Document address and link base

The host can call `escaped_fragment` to encode a fragment with
location.hash's byte rules. It returns no name past td-url's byte
limit on input or output. The host checks the complete address too.

`Session::prepare_scripts` and `Session::prepare_module_graph` accept
the host's final fetched URL as the document address. Supply td-url's
canonical HTTP(S) origin, path and query, at most 64 KiB. An
invalid or noncanonical input, credentials or a fragment declines the
session before script collection. The script budget owns the address.
Without a supplied address the following bindings are absent.

The page and window use the same address parser. Fetch, XHR,
WebSocket construction, workers, scripts and module imports take
the address limit from `td_url::BROWSER`. The trusted installers
read the byte limit once through the private binding, to reject
an overlong UTF-16 string before conversion. The host checks the
converted bytes and the serialized result as well. Count a secure
socket address with its `wss:` scheme. Only its internal `https:`
spelling can use the two extra scheme bytes. A transport may have
a smaller wire limit.

The window may record the size of a refused script navigation or
request. When the installer already knows that the UTF-16 length
exceeds the limit, report it in those units and skip conversion.
Otherwise report the rejected UTF-8 byte count, including the origin
when joining a reference. Do not report address text. The notification
returns no page state to a script and grants no additional requests.

Use the caller's memory for the parser. Charge its temporary
strings together, and keep the stored base charged once across shared
handles. Policy copies keep their own charges. Check a borrowed Load
message for a canonical origin and normalized path before dispatch.
A long path leaves the scheme and host checks unchanged.

If parsing or resolving a browser address exhausts storage, stop
preparation or execution with `Termination::OutOfMemory`. This includes
policy and live base selection, navigation and history, and worker
and socket grants. Only a completed base decision may be cached.
An invalid address or a policy refusal keeps its usual behavior.

Classic scripts and modules see the same address on document.URL,
document.documentURI and the Location shared by window and document.
Location exposes the string, origin, protocol, host, hostname,
port, pathname, query and hash. Without the history grant it is
read-only with an empty hash. The document referrer is empty.
Document.domain reads the original hostname. There is no setter or
origin relaxation.

Node.baseURI, including on the document and detached nodes, uses
the current document tree. As for td-web links, take the first HTML
base with href outside foreign subtrees, ignoring detached template
contents. Both the original script queue and the live base getter use
this selection rule. The reference is joined as above, by td-url's
`BROWSER.base`, which reads it as `BROWSER.resolve` does. Without a `base`
element the base is the document address, its fragment included; an
invalid or refused reference, or either input or serialization over
64 KiB, gives that address too, as it was, fragment and all, when
the element came to be the first. An admitted base is given without the
fragment of its reference. Reading the base walks nothing; finding
another first one charges the engine for its steps. The base
does not change the fetched address, the fixed script queue, or any
authority over storage, cookies and network requests.

## Same-document history

PageHost can grant history at startup on a GET document with a
canonical address and supply an optional initial fragment without
the leading #. The raw fragment and the final serialization including the escaped
fragment must fit 64 KiB in UTF-8 or the initial fragment is
ignored. The opt-in survives with the live session only. No entry
grants an ability to navigate to a different document or reveals a
previous visit.

A live session holds up to 64 entries and their private state
graphs. Push drops forward entries and evicts the oldest at capacity.
Replacement keeps the current entry number. The host can inspect
the current URL, back and forward counts, revision (all changes),
entry number, push count and whether the entry is a fragment
navigation. The entry number starts at zero and each push takes
the next number. The initial module graph keeps its original URLs.

`pushState` and `replaceState` copy the supplied data as in “Cloning
data” and expose a separate copy as history.state. Omitted, null
and empty URLs retain the current address. Other URLs resolve
against baseURI and must serialize to the same origin. Violations
throw SecurityError. Successful writes update
Location and document.URL immediately without dispatching events.

`back`, `forward`, nonzero `go` and setting location.hash enqueue
up to 64 requests. A due timer turn services one, even if its
destination no longer exists. The host may also call traverse or
fragment directly between turns. Traversals restore a fresh copy of
the entry state and dispatch a trusted popstate on window. A fragment
navigation creates a null-state entry. A changed fragment in either
operation dispatches hashchange with oldURL and newURL. Both events
use Event with read-only data fields. There is no automatic
cross-document traversal, persistent state or scrollRestoration API.

## Script navigation

Only a session with the GET history grant also has Location methods
and writable href, window.location and document.location. The three
assignments act like `assign`. For `assign` and `replace`, the binding
resolves a reference against the judged base at the time of the call.
Without a base element it takes the current document URL. Reject
credentials, other schemes and invalid references with TypeError. Both
the input and the canonical HTTP(S) address including its escaped
fragment must fit 64 KiB in UTF-8. `reload` takes the current document
URL including its fragment, ignoring any base or argument.

A non-reload destination with a fragment and the same fetch URL
stays local. A due turn pushes a null-state entry for an assignment
or replaces the current one in place for `replace`. The latter retains
the entry number and forward entries. A different fragment dispatches
hashchange without popstate. An unchanged destination does nothing.

A successful Location request supersedes queued history motions and
any earlier navigation request. A subsequent history write, nonzero
traversal request or hash assignment cancels that pending Location
request. The host drains `StoredSession::take_navigation` after startup
and each completed task. It gets at most one untrusted request with
a canonical URL and an assign, replace or reload disposition. A
stopped or suspended session publishes none. The host decides whether
to start a GET and applies the browser's navigation rules to it and
its redirects. No request reads the tab's other visits or authorizes
any network operation in the page engine.

## URLs and query parameters

Each page has URL and URLSearchParams. Parsing grants no access to
the document address, storage or network. Callers supply an explicit
base to resolve relative references. URL construction, href assignment,
URL.parse and URL.canParse use td-url's browser rules with an explicit
HTTP(S) scheme and two slashes for absolute addresses. The host is
ASCII, with the final dot removed. Credentials, other schemes and
empty ports are refused. Each input and the complete serialization,
including any fragment, fit the browser's 64 KiB limit. URL.parse
returns null on refusal, URL.canParse returns false and construction
or href assignment throws TypeError. Invalid component writes and
credential setters leave the URL alone.

A URL and its stable searchParams object share one private state.
Query pairs stay ordered with duplicates. Iteration follows the live
list through edits to either object. A pair mutation publishes a
fresh form-encoded query and list together, throwing RangeError on
overflow. A standalone URLSearchParams also accepts a string, a
sequence of pairs or a record. Form decoding treats plus as space,
keeps malformed percent escapes and replaces invalid UTF-8. Form
encoding uses td-url's UTF-8 form serializer. Before flattening an
input string, the constructor caps its length at 1,048,576 UTF-16
units. Individual names and values are capped at 65,536 UTF-16 units.
Each form encoder or decoder call accepts up to 64 KiB of UTF-8
input. Exceeding any of these limits throws RangeError.

The script budget covers pair lists, wrappers, string conversions
and output buffers. Only the bounded call into td-url uses its
existing temporary parser storage. No parser object survives a call.

## WebSocket host interface

A prepared HTTPS page without a response or meta policy can be
granted a WebSocket outbox with `enable_sockets`. It requires a
Fetch grant as well. td-web enables the outbox only for admitted
scripted pages and owns the transport (td-web/DESIGN.md §10,
"Page scripts"). The binding opens no network connection itself.
Socket workers consume no Fetch slot.

The constructor takes one URL and no protocols. Relative references
use the current base. Only WSS and its HTTPS spelling with the
document's origin and no fragment qualify. Trim leading and trailing
ASCII controls and spaces. The input and its HTTPS spelling must
each fit the URL limit. A session admits four live channels
(`MAX_SOCKETS`). Each queues 32 whole messages totaling at most 1 MiB,
plus a close with at most 123 bytes of UTF-8 reason. Validate the code
and reason even when closing. Omission of the status code queues
a bodyless close. A send requires OPEN
and copies text, a fixed buffer source or Blob. Exceeding an outbox
limit throws RangeError. bufferedAmount counts bytes waiting for
the host, dropping to zero on closure.

`take_socket` hands out one canonical URL and a ticket. Any real
host must enforce the page's origin, public reach, blocking, TLS,
the opening handshake and independent deadlines and concurrency
limits before connecting. There is no permission for redirects,
cookies, subprotocols or extensions. Use `take_socket_write` only
when ready to transmit. Service cancellation and closing even while
opening. Stop when the ticket is cancelled.

`deliver_socket` takes one whole event per task. Text is UTF-8,
binary data becomes a Blob or ArrayBuffer according to binaryType.
A message over 1 MiB or an invalid close fails the connection.
Failure emits error followed by close with 1006. Messages after a
local close and late or foreign tickets do nothing. Storage grants
are rechecked before events run. Ending the session cancels all
tickets.

## Asynchronous Fetch

`Session::load_with_fetch`, `Prepared::start_with_fetch` and
`Storage::start_with_fetch` install `fetch`. They grant a queue on a caller-supplied budget,
with at most four pending requests including handed-off requests.
The combined grant revalidates the storage identity before running
each completion task. There is no socket, network client or
authority to apply credentials in this crate.

`take_fetch` hands the caller one owned request. Its URL reference
is untrusted, possibly relative. The host resolves it against the
document's URL, rejects invalid URLs, userinfo and non-HTTP(S) schemes,
and enforces td-js/DESIGN.md "Fetch" before every hop. This includes
CSP and mixed content, CORS, preflight, redirects, network reach,
cookie restrictions, no referrer, request blocking, the window-wide
slot limit and the 30-second hop deadline. A same-origin-only request
must fail on leaving the origin. A request with redirect mode error
must fail before following any redirect. The host returns network
error for denial or timeout. td-web grants all seven methods over public HTTPS
with CORS and preflight (§10 of td-web/DESIGN.md). Any enforced
policy pins the queue to same-origin mode, including for XHR.

Request inputs support a URL string or a Request, the seven script methods,
credentials capped at same-origin, cors or same-origin mode, follow
or error redirects, headers and AbortSignal. Unsupported methods
and integrity options reject. The reference is bounded to
64 KiB and the upload to 1 MiB. A full queue or a refused request
allocation rejects too.
Only uppercase PATCH is supported for that method.

`new Request` resolves against the document URL and snapshots
its upload. A Request carries method, credentials, redirect mode,
request mode and a signal. Copies share the abort signal and keep
independent body cursors. Constructing or fetching from a Request
transfers its unconsumed body unless a replacement is supplied.
A locked or used body cannot be transferred or cloned. Request
body reads follow Response below, except that the signal cancels
network work and the resulting response body. Reading the original
local upload does not depend on its signal.

Headers accepts a record or a sequence of pairs. Its private list
folds names to lower case, joins repeated fields and iterates in
name order. Request and Response snapshot their initial headers
and clone the list independently. Request drops [forbidden
names](https://fetch.spec.whatwg.org/#forbidden-request-header)
and user-agent. Neither cookie-setting field is visible. Network
reply lists are immutable. The host receives untrusted name:value
lines and validates even the fields the binding would refuse.
A request has at most 64 fields including the host's. Each line
fits 8192 bytes with framing. Only the host's single Cookie can
exceed that bound, with a value up to 48 KiB (td-web/DESIGN.md §6).

`new Response` accepts a body up to 4 MiB of the same kinds as
an upload, a status from 200 to 599 and status text. Status 204,
205 and 304 forbid a body. No transport capability is involved.
Network replies have an empty status text. A received Content-Type
supplies the media type for blob().

An upload can be a UTF-8 string, a fixed buffer source, a Blob,
a File, URLSearchParams or FormData. The queue copies the bytes before
returning to page code. Fetch, XMLHttpRequest and the two author
constructors serialize URLSearchParams from its private pair list
in order, preserving duplicates, with the media label
application/x-www-form-urlencoded;charset=UTF-8. The body limit
applies to the encoded bytes. The private URL serializer checks it
as each encoded pair is added, before concatenating it.
A view contributes only its visible bytes, with the same detached
and resizable rules as Blob. Strings carry text/plain;charset=UTF-8,
buffers have no type and a Blob supplies its nonempty type label
up to 2048 bytes. A longer label rejects. File names and times stay
private. The host treats this label as untrusted input and must
apply its request policy before using it. The browser requires a preflight grant for a
cross-origin upload with a type outside its simple request subset.

The Fetch grant exposes FormData and FormDataEvent. Keep an ordered
list with duplicates. A form snapshot uses the HTML control owner and
disabled rules. Include named public text, search and checked checkbox
inputs and the requested submitter. Submit buttons use their value.
A submit input's value attribute is private so its entry is empty.
Fire formdata once with a freshly constructed event, then copy the
result. Reject recursive construction on that form. Leave out private
fields, including passwords, and controls without a public value
binding. File controls contribute the same empty file whether or
not a file was picked or a script assigned a synthetic list. Neither
private bytes nor names enter script. Manual append and set can use
script-created Blob and File data.

Fetch, Request, Response and XHR serialize FormData on entry as
[multipart form data](https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#multipart-form-data).
Use UTF-8, CR LF for text and control name line breaks, and percent
escapes for CR, LF and quotes in part names and filenames. Take file
bytes, names and types only from private Blob state. Bound the entire
encoded snapshot including framing by the receiving API's body limit.
Count all occurrences of the boundary in the encoded bytes before
accepting a body. Try at most eight tokens, then reject. Refuse an
oversized or ambiguous form before handing its bytes to the host.

The host checks `ticket.cancelled()` to stop work on abort, page
termination or session destruction. It returns a policy-filtered
answer via `deliver_reply`. Tickets match by allocation
identity. Aborted, stale, duplicate and foreign answers cannot settle
a promise. A completion is its own sliced task and drains microtasks.
Script abort rejects with the signal reason, host abort with
AbortError. The signal is an EventTarget. Script abort emits
one synchronous abort event after cancelling all matching tickets.

[AbortSignal.timeout](https://dom.spec.whatwg.org/#dom-abortsignal-timeout)
converts milliseconds as a [range-checked unsigned long long](https://webidl.spec.whatwg.org/#abstract-opdef-converttoint).
A private task on the session timer heap expires the signal even for
a zero delay. It has no public timer handle or signed 32-bit delay
conversion. Expiry follows the controller cancellation path with one
TimeoutError DOMException shared by the signal and rejected requests.
Host deadlines and the request limit still apply.

The same grant exposes asynchronous XMLHttpRequest. open admits
the same methods. Following [the XHR standard](https://xhr.spec.whatwg.org/#the-open()-method),
it rejects malformed method tokens with SyntaxError and forbidden
methods with SecurityError. Synchronous requests raise InvalidAccessError
and URLs over 65,536 code units raise SyntaxError. Other unsupported
methods raise TypeError. send queues a ticket and ignores GET/HEAD bodies.
Other methods take the same body types as Fetch. Queue and body
refusals dispatch error on a later task. A new open cancels
the previous ticket. Completion dispatches readystatechange for
headers, loading and done in the same task on a whole response.
Success including HTTP errors emits load, network failure emits
error and cancellation emits abort. Each ends with loadend unless
a handler resets or reopens the object. The object exposes status,
responseURL, responseText and text, JSON, arraybuffer or Blob
responses. Invalid JSON returns null. There are no synchronous
requests, progress, timeouts, upload listeners, cross-origin
credentials or document responses. setRequestHeader appends to
the request list between open and send. getResponseHeader and
getAllResponseHeaders read the filtered response list from
HEADERS_RECEIVED. A new open clears both lists.

The host supplies the final URL (at most 64 KiB), HTTP status,
redirect flag, filtered header lines and body bytes after transport
decoding. No raw headers cross the boundary. A reply and the request's retained
upload together have at most 4 MiB. The host enforces the wire
and decoded size limits before delivery. An HTTP error status
resolves normally. Network errors reject with TypeError.

A Response exposes url, status, ok, redirected, headers, clone, bodyUsed and
one-shot body reads. Clones share private bytes. A read releases
that response's reference even on invalid JSON. HEAD and null-body
statuses give repeatable empty reads. text() and json() decode as
UTF-8 with replacement and strip one leading BOM. arrayBuffer() and
bytes() give fresh mutable copies. blob() shares the private snapshot
with a Blob, using the Content-Type header when available.

Response.body exposes a ReadableStream. HEAD and null-body
responses expose null.
The default reader and async iteration yield fresh Uint8Array chunks
of at most 64 KiB. Chunks are copied inside the realm. Reader locks
exclude other readers, whole-body reads and cloning. Cloning locks the
old stream and creates two independent cursors on the immutable bytes.
Reading or cancelling marks the body used. Releasing an unread reader
does not. Iteration releases its lock on completion, error and early
return, cancelling on early return unless preventCancel was requested.
Aborting the Fetch signal rejects pending reader.closed promises and
subsequent reads of open bodies with its reason.

A Fetch GET may take a live reply. Only a host-filtered head starts
a stream. Each outstanding body read marks demand on the ticket.
The host checks `wants_chunk()` before handing over up to 64 KiB.
The queue accepts one frame per pull and enforces the cumulative
4 MiB limit. An empty frame ends the response. Before any data it
may arrive without a pull, closing every branch of an empty stream
and releasing its slot even if only the status is used. A transport failure
after the head errors the stream and pending reads. Each task
rechecks its grant before resuming the script.

Clones keep independent cursors over shared immutable frames. A
waiting branch can advance the producer. The slowest branch can
retain at most one capped body. Releasing a reader rejects its
waiters while preserving the pending frame for the next reader.
Cancelling the last branch or aborting cancels the ticket. Whole
body reads collect the frames before decoding. XHR still takes a
complete response. BYOB readers, piping and user-created streams
remain to come.

## Document cookies

Only a caller that opts in with `Prepared::enable_document_cookie`
gets the `document.cookie` accessor. It checks a Document receiver
and converts assignments to strings before invoking the private
host binding. The operation name is `cookie`, with a second argument
of 0 for a read or 1 for a write followed by the value. Each task
must supply the same grant through its host. The storage wrapper
forwards this operation without touching either storage area.
The browser owns the document URL, jar, size limits, non-HTTP
filtering and private-window policy (td-web/DESIGN.md §6, "Cookies").

## Web Storage

Ordinary pages and sessions have no storage globals. For a storage
grant the host creates a `Storage` backend on a separate bounded
budget for the run. Each private window gets a fresh backend which
the host drops when the window leaves private mode. The host calls
`Storage::load` with the canonical HTTP(S) origin from the admitted
URL and a unique live tab id. The caller owns URL normalization,
origin policy and the distinction between windows. A document
without this grant uses the ordinary load path. Document admission
precedes allocation of any grant or origin entry.

A `StoredSession` retains a token for its origin and tab. Each task
borrows the original backend exclusively, matching the token by
identity. `close_tab` revokes the tab's tokens across origins and
forgets its session data before the id can be reused. Local data
survives. A revoked grant or substituted backend stops the session.
`clear_origin` forgets the matching serialized origin's local data,
databases and all tabs' session data, keeping live grants valid.
`clear` forgets all data and keeps grants valid for live pages. The
browser's clear-data operation clears each backend with its cookies
(td-web/DESIGN.md §6, "Storage").

A private setup closure gives each area a stable Storage object. It
supports length, key, getItem, setItem, removeItem, clear and named
property access. Prototype members mask named getters. Keys keep
insertion order through value replacement. Storage events and full
Web IDL descriptor semantics remain to come.

Keys and values are budgeted UTF-16 arrays, preserving lone
surrogates. Local, session and IndexedDB data of one origin together
have 5 MiB of code units counted in bytes. Metadata and temporary
copies count against the host budget too. Empty tables release their
buffers. At one-quarter occupancy after removal a table tries to
shrink to its live size, keeping its current buffer if the budget
cannot fit both during the move. The backend prepares a
replacement before it changes the old value or quota. A refused
write throws QuotaExceededError. Host cancellation
and script allocation failure still terminate execution.

## IndexedDB

The same grant gives the page an `indexedDB` factory.
A third area holds a database snapshot per name. It follows the local
area's origin rules, and has a bound of its own: the image below.
Calls on localStorage or sessionStorage cannot see or clear it.
The host's clear operation forgets all three areas. Each upgrade
or creation takes a fresh generation number from that origin.
The number survives clear for the lifetime of outstanding grants.
A stale connection's next transaction aborts with InvalidStateError,
even after deletion and recreation at the same version.

Each open, deletion or ordinary transaction runs as a private timer
task in creation order. The storage grant is exclusive for this
whole task. A transaction reads the latest snapshot, applies its
requests in order and replaces the snapshot only on commit.
An upgrade transaction belongs to its open task. Requests can be
queued when creating the transaction and by synchronous listeners
until the request queue drains. Completion or abort precedes the
next microtask checkpoint. An explicit abort, an uncaught listener
exception while processing requests, an uncancelled request error
or refusal of the replacement discards all changes. A stopped task
leaves only commits already made. A live connection keeps its
schema and generation. A later transaction must read its data anew.

Support covers open, deleteDatabase, cmp, object store creation
and deletion during upgradeneeded, readonly and readwrite
transactions, commit, abort, close, get, getKey, getAll, getAllKeys,
count, add, put, delete and clear. Requests, transactions and
connections are EventTargets. Error events are cancelable at the
request. Version events expose oldVersion and newVersion. Keys are
numbers other than NaN or strings. A store can use separate keys
or a single named field and optional auto-increment. Values use the
worker graph codec described below. Reads return fresh copies.

A database holds up to 64 stores. A transaction reads and a commit
writes a whole database in the page's own script memory, so its bounds
are those a page of 32 MiB meets with room beside them; past any of
them a call throws or a commit aborts with QuotaExceededError, and the
page goes on. The serialized snapshot, every key and encoded value in
it, has at most 2,097,152 UTF-16 units; so have the keys and values of
what one transaction writes, while they wait. A database has at most
16,384 rows, each more than a kilobyte there however short: 26,000 of
20 characters filled a page that did nothing else, and more text than
the bound was refused before it did. One value has at most 32,768
values within it. At most 4,096 requests wait in one transaction; those
done do not count, so a cursor may walk any number of rows. The host is
told of a refusal for what one origin may keep (`Databases::full`), and
the browser says so.

A snapshot is a JSON list of the format 2, the version, the generation
and the stores: of each its name, key path, whether it counts keys, the
next key, the keys in order and the encoded values beside them. A list of
1 or -1 stands for an infinite key. A snapshot of another shape is the
graph of an earlier td-web (a number for a later format, refused as
UnknownError and kept): it is read, and the next commit writes it in
this one. Rows are sought by halving. IDBKeyRange restricts reads,
counts, deletion and
object-store cursors. Value and key cursors visit primary keys in
either direction. An advance or continuation reuses the request.
Seek from the prior key after
each queued update or deletion, so shifts in row positions do not
skip or repeat records. Value cursor writes use the existing
transaction and require the original primary key. Indexes, compound keys, blocking
other connections on upgrade, error bubbling, a separate task for
each request are outside this subset.

The host can grant a `Databases` store uniformly for the backend.
Without it, database data lasts as long as local storage. The
browser supplies the origin. Restore an image on first admission
of the origin. A malformed envelope refuses admission. Before a
mutation, reserve storage for the change and serialize its proposed
result. Only a successful atomic host write publishes that change.
Removing the final database removes the image. Outstanding grants
keep the generation counter even then.

What the host keeps is held here for speed. Past half of the storage
budget, the databases of every origin but the running one are let go, and
restored when next used; what no tab has open goes with its last tab.
`Storage::open` names the origins tabs have open: of each tab, that of the
latest page started in it.

An image contains ASCII IDB1, the origin's u64 generation counter
below 2^53 and one to 4,096 pairs of database name and opaque graph.
Names are unique. Each field is a u32 count of UTF-16 units followed
by those units. All integers are little endian. The entire image
is at most 8 MiB (`DATABASE_BYTES`): each commit writes it whole. A
commit past it aborts with QuotaExceededError, with a host store or
without. Host quotas can be smaller.

## Cloning data

`structuredClone` copies primitive values other than symbols, plain
records with Object.prototype or null prototype, arrays, dates,
strong maps and sets, mutable fixed ArrayBuffers and their views.
The copy preserves holes, cycles, shared buffers and repeated
references. Record fields use own enumerable string keys and fresh
data descriptors. A getter can throw. A map or set snapshots its
members before walking them. An explicit work list bounds traversal
to 65,536 value visits and collection entries together, under the
ordinary script budget. The native brand check never invokes a proxy.

The transfer option accepts up to 4,096 distinct mutable fixed
ArrayBuffers. After getters have run, recheck the entire list, copy
the final bytes of reachable transfers and detach all listed sources,
including unreferenced ones. Transfers preserve observable ownership
by copying within the ordinary allocation and execution limits.

Functions, proxies, registered DOM nodes and tree walkers, other
unsupported classes, invalid transfer entries and excess visits raise
DataCloneError.
An ordinary wrapper from another installer whose prototype
was replaced with Object.prototype or null may copy as a record.
Only enumerable fields copy, never its private state. Dropping
the last copy releases its graph to ordinary GC.

## Dedicated workers

`Prepared::enable_workers` grants a closed catalog of one to eight
classic scripts, at most 512 KiB of UTF-8 source together. The
embedding admits the bytes, origin, script type, encoding and policy
before granting the catalog. Each address must be canonical HTTPS
on the document origin. A document without an address, any supplied
CSP or a meta policy, ambiguous duplicate addresses and a second
grant are refused. Worker policy directives are unsupported.

With the grant, `new Worker(url)` resolves against the live base and
requires an exact catalog match. A refused address throws SecurityError. A
module worker or invalid options dictionary throws TypeError.
Only the classic type is accepted. The page may start four workers
over its lifetime. Each runs in a fresh td-js engine with an 8 MiB
child budget of the script budget, and its own hash key, globals,
heap, GC, jobs and fuel. Catalog and queues share the page budget.
The worker receives self, onmessage, postMessage, close, navigator,
crypto, Intl, TextEncoder and TextDecoder on top of ECMAScript with string
compilation disabled.
It has no DOM, fetch,
storage, imports, timer or nested worker bindings. It sees the host
clocks and random bits with the usual clock resolution and UTC dates.

`Session` and `StoredSession` expose `worker_pending` and
`run_worker_slice`. The caller interleaves these turns with input,
timers and other work on the content thread. A turn selects the
next runnable slot round-robin and delivers one queued reply as an
ordinary page task or runs one 50,000-unit worker slice. Outbound
messages can be delivered between slices. A worker drains jobs for
one task before taking its next message. Each worker slice, including
the first one's setup, reports Started and Finished as a separate
content-thread interval. Native callbacks and compilation have the
engine's usual limits on suspension. A deadline or host cancellation
stops the session and drops all workers. The host must support stop
checks within a running slice.

Worker is an EventTarget with onmessage and onerror. Page listeners
receive trusted Events with a read-only data field for messages.
The worker's onmessage receives a record with type, target and data.
There are no MessagePorts. Each postMessage snapshots primitives
except symbols, plain records, arrays, fixed mutable ArrayBuffers
and views. Either an iterable list or a transfer option moves buffers
as in structuredClone. Detach only after queue admission. The worker
codec uses one UTF-16 code unit per byte before JSON escaping, with
each view naming its buffer by graph index. IndexedDB still uses the
record and array subset. Each postMessage
preserves cycles, aliases, sparse indices and own enumerable string
fields as in “Cloning data”. Only a private JSON representation of
this graph crosses the heap boundary. The encoder limits visits to
4,096 and strings, bytes and keys together to 262,144 UTF-16 units. Each
direction holds at most 32 FIFO messages and 1 MiB per worker,
at most 256 KiB per encoded message. Unsupported data and transfers
throw DataCloneError. Queue and wire limits throw RangeError.

`terminate()` discards the realm and queues immediately. Worker
`close()` ends execution immediately and preserves pending replies.
An uncaught worker exception or worker allocation failure ends that
worker with a generic error event after earlier replies. No source,
stack or exception value crosses the boundary. Close or error delivery
releases the page's strong reference to the Worker object. A page
allocation failure retains the ordinary session termination rules.

### On-demand worker sources

An embedding with an active external module loader can call
`Prepared::enable_worker_requests` instead of supplying a fixed
catalog. It has the same HTTPS and policy restrictions. Each new
worker now requires a canonical same-origin address without a
fragment and queues one request for a verified classic source. A
pending worker accepts messages but is unscheduled until its source
arrives. An unsupported address still throws SecurityError.

`Session` and `StoredSession` lend a `WorkerRequest` through
`take_worker` only after charging the page's remaining external
source allowance. If an import holds this allowance, wait for the
graph to return. Recheck runnable workers after taking a request
because quota refusal queues an error. The caller checks
`cancelled()` before sending and on return. It must verify the
response, origin, policy, MIME and decoding and return at most
`MAX_WORKER_SOURCE` (128 KiB) of UTF-8 via `deliver_worker`.
Refusal takes None. Delivery accepts the owning session's pending
request once and never runs script. Oversize responses or refusals
queue a generic error. Termination invalidates outstanding requests.

## The binding

Pages and dedicated workers install [DOMException](https://webidl.spec.whatwg.org/#idl-DOMException)
before author code. Its prototype inherits from Error.prototype.
Each instance keeps name, message and legacy code in private state
charged to that realm. Unmapped names have code zero. There is no
special serialization of exception objects or stack capture.

Platform failures with DOM names throw or reject with that realm's
DOMException. This includes [invalid selectors and class tokens](https://dom.spec.whatwg.org/).
Empty tokens raise SyntaxError and tokens containing ASCII whitespace
raise InvalidCharacterError on a write. Native node edits and HTML
writes return a fixed exception name in place of their usual non-text
result. This survives site isolation without exposing host diagnostics
or interpreting errors thrown by page code. Invalid receivers, argument
types and unsupported policy inputs still raise TypeError. Ordinary
JavaScript exceptions, including JSON parse errors, pass through.

Only fixed setup programs, compiled before page code, receive the
private host binding. Their closures retain the dispatcher,
wrapper cache, listener lists, receiver checks and the built-ins it
uses. The engine roots the dispatcher across tasks. The DOM operations
take primitives and perform no script conversions. Only the private
collection pass takes its own WeakMap and Set. Strings entering
td-html replace each unpaired surrogate with U+FFFD. Work on strings,
tree walks and mutable document operations is charged to the engine.
Storage for the live tree, script sources, heap and binding tables
comes from the same script budget.

Node wrappers are cached by slot in the setup closure. Document and
element identities are registered from the parse. Newly created nodes
and nodes reached through navigation also enter the binding table.
A host operation resolves a slot through that table and checks the
stored generation against the live tree. An exposed node keeps its
slot while reachable, even after detachment. Replacing a sole text
child through textContent can reuse or free it immediately only
while no wrapper has exposed its identity.

The caller targets a click with the snapshot's full NodeId.
A text hit goes to its nearest element, a stale or detached hit to
the document. The binding exposes window, document, body, lookup
by id, parentElement, textContent, className and a live classList
with value, contains, add, remove, toggle, replace, length and item.
Indexed token reads use a saved ordered set. Replacing with an existing
token keeps the earlier position. Values go through the class attribute.
Document.documentElement follows the first element child of the root.
Document.head is the first HTML head child of the html element.
[Document.title](https://html.spec.whatwg.org/multipage/dom.html#document.title)
reads the first HTML title in tree order, joining direct text children
and collapsing ASCII whitespace. Assigning replaces its children
through the usual observable edits or appends a new title to head.
When the document element is an SVG svg, use its first SVG title
child and create one at the start when needed. The window retains
its own title selection, length and display filtering rules.

Element also exposes getAttribute, getAttributeNames, hasAttribute,
setAttribute, removeAttribute and toggleAttribute. HTML elements
fold ASCII name case. Reads cover non-namespaced attributes except
nonces and value on inputs outside the public control set below.
On SVG elements they also cover the unprefixed xmlns declaration.
Setting a qualified name may retain that declaration's parsed namespace.
Prefixed namespace declarations and XLink attributes remain hidden.
The same visibility rules apply to the live attributes NamedNodeMap.
It offers length, item, indexed and named reads, getNamedItem and
iteration. Attr entries expose name, ownerElement and a live value.
A value assignment follows setAttribute. These entries are views of
attached attributes. They do not model detached Attr nodes or offer
setNamedItem. They never read a control's live value.

An overlong name cannot be stored, so reads report absence and
removal is a no-op. Setting or toggling it throws RangeError.
HTML mutations store inert names, including unknown attributes, label
for, button type, button and public input name, alt and tabindex.
Handler attributes store text and never install or invoke functions.
An edit checks the UTF-8 name (1,024 bytes) and value (1 MiB) before
changing the tree. Each refusal names the exceeded field in RangeError.
The script budget pays for the stored attributes, even beyond a
start tag's 256. Reads and edits charge for the names they compare.
Foreign elements retain their narrower set of id, class, style, title,
hidden, lang, dir, role, v-cloak, data-* and aria-* and the SVG
attributes below. HTML buttons and public inputs also reflect the
boolean disabled attribute and admit its mutation. Host clicks on a
disabled button or input, including its descendants, are suppressed.
HTMLDetailsElement reflects the boolean open attribute and accepts
its mutation. For a browser activation, Session::disclose checks an
attached HTML details identity, toggles the attribute through the
ordinary observable edit path and dispatches a trusted non-bubbling
toggle event in that task. Script writes alone emit no toggle event.
HTMLScriptElement reflects src, type, async, defer, integrity and
crossOrigin. These edits leave the frozen parser queue alone. A
script made by createElement starts with async forced on until the
page sets the property or adds the attribute. When such an element
first has a classified external source on insertion into a connected
tree or on setting src there, report it once to the host.
Without site permission or a usable URL, schedule a trusted
non-bubbling error on the deadline heap and make no request.

With the site trial and import queue active the host independently
checks creation, connection and the one start per node. Slot reuse
does not transfer eligibility. At that point freeze the URL against
the judged live base, kind, integrity and CORS mode. No nonce is
inherited. Parser scripts, fragment markup, clones and imported
nodes never qualify. Generated inline text remains inert because
the binding cannot reenter the engine. The host retains the
original targets through detachment and collection, even while
a worker owns the graph. Serve these elements in insertion order
after parser async scripts, through the same worker, checks and
resource events. No second document load event follows.

At the [start of a classic](https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-element)
set `document.currentScript` to null if the element's root is a
shadow root, otherwise to the original element, even if detached.
Moving it during evaluation leaves the choice unchanged. It is null
in modules, promise jobs, resource events and later tasks. The site engine
checks for promise jobs before relaying the getter, and the local
engine makes the same check. The binding grants no other authority.

HTMLAnchorElement reflects href, target and rel. The href getter
and string conversion resolve against the live judged base, falling
back to the attribute text for an unsupported reference or absent
base. A missing href reads as the empty string. No edit fetches or
follows a reference. The HTML tree keeps the edit for the browser's
navigation decision, even when the address goes back to its old value.
Moving or replacing the governing base marks all links as edited.

HTMLMetaElement reads httpEquiv and reflects name and content.
Those two attributes can change only on ordinary metadata. The
host preserves declarations with http-equiv or charset and forbids
changes to or from referrer and viewport names. HTMLLinkElement
reads rel and crossOrigin and resolves href like an anchor. An icon
link can change href, with up to 128 bytes of rel and no tokens
beyond icon, alternate and shortcut. Picture admission still checks
the published tree and every icon request.

On a parentless HTML link without href or rel a script may set rel to
stylesheet. On a parentless stylesheet link it may fill an absent href
and an absent crossorigin (anonymous or empty). These edits cannot
replace a value, change integrity, add credentials or initiate a fetch.
The browser checks the resulting snapshot and each request.

The exclusions in `dom/nodes.rs` and `dom/markup.rs` throw TypeError.
They cover resource and routing attributes, nonces and policy inputs.
Except for initializing a range input below, input type, autocomplete,
private input names and input value attributes stay fixed through this API. So does inputmode on inputs and textareas,
which td-web checks before offering to draft text.
Writes and toggles check the DOM Standard's
[attribute name syntax](https://dom.spec.whatwg.org/#valid-attribute-local-name).

HTMLElement reflects title, lang, dir, hidden and tabIndex through
these same edits. tabIndex reads a signed decimal prefix in range,
defaulting to zero for links with href, non-hidden inputs, buttons,
selects, textareas, frames, summaries and objects and to −1 otherwise.
HTMLLabelElement reflects htmlFor as for. HTMLImageElement and
HTMLInputElement reflect alt. HTMLImageElement also reflects src
and srcset, and HTMLSourceElement reflects srcset. The src getter
joins the reference against the live judged base as for anchor href.
Source sets keep the attribute text. Only these HTML elements admit
the corresponding image attribute edits. They change the document
only. The browser selects the picture from the published tree and
applies its normal request policy. Creating a detached picture does
not request anything. The HTML fragment restrictions still apply.
Read dir as a lower-case known direction or an empty string.
The hidden getter reports false, true or `until-found`. That state
stays hidden during page searches. Element also reflects role and
the ariaLabel, ariaLive, ariaExpanded, ariaPressed, ariaHidden,
ariaSelected, ariaDisabled, ariaChecked, ariaCurrent and ariaBusy
strings. Null removes these nullable attributes.

Element.insertAdjacentElement moves an existing element with the
same tree and observation rules as insertBefore. insertAdjacentText
creates a literal text node. As for insertAdjacentHTML, accept the
four positions case-insensitively. An outside insertion with no
parent does nothing and insertAdjacentElement then returns null.

Each Element has a stable live style object. Its
[CSSStyleDeclaration](https://www.w3.org/TR/cssom-1/#the-cssstyledeclaration-interface)
subset exposes cssText, length, indexed names, item, getPropertyValue,
getPropertyPriority, setProperty, removeProperty and a null parentRule.
Assignment to style forwards to cssText. Supported td-css names expose
dashed and camelCase properties, including cssFloat for float. The
binding handles these names through a proxy, without individual IDL
descriptors on the prototype. Custom properties use the methods.
The style retains its owner through detachment.

Reads parse the current non-namespaced attribute after argument
conversion. They leave the raw text intact. A successful write commits
one attribute edit including the ordinary mutation record. Removing
the last property leaves an empty attribute. Unknown declarations
and malformed values drop out of cssText. Setting an invalid property
or priority leaves the attribute unchanged. td-css/DESIGN.md §6
defines specified value serialization, duplicate handling and the
named shorthand limitation. See also “Computed style” below.
Style reads cannot see the contents of other attributes or live
control values. URLs have the embedded CSS restrictions below.

Each native operation uses the page budget, charges by input bytes,
declaration count and output size, and checks cancellation around the
bounded synchronous parse. CSS limits and the document attribute limit
on publication raise RangeError. Overlong property names cannot match.

Each Element has one live dataset. Its proxy maps ASCII capitals to
dash sequences and back following the
[HTML dataset algorithms](https://html.spec.whatwg.org/multipage/dom.html#domstringmap).
The map retains the element and exposes names in attribute order,
including names that shadow the prototype. Symbol properties stay
on the map. Invalid keys with a dash before a lowercase letter
raise SyntaxError on assignment. The [Web IDL named setter](https://webidl.spec.whatwg.org/#legacy-platform-object-defineownproperty)
takes the data value and does not persist descriptor flags.
The proxy rejects an explicit non-configurable definition because
the live attributes can be removed. The binding uses the same tree
and mutation limits as classList and id.

The window exposes self and the node interface constructors for
instance checks, including HTMLElement, HTMLInputElement and the
inert HTMLIFrameElement. No child browsing context is created.
Selects, textareas, options, divs, spans, ordered lists, dialogs,
style, link, meta, html, head and body elements have their own HTML
interfaces. An interface check grants no access to control values.
For the active tree Node.ownerDocument and Document.defaultView
refer to this realm.
getRootNode follows the live parent chain. Document creates HTML
elements, text, comments and fragments with createElement,
createTextNode, createComment and createDocumentFragment. Element names follow the DOM Standard's
[valid element local name](https://dom.spec.whatwg.org/#valid-element-local-name)
check and ASCII lowercasing.

[HTMLTemplateElement.content](https://html.spec.whatwg.org/multipage/scripting.html#the-template-element)
exposes the template's existing DocumentFragment through the same
wrapper table. Its children stay outside the template's ordinary
child list and document searches. Replacing the template's innerHTML
keeps the fragment's identity. Template contents still use the page
document as owner. No dedicated template document is created.

Node.cloneNode and Document.importNode copy within the page's tree.
The default is shallow. A deep copy includes template contents.
A fresh identity gets its own attributes and children. It inherits
no registered listeners, shadow tree, canvas pixels, files, private
editor state or script start authority. The copy is detached and
sends no mutation records. Defined custom elements in the active
document upgrade before return as for detached parsed nodes. Copies of documents and shadow
roots raise NotSupportedError.

Each element must pass the HTML fragment policy, including its
restrictions on forms and addresses. New elements go through
create_element so a copied link has the same provenance as one
created by script. No nonce copies. Public text and checkbox
controls copy the current value separately from the markup default.
Excluded inputs omit value and checked. They and textareas copy
no children. A copy cannot carry text from the person's private
editor into the script, a reset or a later form submission.
Each operation uses the ordinary edit fuel and the page's live
node, attribute and byte limits. A limit refusal names the resource
in a RangeError and leaves the original intact. Exhaustion of the
page memory budget terminates execution as for other allocations.
Copying fields checks for cancellation and merges reused low slots
in order to avoid shifting the table on each insert.

The document registry supports autonomous HTML custom elements with
lowercase ASCII names, define, get, getName, whenDefined and upgrade.
Definition scans the connected tree in document order. Creation and
explicit upgrades use the same wrapper as the parser. An element's
upgrade can fail only once. Registered classes can be constructed
directly. No customized built-ins or scoped registries are supported.

The binding snapshots connected, disconnected and observed attribute
reactions from the same bounded native record suffix as observers.
Callbacks run synchronously after the edit, before observer delivery.
Errors count with listener errors. Operations outside script bindings
do not enter the registry, and the ordinary attribute policy still
applies. Definitions and pending names live for the realm, instance
metadata is weak. There is no separate unbounded reaction log.

The createElementNS subset accepts the SVG and HTML namespace URIs
and unprefixed ASCII names beginning with a letter or underscore,
then letters, digits, underscores, dots and hyphens. Names retain
case. HTML names must already be lowercase. They follow the same
control, custom element and script registration as createElement. Before applying that subset, the binding checks
[qualified names](https://dom.spec.whatwg.org/#validate-and-extract).
Bad syntax raises InvalidCharacterError, an invalid namespace combination
raises NamespaceError and valid unsupported names raise TypeError.
Parsed and constructed elements expose namespaceURI. SVGElement and
its subclasses share the ordinary element bindings and report
ownerSVGElement within consecutive SVG ancestors. Even without host
geometry, SVGTextElement inherits through SVGTextContentElement and
SVGGraphicsElement. SVGRectElement, SVGCircleElement, SVGEllipseElement
and SVGLineElement inherit through SVGGeometryElement and
SVGGraphicsElement. SVGSVGElement inherits directly from SVGElement
because the root has no supported object bounds. The inline painter
skips subtrees whose names would change when parsed as SVG in HTML.
The normal mutation budgets cover geometry, transform, viewBox,
paint and gradient stops, visibility and clipping, and the text,
filter and root attributes listed in `dom/nodes.rs`. Their names
are case-sensitive. The painter resolves only same-drawing fragment
references. Text and filter attributes and vector-effect round trip in
the DOM even where the painter ignores them (td-svg/DESIGN.md §§6, 8).
No write grants a fetch, a link target or an event handler.
Node navigation exposes parentNode, parentElement, firstChild,
lastChild, previousSibling and nextSibling, with element-only siblings
and first and last element children. Script can inspect nodeType,
nodeName and nodeValue, edit character data, and read element
localName, tagName and id, with id writable. Nodes support contains
and isConnected. A parent also reports childElementCount.

Document.createTreeWalker traverses the same live links. TreeWalker
exposes root, whatToShow, filter and writable currentNode, parent,
child and sibling traversal, and nextNode and previousNode in tree
order (DOM §6.2). NodeFilter is a Web IDL legacy callback interface
object. It exposes the standard mask and result constants on a
function that throws TypeError when called or constructed. Masked
or skipped nodes leave their descendants eligible.
Reject prunes a subtree on descent. Resolve the next link after each
callback, ignoring script overrides of navigation properties. Apply a
callable or an object's acceptNode under a per-walker active flag.
Filtering again on that walker raises InvalidStateError. Restore the
flag even if the callback or return conversion throws. Traversal is
iterative, charged to normal script and DOM work. It follows neither
shadow hosts nor a template's content across fragment boundaries.
Use the existing Node wrappers, which exclude Attr. NodeIterator is
outside this subset.

HTMLElement.innerText reads text in light tree order. It observes
computed display and visibility where available. A missing layout
box counts as undisplayed. Without a style host it uses hidden and
common HTML block tags. It skips script, style and template descendants,
collapses ordinary HTML whitespace, preserves preformatted text
in pre and makes line breaks for br and block boundaries. It does
not model generated content, text transforms or other
CSS whitespace modes. A detached or undisplayed root gives
textContent. Setting innerText inserts literal text with one br
for each CR, LF or CRLF. Null clears the contents. A multiline
write stages the literal nodes privately and publishes only the
replacement record.

appendChild, insertBefore, replaceChild, removeChild and remove use
td-html's checked edits. append, prepend, replaceChildren, before,
after and replaceWith convert all arguments before any move.
Sibling operations use a reference outside the set of moved nodes.
Multiple arguments move through a temporary fragment
in order (DOM §4.2.6). prepend reads the first child after this move.
An empty temporary fragment is freed. If a later edit refuses, earlier
moves can leave a fragment observable through parentNode. Each edit
spends td-html fuel and queues its ordinary mutation records. Creating
a detached node alone queues none. The binding reports
HierarchyRequestError for invalid hierarchies and excessive depth,
NotFoundError for a missing reference or child and InvalidCharacterError
for an invalid element or attribute name.

Document and elements have getElementsByTagName. Its HTMLCollection
visits descendants in tree order, matching HTML names without ASCII
case distinctions and foreign names exactly. A star matches all
elements. Length, indexed reads, item and iteration share a list of
packed slots refreshed on tree moves. Named reads and namedItem check
current ids and HTML name attributes.

Each parent's children is an HTMLCollection of immediate elements.
Each node's childNodes is a live NodeList of all immediate children.
Document and elements offer getElementsByClassName, matching every
requested class token, folding ASCII case only in quirks mode.
Document.getElementsByName yields a live NodeList of HTML elements
with the exact name. Their indexed reads, item, length and iterators
use the current membership ("Task lookups").

Document, DocumentFragment and elements have querySelector and
querySelectorAll. Elements also have matches and closest. They use
td-css's selector subset and td-dom's live query projection, which
excludes foreign descendants. A template's contents form their own
query tree. Live checkboxes supply :checked.
Public text and search inputs supply :placeholder-shown when empty
and carrying the placeholder attribute. Private fields never match.
Disabled, enabled and required use current element attributes and
ancestry. Other interaction states remain false, including
`:popover-open` even on elements with a popover attribute. The element
receiver stays the scope even for closest. Matches include the
receiver itself for closest, and only strict descendants for the
two lookup methods. Each query sees the current tree, including
changes made while converting the selector to a string.

querySelectorAll returns a static NodeList with read-only indexed
entries, length, item, forEach, keys, values, entries and iteration.
Its instances share NodeList.prototype. Direct construction throws.
The binding copies the ordered slots to the setup
closure in pairs of nine-bit units, preserving td-html's full
18-bit slot range. Only that closure unpacks them and retrieves the
corresponding wrappers.

Invalid or unsupported selectors outside forgiving lists throw
SyntaxError. A td-css resource limit throws RangeError and allocation
failure terminates the task. Each query charges input conversion and
parsing by string length, the steps its tree took ("Task lookups") and
the steps each candidate's test used. Each candidate has a td-css MAX_MATCH_STEPS
allowance of its own, as each element styled does, so a query's result
does not depend on how many elements the document holds. A native
query checks for cancellation and the deadline during input
conversion, after parsing, during indexing and between matches.
Suspension happens at the engine boundary.

### Task lookups

Live collections keep their packed slots in the private binding, like
tag collections. Each list retains its owner. A tree move invalidates
the slots, and a class or name write also invalidates lists for that
attribute. The last class and name list for each owner is held weakly
so repeated requests can reuse it. Building a child list charges for
the immediate children and exposes identities before text reuse.
Class and name lists filter one descendant walk using the existing
tag lookup. A NamedNodeMap tracks the record count, including drops,
and the task's mutation epoch. It caches the ordered visible names
and indices. Reading an entry checks its visibility again in the tree.

What a task's queries, getElementById calls and form control lists work
out of the tree is kept in `dom/lookup.rs` for its next ones, in the
page's budget, and dropped when the task ends, before it collects
detached trees, or when it stops, so between tasks it holds nothing. All
of it is live: no script sees an older tree through it.

- td-dom's `LiveIndex` of the document's tree serves every query until an
  edit changes a projected element's or the document's child list or
  whether one of their texts is empty, which td-html reports from the one
  place each happens; the next query makes it again. Making it charges
  two steps a slot and one for each node visited, watched or placed. A
  query from an element of the document charges none of that, and one in
  a detached tree the steps of its own size and depth. A query after
  which, answered or thrown, the index holds more than a quarter of the
  budget's room drops it, leaving that to the task's other storage. It
  is linked by slot, with no hash.
- getElementById walks the document to the element, charging a step a
  node and attribute and reading the deadline at each node, until the
  task's walks have visited as many nodes as the tree has slots. The next
  makes a hash table of every live element's id but an empty one,
  attached or not, at two passes over the slots: a task's lookups so
  walk at most three times what they would with no table, and one whose
  elements are near the front makes none. Where the budget has no room
  for it the rest of the task goes on walking.
- The table has one entry a hash, a SipHash under the page's hash key, so
  a page cannot choose ids that collide: the one element that had such an
  id last, or a mark that two have had one at once, for which a lookup
  walks. An element is entered as it gains an id: the id and
  setAttribute and toggleAttribute edits, and the elements a markup
  fragment makes. Nothing is taken out: a lookup checks that the entry's
  node lives, that its id is the one asked for and, by its parents, that
  the document holds it, so removal, freeing and a changed id need no
  edit of the table. As it passes half full it is dropped, and made again
  after as much walking as before the first, so its size is by the ids
  there are, however often they change.
- Whatever the ids, a hash is looked for in `PROBES` (32) slots. Entering
  an element costs at most those, its id's length and one other element's
  attributes and id. A lookup costs at most those, the id's length and
  one element's attributes and depth, and then, where the mark or 32
  other hashes hold its slots, the walk it would be with no table. So
  100,000 elements of one id are 100,000 entries of one step.
- One form's control list is kept while no id or form attribute has
  changed and the index stands or, for a detached form or where there
  was no room to keep the index, no node has moved. length, item and
  an index charge a step where it is kept. Making it costs a query,
  one lookup of the form's id and, for each control in the tree, its
  attributes and depth.

## Inert HTML documents

[DOMParser.parseFromString](https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-domparser-parsefromstring)
accepts text/html. Document.implementation.createHTMLDocument
uses an empty parse, setting the optional title as text. A Document
wrapper over a detached fragment holds an html element. Parsing
in that element's context with scripting disabled supplies head and
body. This subset omits doctypes, attributes on the outer html
element, XML parsing and a separate document mode or URL base.
It shares the page's tree limits and the fragment restrictions
below. No parser script, custom element constructor or fetch runs
when building the document. Moving a parsed script cannot start it.

A parsed document has no window, active script or cookie access.
Its title, head, body, queries and element creation stay local.
The document accessors share the active tree's rules with the
parsed root as their scope. Only the active tree uses the id index.
Cloning preserves the owner. Importing into the active document
can run custom element upgrades.
A descendant follows the live root for ownerDocument. A removed
subtree keeps its owner until insertion, with the reference on the
detached root so the same detached-tree collector can reclaim both.
isConnected includes inert document roots. Only the active root
counts for loading resources, rendering and custom element reactions.
The fragment backing does not implement document child constraints
on edits to the root. The document itself cannot be inserted or
copied.

## HTML fragments

Element has innerHTML, outerHTML and insertAdjacentHTML. Following
[HTML §8.5](https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-element-innerhtml),
conversions run before choosing the destination. The parser uses
td-html's scripting flag, context element and document limits.
innerHTML replaces the contents fragment of a template. An outer
replacement needs a parent and otherwise does nothing. Adjacent
insertion accepts beforebegin, afterbegin, beforeend and afterend.
The two outside positions require a parent. A document cannot be
the destination. An invalid position throws SyntaxError and an
unsupported destination throws NoModificationAllowedError.

The binding inspects the detached result, including all template
contents, before a single checked tree edit. It rejects the whole
fragment with TypeError for an HTML form or a resource, navigation
or form-routing attribute listed in `dom/markup.rs`. This includes
src, srcset, XLink href, http-equiv, action, form and formaction.
Only HTML anchors may carry href and target. They may carry rel
too. A fragment gives those anchors the same navigation restrictions
as a script edit. The binding does not examine CSS for URLs.
Only style elements in the first snapshot can import CSS, under the
same policy as other inline elements. A later snapshot can append
stylesheet links under the browser's policy. Style attributes issue
no requests.
See td-web/DESIGN.md, "Page scripts". Script elements and handler
attributes are inert, even if moved. Only the original queue runs.

As for other structural edits, removing a node or changing which
node comes first with an id can affect a form owner or the document
base. The browser rebuilds these from the snapshot, rechecks the
hit path and link authority, and cancels a pending control activation
on a changed tree. The binding grants no activation.

Rejected inserts discard every private node without publishing
records or registering inputs. Temporary slots consume generations
when freed. A successful edit registers each new element and public
input before handing mutation records to observers. The old nodes
keep their identities until unreachable. Tree walks and string copies
check cancellation and charge the task. The bounded td-html parse
and tree edit each run synchronously.

Getters follow [HTML §13.3](https://html.spec.whatwg.org/multipage/parsing.html#serialising-html-fragments)
with a budgeted traversal stack. They omit nonces and excluded input
values as getAttribute does, and use markup defaults for public
controls. Text and quoted attributes escape angle brackets. Comments
and HTML raw text are literal. The result is markup for the caller
and carries no guarantee of safe reuse in a different context.
Both directions cap UTF-8 at the document input limit (up to
4 MiB), with RangeError beyond it.

## Detached trees

After a task's promise jobs drain, a growing document periodically
visits its detached trees. The binding releases the task's
return value or uncaught exception before this pass. The startup queue
defers collection while a pending resource error still needs its
original script element. A pass can suspend and is resumed like
the rest of the task. It preserves the dispatch cancellation flag
and the task's normal or exceptional outcome. No snapshot can observe
collection in progress.

At setup and after each pass, schedule the next one for growth of
one sixteenth of the live node count, clamped to 64 through 1,024
nodes and capped at half the remaining slots (at least one).
Growth of 256 KiB in the tree and public input strings together also
triggers a pass. A single large task, temporary collection storage
or reachable data can still exhaust the page's budget.

The binding builds a slot table of tree roots, including template
contents with their host. It compresses parent paths iteratively.
For each detached component, a private WeakMap associates each
existing wrapper with the whole group of its wrappers. A classList
keeps its owning wrapper through the private listener and node table.
The setup code clears detached cache entries and returns from the
function that built the groups before asking for a heap collection.

The engine traces the WeakMap as ordinary ephemerons. Reachable
wrappers retain all wrappers in their tree, along with their listeners,
expando properties and edges into other trees. A cycle alone retains
nothing. The setup code restores the surviving keys from a private
Set and marks their groups live. The binding frees the remaining
detached nodes, clears their registered ids and drops corresponding
input records. A saved snapshot retains its own copy, and a recycled
slot has a new generation. At collection time, prior mutation
records serve publication only and cannot expose detached nodes.

The temporary slot and group tables use the page budget. Tree scans
and key transfers charge fuel and check cancellation. The heap's
full mark and sweep runs synchronously as for allocation retries.
Any stop during this process closes the page.

### Sustained interaction check

The `tests::spa` regression keeps one page open for 80 input, frame
and click cycles. Each frame replaces 24 custom elements and their
controls. Its listeners capture both the rows and a transferred
512 KiB buffer. The run traverses session history, observes mutations
and checks snapshots while the previous publication is still live.
It runs locally and through the isolated realm protocol using an
in-process relay. Both runs require bounded growth in sampled budget
use even as the transfers alone exceed the realm budget.

To measure 1,024 cycles locally, run

```text
cargo test --release --frozen --manifest-path td-js-web/Cargo.toml tests::spa::sustained_interaction -- --ignored --nocapture --test-threads=1
```

The script sample includes the host document and realm at task starts,
suspensions and finishes. The separate snapshot sample includes
overlapping publications. These measure charged bytes, with transient
allocations between samples outside the measurement. The p50 and p95
times cover each interaction including publication and validation,
excluding startup, network, layout and painting. They are diagnostic
only. Animation frames advance on a simulated clock.

## Mutation observation

The dispatcher sequences MutationObserver delivery on the same
private promise FIFO as queueMicrotask. It reads the suffix of
td-html's record queue produced by each binding edit, before any
other script can run. For one attribute record on the edit's
receiver, the end query verifies the full node identity and returns
the stored name. Observers and reactions share this result. Only
child-list records fetch sibling and node list entries. A watched
textContent replacement exposes
the old text child first so its identity can be reported. An
already discarded private fragment has no observer. The full queue
remains available to the rendering update and shares td-html's
record limits. An overflow triggers a full snapshot and drops
observer records and transient registrations for edits beyond the
limit until publication clears the queue.

A 1024-bit per-page filter marks ordinary and transient registration
slots before publication. The native ancestor walk skips unmarked
slots. Collisions, disconnection, expiry and slot reuse can only
add candidates. A weak map keyed by wrapper owns registrations. Observers keep
weak references to their targets for disconnect, pruning dead
references as their lists grow. A queued record retains its target,
sibling and node list wrappers through the checkpoint. Subtree
registrations follow a removed subtree until notification begins.
A removal with subtree observers but no matching childList observer
queues a separate cleanup microtask. It gives way to an already
scheduled notification, so it cannot move callbacks earlier. This
bounds transient registrations to the checkpoint before a sweep.
It can discard them before a later job if no notification is due,
a departure from waiting for the next notification.
Re-observing replaces options and disconnect cancels delivery,
while takeRecords drains just the current list. Duplicate matches
yield one record per observer with the requested old value.
Callbacks run in observer creation order and can queue another
batch. Exceptions count as page errors.

The binding uses the attribute visibility rules above. It resolves
ancestors after a composite edit and clears transient
registrations together at the start of notification. MutationRecord
fields are constant own properties. This leaves differences from
DOM §4.3 for moves within a single compound edit and edits in one
observer's callback to a subtree another is about to observe.

## Open shadow roots

An eligible HTML element can attach one open ShadowRoot. A page may
hold 64 live roots. A root has its own fragment children, selectors,
innerHTML, host and mode. Ordinary selectors, contains and parent
links stop at the root. Connectivity and getRootNode with composed
set follow the host. A shadow root itself cannot be inserted.
The binding walks one tree at a time for containment and root
queries. It returns packed slots for inclusive observer ancestry
and for the possible custom elements, scripts and hosts in tree
order. The private setup closure enters a host's shadow tree before
its light children when gathering reactions. No author callback
runs during the walk. Each visit checks cancellation and costs
fuel, including the name bytes and host checks for candidates.

A host and its root share a collection group and the native ancestry
check prevents cycles even in a compound insertion.

Only layout snapshots replace a host's light children with its shadow
children. Page script always sees the two trees. A page with roots
takes a private dense projection within the layout budget, preserving
identities for hit testing. No slot distribution, scoped CSS, closed
roots or declarative roots are implemented. Page styling operates
on the projected tree. The document base comes from the light tree.
Controls inside shadow trees cannot submit forms. The collection
check also runs at 48 roots, then on further growth or refusal at
the root limit. A shadow root provides no privacy boundary.

## Picture completion

`StoredSession::observes_images` reports load or error listeners on
window and DOM targets, including document capture and assigned
handlers. Duplicate registrations, removal, once dispatch and
collection of discarded wrappers update this scheduling hint. A
detached wrapper may still be observed until collection. The hint
grants no authority.

Only the browser decides whether a current image request can report
its result. It must establish same origin throughout the request and
redirects before calling `StoredSession::image_event`. Recheck the tab
grant and the attached HTML img by full node identity. Dispatch a
trusted load or error Event with capture, without bubbling, cancellation,
composition or user activation. The event includes no image metadata
or content. No drawing or style sheet access is added.

The same listener hint and event rules apply to
`StoredSession::sheet_event` for a connected HTML stylesheet link.
The browser supplies a result only for an appended link after
checking identity, the page's style policy and the same-origin or
anonymous CORS requirement throughout the load and its imports.

## Script events

Window, nodes and standalone EventTarget objects accept listeners.
The global object inherits EventTarget methods directly. An unbound
listener or dispatch call defaults to the window.
Script can construct Event and CustomEvent objects with bubbles,
cancelable and composed options. CustomEvent retains the detail value
by identity. dispatchEvent synchronously calls the same dispatcher as
the host, returning false if the event was cancelled. It grants no
activation, performs no browser default action and starts no new task.
Only the host entry point sets isTrusted. Redispatch from script
clears it, including on an event originally sent by the host.

Dispatch fixes the path before capture, then visits the target and,
if bubbles is set, bubbles up the same path. The path of a detached
node ends at its own root. A document propagates to the window except
for load events. An error event on a failed external classic script
is neither bubbling, cancelable nor composed. It follows the element
even after detachment. Only composed events cross a shadow root.
At each host the event is retargeted, including for capture, and
both host listener groups run at target phase. During dispatch,
composedPath returns a fresh copy of the path. Afterwards it returns
an empty list, currentTarget is null and eventPhase is NONE.
Redispatch of an active event throws InvalidStateError.

Each invocation snapshots its listeners and respects removals, once,
passive and both propagation stops. Listener exceptions are counted.
Cancellation survives redispatch. The setup program keeps dispatch
state, listener lists and event brands private to the realm. DOM
exceptions use built-in errors. Legacy event initialization remains
to come.

UIEvent inherits from Event. KeyboardEvent, FocusEvent and MouseEvent
inherit from UIEvent, and PointerEvent and WheelEvent from MouseEvent.
All six support construction with an options dictionary. Read-only
accessors check the private event brand. Host dispatch uses the
original constructors with fresh receivers and dictionaries without
prototypes, independent of the globals and any changes to the public
constructor chain. Host events use the current window as view and
null for relatedTarget. The binding exposes no physical screen
coordinates or pointing device identity.

Window, document and elements have handler properties for click,
keydown, keyup, mouse and pointer down, up, over, out, enter, leave
and move, pointercancel, wheel, scroll, focus, blur, focusin and
focusout. They also accept oninput, onchange, ontoggle, onsubmit,
oninvalid, onload and onerror. Document also exposes
onreadystatechange. Body and frameset onload and onerror reflect the
window handlers. Unbound window accessors default to the window. These
[handler properties](https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-idl-attributes)
use a separate listener at the point of first assignment. Replacement
keeps that position. Primitives, including strings, deactivate the
handler. Non-callable objects remain inert. A function returning
false cancels a cancelable event. These properties do not compile
attribute text, grant user activation or turn uncaught exceptions
into error events. Resource errors still use ordinary Event values.

[Window.reportError](https://html.spec.whatwg.org/multipage/webappapis.html#dom-reporterror)
dispatches a trusted cancelable ErrorEvent at the window synchronously.
It carries the original value, its string conversion (or "Script error."
if that throws), an empty filename and zero coordinates. While reporting,
a nested report counts as a page error without dispatching again.
Otherwise count the report only if the event was not canceled. For an
ErrorEvent of type error at the window, the onerror handler receives
message, filename, line, column and the value. Returning true cancels
it. Ordinary listeners receive the event. A constructed ErrorEvent can
supply all five fields and dispatches without trust.

## Window requests

PageHost supplies a WindowState for the task. It defaults to no public
focus and zero root offsets. Storage forwards this view unchanged.
The window state contains only the current document's public focus
and root scroll positions. No private editor, browser controls or history enter this
view. Reading document.activeElement checks the live identity,
connection and public key policy. Without an eligible enabled element
it returns body, then documentElement, then null.

HTMLElement.focus accepts preventScroll, and blur requests release
of that same element. Only blur on the focus target pending in this
turn, or on the current active element when no focus is pending,
records a request. Window scrollX and scrollY (also pageXOffset and
pageYOffset) are in CSS pixels. scroll and scrollTo request absolute
positions, and scrollBy requests a displacement. Either form accepts
two numbers or a dictionary with left and top. Omitted axes remain
in place. Nonfinite coordinates become zero. Element.scrollIntoView
accepts top or bottom alignment. False or a block value of end selects
the bottom. The other block alignments use the top. This subset
addresses the page root only, without animation or inline alignment.

With geometry enabled, Element.scrollLeft and scrollTop expose the
box offsets in the task's snapshot. scrollWidth and scrollHeight
round the scrollable dimensions, at least the client dimensions.
The two setters and scroll, scrollTo and scrollBy target a connected
element by full identity. A new target replaces the pending scroll.
On the same box, keep the last assignment and add subsequent relative
moves on each axis separately. The window clamps the final request.
The scroll event on an element does not bubble. Document scrolls
continue to bubble to the window.

A request leaves the current view unchanged. One pending focus change
and one pending scroll replace earlier requests of the same kind.
The binding resolves each node to a connected, full NodeId before
recording a request. After the task the host drains both with
take_window_requests and checks the targets, focus policy and current
layout after publication. Only the window may redirect input or move
the page.

## Page keys and public edits

Session and StoredSession expose an opt-in event API for the
embedding host. StoredSession rechecks its grant on every dispatch.
td-web delivers a subset of keydown and keyup events to a scripted
document, focused link or public control, and input and change to
public controls (td-web/DESIGN.md, "Page scripts"). The host
admits only page keys, excluding its own shortcuts, prompts, private
editor input and any credential or file data, regardless of transport.
It owns focus, enabled state and default actions.

`ui_interest` reports a per-realm bit for each UI event kind with
listeners on the window or DOM nodes. Counts follow listener addition,
removal, once and callable handler assignments. Standalone targets
do not count. Detached nodes can retain interest until collection,
which removes the counts for discarded wrappers. The host checks
the mask from an isolated realm for valid bits and treats it only as
a scheduling hint. It grants no input or activation authority.

`ui_event` checks interest and a connected target at dispatch.
It accepts no key or click events. Mouse and primary mouse pointer
events carry client and page positions in CSS pixels, button, held
buttons and modifiers. Enter and leave neither bubble nor cross
shadow roots. Wheel deltas are in lines. Wheel and document scroll
bubble and cannot cancel scrolling. Focus and blur target public
elements and do not bubble. Focusin and focusout bubble.
`click_at` dispatches a PointerEvent with the hit coordinates if
there is click interest. Without it only activation runs, including
the disabled control, validation and submit checks for the separate
default action target. SubmitEvent also uses a fresh receiver.

`keyboard` accepts a target and a KeyEvent with key, code, modifiers,
repeat and a down or up kind. It dispatches keydown or keyup through
the ordinary listener path and returns whether the default action
was cancelled. `input` accepts the complete post-edit Control value
plus optional inserted text, applies the value and dispatches input.
`change` dispatches change for the current state when the host commits
the edit. Neither form event is cancelable, so both return false.
Input data is null for checkboxes and for edits without inserted
text. Each dispatch runs one task through its microtask checkpoint.

The target must still be attached, with the same NodeId generation.
The control API admits HTML input elements of type text (including
a missing type), search and checkbox only. An autocomplete purpose
other than on or off excludes the field. Password, file and other
excluded inputs keep no host state, receive no key or edit events,
read empty and unchecked, and ignore setter writes with one exception.
An HTML hidden input accepts a bounded value assignment into the
submission snapshot. Attribute reads, selector queries and
mutation records withhold this value. Textarea,
select and option targets also receive no keys. Public page keys
can target the document or other HTML elements. The host must
choose the actual target, without redirecting a private key to the
document. These methods ignore unsupported targets and mismatched
edits. They also ignore a key or code longer than 1,024 UTF-8 bytes
or a value or inserted text longer than td-html's MAX_ATTRIBUTE_BYTES
(1 MiB). The return value reports cancellation alone.

A budgeted table indexed by slot checks the full NodeId on lookup.
One record per supported field holds an independent text value or
checkbox state. It starts from markup defaults and includes inputs
created by script. Text strips CR and LF. Assignments to value or
checked do not fire events. A checkbox's value reflects its value
attribute and defaults to on. An oversized script value raises
RangeError. A parentless input created with createElement or
createElementNS can be initialized once with setAttribute("type",
"range") before any text assignment or edit. This removes its public
text state. Like a parsed range input it receives no script key or
edit events. Clones and parsed markup cannot opt in. Other type
changes, input modes and text selections are outside this binding.
For a native reset the browser supplies a form owner predicate to
`reset_controls`. This restores the selected public values from their
attributes without events, checking cancellation during the scan.

A successful control edit marks the page dirty even without a tree
mutation. Read `control` on Page or Session alongside a completed
snapshot. The HTML copy retains default attributes, and a separate
borrow gives the current edit state. A suspended or terminated page
returns no control state. The browser supplies these views to its
paint and submission code (td-js/DESIGN.md, "Form state").

## Form validation and requests

An HTML form's live elements collection covers inputs, buttons,
textareas and selects in tree order, including controls associated by
the form attribute ("Task lookups"). Named lookup returns the first
match. Only a public input or an HTML button can write, remove or
toggle its form attribute. Each such edit discards the cached control
list. The form property itself stays read-only. Form destinations
and submission overrides remain protected.
An input or button exposes its form and a live ValidityState. The JS checks
cover required public fields, lengths in UTF-16 units on nonempty
user-edited public text and search values, and custom errors on
eligible public controls and submit buttons. A script write or reset
clears the user-edit flag. Disabled controls, including disabled
fieldset descendants outside the first legend, controls under
datalist and read-only text inputs are barred. Other validity flags
are false. Private fields contribute no information to these checks.

checkValidity and reportValidity dispatch cancelable non-bubbling
invalid events. Neither displays a native dialog. requestSubmit
checks submitter type and ownership, validates unless the form or
submitter opts out, then dispatches a bubbling, cancelable SubmitEvent
with the submitter or null. A host click reaching an uncanceled
submit button runs the same checks before returning its default
action to the browser. The window supplies the default action target
separately from the event hit. Require it on the composed path and
check only that target for submission. Without window hit testing,
stop at the first actionable element. Reentry on that form is ignored. Keyboard
submission stays with the window. Direct submit is limited to the website
credential completion described below.

HTMLElement.click dispatches a fresh untrusted PointerEvent. Disabled
controls suppress it and a recursive click on the same element is
ignored. This dispatch performs no default action, including form
submission, navigation, checkbox changes or opening a file chooser.
Synchronous handlers under click() and dispatchEvent() cannot spend
or replace an enclosing host click's authority to request a submission
or a credential. They also cannot submit directly during credential
completion. Returning restores the enclosing dispatch.

Only during host click dispatch may a successful requestSubmit
leave a pending navigation intent. A failed explicit request leaves
the click's normal default action alone. An ordinary submit click can
ask for feedback on the first public control or submit button whose
invalid event was not canceled. A Session's take_submission
returns this single untrusted intent. The browser drains stale
intents, requires the originating click and checks its own live copy
of the form before acting (td-web/DESIGN.md, "Page scripts").

FileList and the file subset of DataTransfer hold script-created
Files only. Up to 256 files can be added per transfer. Reading its
files yields a snapshot that may be assigned to a file input. Its
script value is empty or C:\fakepath\ followed by the first synthetic
name. An empty assignment clears this synthetic selection. Neither
the selection nor any File data crosses into the browser's file
chooser, painted selection or submission. Files selected by the
person remain entirely private. There is no drag event bridge.

## Website credentials

The navigator.credentials subset accepts a single discoverable ES256
credential request from a host click. The HTTPS host must exactly match
the RP ID. Parent domains, IP literals, .invalid, lists, extensions, optional user
verification and alternate timeouts are outside this subset. Challenges
and registration handles each occupy 32 bytes. Creation uses no
attestation and a fixed Integrator account. The timeout is 120 seconds.

The binding passes only the challenge and optional user handle to the
host. It confers no device authority. The browser must validate the
gesture and current document, derive the origin from the fetch, require
consent and answer only that session. A refusal rejects the promise.
A successful reply copies output fields into fresh ArrayBuffers. Only
its own task through the microtask checkpoint can return one direct
form.submit intent. The browser must recheck the form, controls and
origin before sending it.

## HTML canvas

PageHost::has_canvas opts into a bitmap on HTML canvas elements.
An element starts at 300 by 150 unless width and height attributes
specify otherwise. Read the leading nonnegative decimal integer
of up to 64 input bytes, allowing a leading + and ASCII whitespace.
Clamp the exposed size to 4096 on either axis. Width and height
attribute writes are admitted on these elements. A dimension write
resets the pixels and context state even at the same size.

The 2d context supports solid CSS fill and stroke colours, globalAlpha,
save and restore (64 states), translation, scaling, rotation,
transform, setTransform and resetTransform. getTransform returns a
detached record with a through f. setTransform accepts this form or
six numbers. There is no DOMMatrix. Axis-aligned fillRect and
clearRect round edges to device pixels. Rotated and sheared rectangles
and strokeRect use the same rasterizer as paths.

beginPath clears the current path. moveTo, lineTo, closePath, rect,
quadraticCurveTo, bezierCurveTo, arc and ellipse build it using the
transform active at each call. An arc uses up to eight cubic pieces.
The path survives save, restore, fill and stroke. A dimension write
clears it. fill accepts nonzero and evenodd. stroke uses the current
lineWidth, lineCap, lineJoin, miterLimit, dash list and lineDashOffset.
setLineDash doubles an odd pattern, allowing up to 64 entries after
doubling. getLineDash returns a copy. The transform active at stroke
time maps the pen, so a singular pen paints nothing. strokeRect with
two zero dimensions draws nothing. An explicit zero-length line in
a path follows td-coverage's cap rules, including round dots.

One path has at most 16,384 numbers including one tag per segment.
The host checks the private Float64Array commands and pen again,
accepting finite coordinates and pen parameters up to 10¹² in
magnitude, including coordinates mapped back to pen space. td-coverage
uses binary32 points and dash lengths and at least 1 for the miter
limit. It draws into a private one-byte mask per pixel, with scratch
charged in advance, a 16,384 edge bound and at most 2²⁴ work units
per call. As with the bitmap, allocating the mask can retry after
script collection. Only a successful raster is composited into the
bitmap.
Excess complexity or range raises RangeError. The host polls before
and after rasterization and during decoding and compositing. It
charges work for commands, rasterization and bitmap passes.
There are no clipping paths, Path2D objects, gradients, fonts or
external sources.

ImageData holds a fixed-buffer Uint8ClampedArray. createImageData, getImageData
and the three-argument putImageData use straight RGBA and ignore
the transform. Reads outside the bitmap return transparent black.

`drawImage` accepts another HTML canvas in the same session or the
destination itself. The three, five and nine argument forms translate,
scale or crop the source. Negative extents extend in the opposite
direction without flipping pixels. Transform destination pixel centres
back into the source, sample the nearest pixel inside the source bitmap
and blend with globalAlpha. Snap a sample within 2⁻³² source pixels
of an integer to that boundary, choosing the higher index for ties.
Apply the same tolerance as a fraction of each destination extent
when testing the inclusive start and exclusive end. Clamp accepted
samples to the start before scaling to source pixels. Singular
transforms and empty rectangles paint nothing. An empty or over-limit
source raises RangeError. No smoothing, cross-document sources or
network images are supported.

At extreme destination scales the relative tie tolerance can reach
whole device pixels. Reflection can then change which edge pixels
survive clipping. For example, drawing an opaque 1×1 canvas at
(1, 0) with extent (2³², 1) on a 2×1 destination paints one pixel.
Reflecting that draw across x = 1 can paint both. Pixel-exact
symmetry at these scales remains unsupported.

Distinct canvases borrow their backings in place. A self-copy snapshots
the backing into caller-budgeted storage just before its first write
to preserve overlap. A fully clipped or transparent draw needs no copy.
Snapshot refusal leaves the pixels and revision unchanged. The work
charge covers any snapshot plus the clipped device bounding box. Poll
while copying and on each destination row.

A context needs no more than 4096 on either axis and 2,097,152
pixels. A document admits 128 live contexts and 4,194,304 pixels
in all on its script budget. Unsupported or excessive contexts
return null. Every pixel operation charges work and polls the host.
Bitmap bytes count toward the detached sweep threshold. The sweep
releases storage along with the owning node.

Session, StoredSession and LayoutSource lend the pixel slice and
intrinsic size for one live node. LayoutSource::canvas_size reads
just the dimensions without searching the backing buffers.
Empty bytes mean transparent.
An untouched backing has revision zero. Pixel writes change the
revision and invalidate reuse of an entire snapshot. The host compares node
identity, dimensions and revision within a session. Attached pixel
writes also require publication without synthesizing a DOM mutation.
Only successful publication clears that dirty flag.

## Synchronous measurements

A PageHost can opt in at setup to Element.getBoundingClientRect,
offsetWidth, offsetHeight, clientWidth and clientHeight. The binding
requests one viewport-relative box per read, in CSS pixels. The
rectangle is an independent mutable DOMRect. The size properties
round to integers. Element scroll offsets retain subpixel precision. Both offset properties currently live on Element.
A host without measurements installs none of these APIs.

With the same opt-in, SVG text and the rect, circle, ellipse and line
elements expose SVGGraphicsElement.getBBox. Text also exposes
SVGTextContentElement.getComputedTextLength. Both read local user
units from the current DOM via td-svg's bounded object measurement
(td-svg/DESIGN.md §2). For a text size that may reference a variable,
a host supporting computed styles can supply the outermost SVG box's
page map. Charge the bounded attribute check, the ancestor walk and
any layout needed to read that map. A detached drawing or a missing
map still supports fallbacks. Literal sizes require no style lookup
for these geometry reads.
getBBox returns a fresh DOMRect and uses the fill box only. Options,
group and path bounds and full font metrics are outside the subset.
Work including a refusal is charged to the binding. Measurement limits
including style nesting raise RangeError. Allocation failure terminates
the task.

The host receives a LayoutSource with read-only access to live control
state and a private snapshot for layout. It cannot publish a partial
task or consume pending mutation records. LayoutSource.may_project
charges each ancestor visited by td-dom's check for elements outside
the HTML projection. The caller charges work,
observes cancellation and enforces its tree and layout budgets. A
termination propagates through the task, including through Web Storage.

Within one session the host can reuse a measurement for equal
present layout versions with unchanged external inputs. Those include
the viewport, scroll, fonts, pictures and sheets. The version tracks
record count, resets, control and bitmap writes, live node count and
reclaimed slots. This includes detached allocation and slot reuse
without a mutation record. Overflow or counter exhaustion disables
reuse. A completed task exposes its version before publication.

For private reads only, `LayoutSource::same_boxes` checks intervening
records against td-dom's HTML projection. A move records both parents.
An edit outside that projection can leave HTML geometry and style
intact. Unhosted fragments, including detached documents, cannot
provide boxes. An open shadow root can. A child list edit on a drawing root also needs an unchanged
element beside it and no direct text change, to preserve :empty and
has_text. Controls, canvas writes, record resets, new shadow roots,
freeing a linked node, a missing version or exhausting the scan
allowance all prevent this reuse. Freeing a parentless temporary
after recording its removal still invalidates the exact version.
The caller must keep all host inputs fixed, including intrinsic image
sizes. This test never permits publication or acknowledgement.

For a clean published document, `LayoutVersion::only_canvas_changed`
identifies a later version differing only in the bitmap revision.
With all geometry inputs fixed, a host can reuse the published
geometry after refreshing each canvas from the same session and
checking its dimensions. Width or height writes are DOM edits.

`LayoutVersion::only_controls_changed` requires the same clean
baseline. Only the control write count may change, so the caller
can refresh the previously projected public controls by node
identity. A DOM edit, canvas draw or missing version precludes
that shortcut. Hosts must still check rendering inputs and ensure
their style and layout do not depend on live values.

The host may call `acknowledge_layout` on Session or StoredSession
after accepting a measurement or refreshed snapshot for display.
Only a matching current version clears the pending publication
records, including control and bitmap changes. A mismatch leaves
all changes available for a normal snapshot.

### Layout observers

A geometry host can additionally supply the current stylesheet media
environment through `PageHost::viewport`. Read rounded CSS pixels from
`innerWidth` and `innerHeight`, and effective resolution in device pixels
per CSS pixel from `devicePixelRatio`. These properties can be shadowed
by assignment without changing CSS. Queries do not force layout.
`matchMedia` uses td-css's media list evaluator and the page budget.
Input over 4096 UTF-8 bytes throws RangeError. Unsupported queries
do not match. Each call returns a new MediaQueryList EventTarget
with the original query text in media and a live matches getter.

Up to 64 lists can have change listeners at once. addListener and
removeListener are aliases for ordinary change listeners. Removing the
last listener, including onchange and once registrations, releases
that list's observation. On each observation task, sample these lists,
deliver a window resize event for a changed viewport size, then deliver
a MediaQueryListEvent for each changed result in list creation order.
The geometry observers sample after these events. All observers and
resize listeners share the same host wakeup.

Geometry hosts supply `ResizeObserver` and `IntersectionObserver`.
The session holds up to 256 active observer-target pairs. Each pair
retains the Element and observer while registered. Repeated observation
of a target by the same observer does not consume another slot.
`unobserve` and `disconnect` release registrations. When the last one
goes away the host can forget its sampling state.

`StoredSession::observations` reports whether registrations exist
and whether a first sample is pending. The host runs
`run_observers` as a separate task after publication and on changes
to layout or scroll. It uses the current storage grant and task
limits. The private dispatcher samples every registration before
invoking any callback, in order of activation and then registration.
Each callback receives a batch and its observer. Exceptions count
as listener errors. A new registration or edit during delivery can
request another sample in a later task. No interval or frame callback
runs while the displayed page is unchanged.

Resize observes the content or border box in CSS pixels. Each entry
has a content rect and single horizontal content and border sizes.
Zero by zero content starts quiet. Device pixel boxes and fragmented
sizes are unsupported. Intersection observes the viewport with up to
four pixel or percentage margins (256 characters) and up to 64
thresholds. Percentages use viewport width. Observe once initially,
then on threshold crossings or entering or leaving intersection,
including edge contact. Intersection rounds target and clipped lengths
to CSS millipixels for the area calculation and intersection size.
Positions and the bounding rectangle keep layout precision. For an
unchanged box presence, length changes below 0.00001 CSS px from the
last sample accumulate before reclassification. This keeps translation
roundoff from toggling a threshold at a rounding boundary.
`takeRecords` drains a pending batch. The
host supplies the target rectangle clipped by ancestors. Non-viewport
roots and occlusion tracking are outside this subset.

### Computed style

An opted-in PageHost can also lend a computed style and its used
dimensions from the current layout. `getComputedStyle(element)` gives
a fresh read-only CSSStyleDeclaration that reads it again on each
query. Nonempty pseudo-element arguments are unsupported. A node
without a retained style, including an unlaid or detached node,
gives an empty declaration, with one exception. Attached SVG text
with no retained style exposes just font-size, in pixels, from the
same local metrics and page variables as getBBox. This works for
empty labels too.
The binding reads no visited state.

Indices enumerate td-css longhands in roster order. Custom properties
can be read by exact name. The other property names fold ASCII case.
See td-css/DESIGN.md §6 for serialization and omissions. A supplied
width and height follow box-sizing. Used padding and margin are in
CSS pixels. The overflow shorthand reads both computed axes, returning
one keyword when they agree. Priorities, other shorthands and cssText
return empty strings.
Mutation attempts through setters and mutating methods throw
NoModificationAllowedError.

## Publication

Only a completed task can supply a snapshot. The caller gives a
separate tree budget. Node ids and their generations survive the
copy. With `snapshot_over` the caller can supply a previous immutable
document and the same tree budget for block sharing as defined in
td-html/DESIGN.md. The session keeps no previous document. Both
snapshot methods consume mutation records and control changes only
on success.

After a session task and its observer
callbacks, a batch wholly outside the document needs no publication.
Walk from each record target to its root, ignoring freed identities.
Removing a visible subtree records its former parent. Even after
further removals the last such parent remains connected. Reattaching
a subtree likewise records the receiving parent. Keep the full update
for a connected target, a control edit, a record overflow or a walk
past 4096 nodes. This optimization does not change explicit snapshots
or the lower-level Page interface. The live document stays
with its session. The browser owns input, any default actions, and
the timing and adoption of layouts.
