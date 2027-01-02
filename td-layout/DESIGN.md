# td-layout

## 1. Boundary

td-layout lays out td-html's immutable document with td-css computed values:
a parse's or an immutable snapshot of the mutable document at a
rendering update or a forced layout (td-js/DESIGN.md, "Rendering updates").
It is a `no_std` library (`td-std/DESIGN.md`) with path dependencies on
td-alloc, td-html, td-css, td-dom, td-font, td-math, td-pixels,
td-unicode and td-svg (for an inline drawing's size attributes, §5),
with no external dependencies.
Whole-pixel and 1/64-pixel geometry uses td-math for rounding.
Rounding to nearest takes ties away from zero. `viewport::Pane` projects a
scrolled CSS page into a device-pixel `Frame`, which keeps the origin
unscrolled too, where a fixed box is drawn (`Frame::fixed`, `pinned`,
`scroll`). The pane and frame combine the window scale with a
`viewport::Zoom` of 50 to 200 percent. Their `density()` is the number
of device pixels per CSS pixel. The same factor projects both edges,
sets the scroll limits and converts a point back into CSS coordinates.
The frame clips against the pane
before narrowing the result to td-pixels' rectangle dimensions. Scroll
limits include the layout height and overflow, rounded outward to device
pixels, with the horizontal inset deducted from the available width. The library does not
fetch, decode images, paint, run scripts, handle input, or
depend on td-ui. td-web requests layout on its renderer thread
(td-web/DESIGN.md §10). td-html's
text and rich renderers, which td-mail and td-news keep, remain
independent of it and byte-identical.

The first formatting model is horizontal, left-to-right normal flow. Its
references are CSS 2.2 [box generation and normal flow][flow], [used sizes
and line height][sizes], and [CSS Text 3][text], with CSS 2.2's tables
(§5, "Tables"), floats (§5, "Floats") and inline-blocks (§5,
"Inline-blocks"). This is an explicitly
bounded subset, not a claim to implement browser layout generally.

[flow]: https://www.w3.org/TR/CSS22/visuren.html
[sizes]: https://www.w3.org/TR/CSS22/visudet.html
[text]: https://www.w3.org/TR/2026/CRD-css-text-3-20260814/

## 2. Page ownership and shared styles

The caller supplies the Document and compiled StyleSet. StyledDocument
can borrow the document or retain a BudgetShared<Document> through shared().
The shared form has no self-referential borrow and can move to a worker.
`shared_with_state` borrows the supplied provider during construction.
All elements still cascade in document order. For a closed native
disclosure only the designated summary among its children generates
boxes. The box walk skips the other subtrees, including direct text.
The provider answers both questions in constant time per node.
It computes parents before children through td-dom's HTML projection and
owns a style pool and flat box/source records. Detached
template contents and foreign subtrees have the same exclusion as td-dom:
the inline drawing td-dom projects, an outermost SVG `svg`, is a leaf
whose subtree has no box (§5).
The caller supplies HTML_UA_CSS explicitly. Inline style attributes join
the normal cascade unless the caller leaves them out
(`Limits::style_attributes`, §6, "Caller-set limits"). The root's
computed font size supplies rem units.

Styles are interned by all computed values, including inherited custom
properties. Equality, not a hash alone, decides sharing. Identical siblings
and unrelated equal elements have the same StyleId. Different custom
properties must not alias merely because their currently used values agree.
Custom-property maps are themselves shared and canonicalized, so different
foreground colors need not duplicate a large inherited variable map.
One newly computed candidate is transient; nodes retain small StyleIds,
not one BTreeMap per node. No global cache outlives the styled document.
Hash collisions have a named work limit. td-css owns the small pooling and
storage-accounting API because its computed custom-property representation
is private. It acquires no dependency on a DOM or layout.

### Text updates

For successive immutable snapshots of one document,
`StyledDocument::with_text_changes` can attach a new text source to
the same immutable boxes, style pool, list ordinals and generated
content. The caller keeps the sheet set, media, input bytes and all
other cascade inputs fixed. This applies to documents constructed
with `shared`, with the default state provider. A linear comparison
checks node identities and generations, links and all non-text nodes.
Text presence must also match because td-dom supplies it to `:empty`.
The comparison skips identical shared nodes and polls cancellation.
It returns no update on a mismatch or if no text changed.

The caller can inspect candidate changes during the comparison and
must ignore these observations on refusal. Geometry still needs to
be laid out unless the caller proves that source ranges, transformations,
line breaking and measurements all remain equivalent.
Each snapshot keeps its own document charge. Admission checks the
construction bounds against the replacement document too. The caller
may supply the current byte ceiling up to `MAX_PAGE_BYTES` if an
earlier overlap no longer holds. As with layout's `Request::bytes`,
omitting it keeps the original construction limit.
The common box tree takes one td-alloc shared owner and retains none
of the previous snapshot's document nodes.

### Whole-page memory

The target is approximately 300 MB for a page's DOM, retained styles and
layout, including a working allowance, whatever its input within the
input limit (2 MiB of markup by default, at most 4 MiB): MAX_PAGE_BYTES,
not the input, bounds what is charged. It is td-web's page term
(td-web/DESIGN.md §10, "Memory"), within the aggregate jail limits
in td-web/DESIGN.md §3. A consumer must release or account for a
page's old representation before admitting a replacement.

MAX_PAGE_BYTES is 224 MiB of charged retained storage. Admission includes
the document's conservative charged_bytes, style-pool allocations, box
arrays, list items' ordinals, pseudo-elements' generated text, line
records and fragments, markers included, and td-dom's navigation arrays
and construction's per-node maps while construction holds them.
The original input, up to the input limit, is charged too while retained
by the caller.

`StyledDocument::charges` names the charges by owner, so a consumer
that keeps a ledger of its own (td-web/DESIGN.md §10, "Memory") counts
each once. `tree` is the document's charge, td-html's cumulative parse
bound (discarded parse temporaries included, not the storage it holds),
held by whoever owns the document and the same in every styled document
that borrows or shares it. `styled` is what the styled document holds:
the input, which it counts as its own from the cascade on, its boxes,
list items, generated text and style pool, whose charge conservatively
includes strings a computed style shares with its sheets. `index`,
td-dom's arrays at 28 bytes a node, and `scratch`, construction's
per-node maps at 80 and the pseudo-elements its cascade found (below,
"Generated content"), are
admitted beside the other two while construction runs
(`construction()`, under `Limits::bytes`) and returned when it ends.
A layout's admission starts from `held()`, tree and styled, and its
`Layout::page_bytes` adds `retained_output_bytes` and the new output.
Neither sees a sibling: two styled documents sharing one tree each
count it in `held()` and `page_bytes`, and a caller holding another
styled document or its layout folds it into `retained_output_bytes`.

An additional 64 MiB working allowance brings the target to 288 MiB
(302 MB). It covers one cascade candidate, wrapping scratch and allocator
overhead. Charging precedes retained allocations; capacities, map overhead
and nested token/string allocations count. Shared allocations count once.
Counts and byte limits both apply, and caller limits may only lower them,
but for the input limit, which a caller may raise to 4 MiB, and a layout
request's byte limit, which may replace the styled document's up to
MAX_PAGE_BYTES (§6, "Caller-set limits").

This charge is an admission model, not an exact allocator/RSS measurement.
The tree, DOM index, CSS engine and layout arrays own fallible td-alloc
storage. Construction and layout can return memory errors. with_budget()
and with_state_and_budget() use the caller's shared identity for navigation,
computed candidates, style pooling and boxes. The default constructors
create an independent budget of min(limits.bytes, MAX_PAGE_BYTES) plus
WORKING_BYTES and budget metadata, with unlimited reservation attempts.
A supplied budget applies its own reservation policy and its ancestors' limits.
That default does not impose an aggregate
cap on separately owned documents or compiled sheets.

layout(), wrap_text() and text::fit use the styled document's budget.
The layout and wrapping
with_budget variants accept a selected child for output and scratch. Every
retained array keeps its charge until storage is dropped, independently of
retained_output_bytes. Overlapping results therefore count automatically
against their common ancestor, even when that admission hint is zero.
Dropping a launcher handle or cancelling a worker does not release storage
still owned by the worker or its result. Output contains source IDs, not a
document owner: its consumer must retain the corresponding StyledDocument
for source lookup. Memory limits refuse work; they never return partial
successful layout.

The conservative page_bytes/output_bytes admission model remains a
separate bound. It is not an additional td-alloc reservation: doing so would
double-charge owned storage. Original input bytes and caller font caches
must be separately owned or reserved by the consumer. Shared stylesheet
tokens remain charged to their original compilation budget until their last
style owner is dropped.
The separately owned compiled stylesheets, font caches, image pixels,
framebuffer and concurrent network bodies still belong in the consumer's
jail ledger. In particular, a stylesheet compilation peak is not hidden
inside the 300 MB claim. Validation measures both page storage and fresh
process RSS including sheets. An unbounded caller-owned font cache cannot
be made bounded by this library. Hostile pages can be refused; accepting
every input within the input limit is not promised.

The previous td-dom corpus peaked at **131.9 MiB (about 132 MiB)** RSS,
with a full ComputedStyle retained per element. After shared styles and
layout, the new corpus peak is **37.9 MiB**, including compiled sheets,
input strings and resize overlap probes. MDN, the former peak, is now
**9.4 MiB** with byte-identical HTML and CSS. This is a whole-pipeline
comparison: interning, custom-map reuse and suppression of hidden subtrees
all contribute; it does not isolate the saving from interning alone.
Section 6 records the workload, capture identities and limits of this
measurement. The 2 MiB many-block case peaks at 91.1 MiB RSS and charges
115.9 MiB for one retained page, below the 224 MiB admission ceiling.
4 MiB of markup td-html admits charges up to 222.4 MiB measured, and
MAX_PAGE_BYTES refuses others by name, not in order of density (§6,
"Caller-set limits").

## 3. Public data and source identity

StyledDocument::new(document, sheets, input_bytes, limits) constructs shared styles and
box records. NodeId always belongs to the retained or borrowed document. StyleId is
local to this styled document; accessors return Option for invalid IDs.
`block::layout` takes the styled document, mutable FontMetrics and a
Request with viewport dimensions, an optional vertical window, the
charged bytes of any previous layout output retained during the call, an
optional byte limit of its own (§6, "Caller-set limits"), an optional
lookup of replaced elements' intrinsic sizes (§5, "Intrinsic sizes") and
an optional cancel flag (below). Its Result owns
geometry and emitted lines, with resource usage, work counters and the
lines cut at MAX_LINE_SCALARS (`cuts`, §4, "Long lines") and its list
markers (`markers`, §5, "List markers").
BoxGeometry records are in postorder and name DOM elements; this is not
a paint-order API. `output_bytes` excludes the shared styled document
and its tree, so it can be passed as `retained_output_bytes` on a resize
request; `page_bytes` is the four together: tree, styled,
`retained_output_bytes` and the new output (§2). Refusal is an error,
never successful partial output. There is no implicit I/O.
`cascade_work()` reports what the cascade spent (§6, "Cascade work").
`text::fit` takes the styled text page, mutable FontMetrics, a
viewport width, a cap of lines and an optional cancel flag, and counts
the page's lines through layout's own sizing and breaking without
laying it out, returning where to cut it so its lines stay within the
cap at that width and every wider one (§6, "Text pages").

**Cancellation.** `Limits::cancel` and `Request::cancel` each take an
optional `&AtomicBool`, which another thread may set while the call runs.
Construction reads it once its up-front limits (the input and the fixed
arrays' charge) pass, before each element's cascade and after every
`CANCEL_INTERVAL` (4,096)th node's tests in box generation; layout reads
it at its first work tick, after its up-front charges (tree and styled
terms, `retained_output_bytes` and the geometry array, under its
byte limit), and then once every 4,096 units of `MAX_LAYOUT_WORK`, which
every box, line and scalar visit charges. A set flag returns
`Error::Cancelled`, distinct from every limit. As with any refusal, the call
drops all it built, so its budget's use returns to what it was before the
call. A cascade stops once the element it is computing is done, so it sees
the flag at most one element's work late. td-css's caps for one compute
call bound that work, not a time. The costliest elements measured within
them (§6, "Cascade work") take 17 to 21 ms on the measured host, varying
with its load: 2,400 custom names each substituting a 50-word value,
just under MAX_SUBSTITUTION_COMPONENTS, and 2,000 such names with 5,000
inherited ones and 15,000 universal `:not()` rules. Interning an
element's style, bounded by `MAX_POOL_WORK`, adds less: an element whose
8,000-name custom map the pool interns beside another's costs about 8 ms
in all, and the next such element is refused. Layout sees
it within 4,096 units, well under a millisecond. Each read follows the
limits of the work before it (the up-front ones, the work ceiling, and
the cascade ceiling for the element before), so a call past one of them
refuses by name even when cancelled; a limit the work would meet only
after a read gives way to a set flag. A flag set while the last element
cascades, or after layout's last read, can still return Ok. A caller
that must not use superseded work tests its own flag after the call.
`text::fit` reads it as layout does. td-dom's projection, which
construction builds before the cascade, and `inline::wrap_text`, which
has no request, read no flag. The flag is
loaded with relaxed ordering: it publishes nothing else. A styled
document keeps no flag, as `limits()` shows: each layout names its own.

Every TextFragment but a generated one carries a DOM **text NodeId and
UTF-8 byte range** into
that node, its StyleId, position and extent. A generated fragment, a
`::before` or `::after`'s text ("Generated content", below), has
`generated` set, names the pseudo-element's originating element and
holds a byte range of the styled document's generated text, never of a
DOM node: `StyledDocument::fragment_text` reads either kind's text and
`generated_box` names a generated one's box. Offsets are into decoded DOM
text, not source HTML bytes. A fragment cannot cross text nodes. Contiguous
unaltered source may coalesce, up to `MAX_FRAGMENT_SCALARS` (1,024)
displayed scalars a fragment, past which the run starts another fragment where
the last ended: a painter then finds its clip by fragments' x and
width, skipping those wholly before it, and replays at most that many
scalars before the clip in a line, however long the line. A collapsed
space or replacement scalar retains the original byte range and an
explicit display transformation. A preserved tab is unaltered source:
it coalesces with its neighbours, so a line's fragment count does not
depend on its tabs (§4, "Tab stops"). Suppressed whitespace, and what a cut line does not lay (§4,
"Long lines"), has no fragment. Generated markers, line breaks and
replaced-element records are distinct kinds and never pretend to be DOM
text: a marker is a `MarkerFragment` in `Layout::markers`, naming its
list item and no text node or byte (§5, "List markers"), and generated
text is marked so. Selection/find
can traverse the DOM independently of the viewport;
link focus can walk the fragment's ancestors. History keeps a node/range
place within this document, rather than a fragile wrapped-line number.
Reparsing creates new identities; cross-navigation place restoration is a
consumer policy. Layout does not implement td-web's selection or history.

Each Line names the block container whose inline content laid it
(`Line::block`, a `BoxId`; `BoxId::index` is its place in
`StyledDocument::boxes`) and how it ended (`Line::end`, a `LineEnd`,
§4, "Line ends"). A table cell's lines name the cell, a caption's the
caption, an anonymous cell's the box holding its run (§5, "Anonymous
objects"). Every `block::layout` line names a block, td-css
blockifying the root; `inline::wrap_text`'s lines name none. Both ride
in four bytes (`LineTag`) in the tag word of the line's
replaced-fragment storage, which its alignment left unused, so a Line
stays 136 bytes and §6's charge steps are unchanged. A windowed
layout's lines carry them as the whole layout's do.

Geometry uses CSS pixels with subpixel precision and finite checked bounds.
There is no per-glyph retained page array. `inline::replay` replays a
text fragment's scalars through the layout's metrics and white-space
policy, each with its byte range, the scalar as shown, its pen from the
fragment's x and its advance, so a painter, hit-testing and selection
place a point on a scalar, a tab included, as layout laid it (§4, "Tab
stops"). Box geometry names
the originating element and its style, including backgrounds and borders
for td-web's painter (td-web/DESIGN.md §10, "Painting"); no display
list or pixel buffer is allocated here.

## 4. Fonts and inline flow

`search::Matcher` takes displayed scalars and their source positions. It
uses td-font’s prose mapping and single-scalar lowercase, keeps up to
256 query scalars under the caller’s budget, and reports non-overlapping
matches. The caller marks each boundary a match cannot cross.

FontMetrics has two operations: advance(style, scalar), returning an
advance in 1/64 CSS px, and line(style), returning height and baseline in
the same units. Values must stay stable within a layout call. Calls may populate a
caller-bounded metrics cache. Font
selection uses the computed family, size, weight and style. A deterministic
test provider makes layout tests independent of installed fonts.

`source::items` merges a line's text and replaced fragments by the source
positions its caller supplies. It excludes generated fragments and keeps
an atomic placeholder's end past its descendants. Text wins ties at the
same position. `source::extents_until` replays a fragment with the
caller's `FontMetrics`, yielding the displayed scalar, its offsets and
its horizontal CSS extent. Generated fragments have offsets in the
styled document's generated-text buffer and name their originating element. A visitor may stop after any scalar.

td-layout's fonts::Measure over td-font's prose measurements (td-web/DESIGN.md §10,
"Faces") maps a computed family, style and size to a prose family,
style and device size, calls advance_at and line_at at that size, and
divides the returned device units, line height and baseline multiplied
by 64, by the same density. `set_zoom` changes both that divisor and
the device size and invalidates remembered fonts. td-web paints at the same sizes with the same
metrics, so what it draws agrees with what was laid out. `glyph_ink`
uses the baseline, line box and ink reach to bound a glyph's vertical
extent in CSS pixels, allowing one device pixel for pen rounding; the
reach is td-font's at the size, which takes in a page's own fonts once
the metrics are given them. `generic` and `named` say which family
names td draws itself; td-page's wrapper of the measure reads them to
end a family list before its page's own fonts, which it chooses per
scalar (td-page/DESIGN.md, "What it is"). The wrapper is the caller's
measure throughout: it is the `FontMetrics` td-layout lays, replays
and hit-tests with, and it calls `glyph_ink` over the measure it
wraps.

After CSS whitespace processing, intrinsic measurement and flow use
the same Unicode 17 line break decisions (UAX #14 rev. 55,
`td-unicode::line_break`). `Wrapping` reads text, break hints and
atomic items in order. Both consumers use its decisions on hanging
spaces, breaks and added hyphen width. A space waits for the next
item to settle punctuation rules. A moved word keeps discretionary
breaks that did not fit on its previous line.
Two preceding effective classes and a few
flags keep context across inline nodes, including numeric runs, a
series of spaces after punctuation and regional indicator parity.
Rules for decimal marks, quotation marks and syllables inspect up to
two following scalars within this text run, skipping attached marks
within those two. A node boundary or a longer combining run can thus
change these decisions. East Asian punctuation handling uses ranges
for the common East Asian blocks, without a full East_Asian_Width
table. Complex scripts use LB1's fallback. There is no dictionary
segmentation, automatic hyphenation, kerning, ligature or bidi layout.

A `wbr` contributes an opportunity without an item. Zero-width spaces,
joiners and soft hyphens have zero advance and stay in the source.
A break at U+00AD uses the advance of a hyphen in that style.
A dash wider than the available room yields to an earlier break,
a wider band below floats or an emergency split at the same point.
Keep the last option even if the next glyph fits. After moving down,
one charged pass over the pending items rechecks deferred dashes.
A disabled `wbr` leaves the surrounding Unicode context intact.
An enabled hint waits until the next solid item, so a trailing hint
adds no dash. At a hint or atomic edge, emergency wrapping on either
side permits omitting the dash for fit and min-content. A painted
dash makes preceding spaces interior. A cut remembers pending hints
and wrapping spaces before clearing the Unicode context. The
fragment carries a flag to replay its last scalar as a hyphen, so
tabs and text still coalesce. U+0085, U+000B, U+2028 and U+2029 end a
line. ASCII white space follows the modes below.

A word moves intact where possible. With normal wrapping it may
overflow. `word-break: break-all` adds opportunities within letter
and digit runs and `keep-all` joins ideographic runs with adjacent
letters and digits. `overflow-wrap: anywhere` and `break-word` allow
emergency breaks, the former also in min-content. `word-break:
break-word` implies `anywhere`. These breaks respect combining runs,
ZWJ sequences, flag pairs, emoji modifiers and Hangul syllables,
without attempting full grapheme shaping. Keep the latest emergency
break in case a cluster or a nowrap run overflows later. Trailing
hanging spaces are dropped. Invisible controls alone neither end the trailing
spaces nor make a line of their own at a soft break. A control that
carries an inline edge uses the initial indent and checks the edge
for fit, including beside floats. Spaces before that control still
hang unless a visible dash follows. Advances
accumulate in 1/64 px and round half up once when testing the whole
pixel line width.

td requires a solid item before any ordinary, emergency or intrinsic
break. Hanging spaces and tabs, format controls and `wbr` cannot
supply it. Kept spaces and tabs inside decorated spans count as
solid items.
Some browsers break after preserved leading spaces. td keeps that
indent with the first word, image or inline box even if it overflows.
The word itself may still split where its wrapping policy permits.

The intentional preprocessing differences are CSS white-space: normal and
nowrap collapse HTML ASCII whitespace across inline nodes and drop an
initial collapsed space; pre-line also drops collapsed spaces after a
newline, preserves newlines and collapses other spaces; pre, pre-wrap
and break-spaces preserve spaces and newlines, break-spaces laid as
pre-wrap (its spaces hang outside decorated boxes, as below).
nowrap and pre suppress soft wrapping. Where white space collapses, a tab
is a collapsed space, as prose lays it; where it is preserved, a tab
advances to the next stop (below). In preserving modes, CR and CRLF in
DOM text become one newline; prose instead displays a literal CR as
U+FFFD. Apart from the mandatory breaks listed above, remaining
control scalars display U+FFFD.
Outside decorated boxes preformatted trailing spaces and tabs still
drop, as in prose. Within them preserved spaces and spaces with no
wrapping keep their advances and the closing decoration. Collapsed
hanging spaces cannot trigger an early split on that closing edge.
A badge containing only a collapsed space makes any earlier spaces
interior. Its own space still hangs through invisible controls, and
its sides stay on the line. The gap can allow a wrap after the badge.
Only an opportunity already present before the gap permits a normal
wrap before the badge. Kept spaces count toward fit beside floats and
against the line width. A kept space after a wrapping gap or image
can start a line. When one overflows, try moving the word and its
kept spaces before breaking inside the run. A break inside that
run ends the line with `Wrap`. Measure minimum width at all of
these opportunities. Check a tab from the actual pen at each
candidate position, including after a wrap.
A bare empty inline sequence does not generate a line; an explicit newline does,
and preserves the following empty line. This differs from prose's
empty-input one-line rule.
Block content widths are floored to whole pixels for the prose-compatible
break test. Output positions retain subpixel precision.

**Case and the first line.** For `text-transform`, measure and replay
the same display scalars after whitespace processing. Uppercase and
lowercase use Rust core's unconditional Unicode mappings. Capitalize
uppercases the first letter of an alphanumeric word. Apostrophes,
U+2019, underscore and marks U+0300 through U+036F continue a word.
A change of inline style, a node boundary or a soft wrap does not
start one. A hard break or an atomic inline does. Locale-specific
and contextual casing, distinct titlecase mappings and full Unicode
word segmentation are outside this subset.

Treat an expansion as one source unit for wrapping and cutting.
Each output scalar takes its own advance and letter spacing, with
the same source byte range. The fragment keeps the word state at
its start. Its displayed scalar bound includes expansions. Extra
scalars each cost one work unit during measurement and layout.
Intrinsic widths use the same transform.

The initial pen of a block's first inline sequence includes its
signed `text-indent`, rounded to 1/64 px, resolving percentages
against the block's content width before floats narrow the line.
Intrinsic measurements use zero for the percentage basis. Wrapping,
tabs and alignment see this pen. Later lines and inline sequences
after a block child have no indent. No source space is synthesized.

**Tab stops.** Where white space is preserved, a tab advances to the
next multiple of the tab interval measured from its line's start pen,
the block container's starting content edge (beside a left float, the
float's edge, §5, "Floats"), before text-align shifts the line. The interval in 1/64 px is the
block container's inherited `tab-size`. A length sets the interval
directly. A number (initially 8) multiplies the advance of a space
in the block container's style, including letter spacing. Use the
strut style once per inline sequence so smaller runs meet the same
stops. A
tab on a stop advances a whole interval, and a tab always advances
unless the interval is zero (a space of no advance), when tabs have
none. CSS's rule that a tab nearer its stop than 0.5ch takes the next
is not applied: in a proportional face a tab can advance a sliver. A
tab is a preserved space. After a solid item, pre-wrap and break-spaces
may break after a tab. It hangs at a line's end and is dropped there
with trailing spaces. Pre and nowrap never break at it.
Its advance follows its pen, so it is set when the tab is queued, and
again from the new line's start for a tab in a word tail a break moves
(only a run that does not wrap holds a tab there).

A preserved tab is shown as itself, `DisplayText::Source`, and coalesces
with the source text around it in one fragment, so `name\tvalue\tthird`
in one text node is one fragment whatever its tabs (one a 1,024
scalars), and a copy of the
fragment's bytes keeps them. A fragment keeps no pen of its line, so
`inline::replay`, given the style of the block that laid the line
(`Line::block`'s, or the first box's where it names none; with another
style a mixed-size fragment can be refused), recovers its tabs from its
width: the first tab takes what the other scalars leave, which ends on a
stop, and each later tab meets the next stop from there. Each replayed
scalar, a tab included, names its own byte range, so a point over a tab
maps to the tab's byte. Replay must be given the layout's metrics. It
refuses (`Invalid`) a fragment whose advances cannot sum to its width,
or whose first tab would advance nothing or more than an interval;
within that, metrics that differ from the layout's are not detected for
a fragment with a tab, whose first tab absorbs the difference. A tabbed
fragment is checked before any scalar is reported, an untabbed one only
at its end, after its scalars were: a caller that must not act on a
refused fragment gathers them first. `inline::replay_until` is the same
replay with a callback that may break: it returns Ok at once, the
scalars it did not reach neither measured nor checked against the
width, and what it reported before is what `replay` reports. A painter
stops so at its clip's right edge, which a line of tens of thousands of
scalars otherwise replays whole for every paint.

**Long lines.** For the cut rules below a space means a hanging
space. Kept spaces and tabs inside decorated spans count as visible
non-spaces. Dropping one counts as a cut and one in a wrapping
mode can start the next line. `Limits::line_scalars` (`MAX_LINE_SCALARS`, clamped to
at least 1) bounds the scalars, replaced elements and inside list
marker (§5, "List markers"), which takes one slot, one line holds
pending. A line that reaches it is not refused. If the line holds a
wrap opportunity it breaks at the last one, as a word that does not fit
moves, losing nothing, unless the item that would pass the bound is a
space just after that opportunity, which hangs. Else, where that item
can wrap itself (a non-space in pre-wrap, break-spaces, normal or
pre-line, or an image there), the line breaks before it, as a word
wider than the line is split, and nothing is lost. This forced
break can leave a line of controls alone at the storage bound.
Otherwise (pre, nowrap, or a preserved space) the line is **cut**.
That item and every one after it on the line are visited and charged
work but have no fragment. Only that first item is measured, and an
image's size is always found. A soft letter alone before a run that
does not wrap gives no break point for that run. A cut line ends at
its next preserved newline or `<br>`, at the end of its sequence, or
before the next non-space that could start a line there: one that
wraps itself, or one that a space dropped where the line could wrap
precedes, with no non-space dropped between. That non-space starts a
new line, so a run that does not wrap after such a space is laid, not
lost. A line is counted
cut only once a non-space or replaced element is dropped: preserved
spaces alone past the bound would have hung, so a pre-wrap line of
spaces is laid as the line it would have been. `Layout::cuts` and
`WrappedText::cuts` report the number of cut lines, whether retained in
a window or not, and the first cut's place: the text node and byte
offset of the first item that line dropped, or a replaced element and 0
when that comes first. What is laid keeps its exact byte ranges; from
that place to the line's end there is no fragment, and before it
trailing spaces can lack one too. A run that wraps is never counted
cut. Breaks and cuts at the bound fall between scalars, not graphemes:
a combining mark can start a line, or be dropped from its base. A
text page, pre-wrap, is never cut; a 4 MiB single `pre` line lays its
first 65,536 scalars, one line charging 20.0 MiB in 23 ms, and 4 MiB of
pre-wrap spaces lays one empty line in 16 ms (release, the host of §6,
2026-11-15, medians of three). The breaks the bound adds differ from
an unbounded layout's only where a line holds more items than
`line_scalars` before its last wrap opportunity or the pane's width,
which needs a run of that many spaces, or of items that do not wrap,
or advances near zero.

**Line ends.** `Line::end` says how a line ended: `Wrap` where a
break may fall, at a space (laid, trimmed from the line's end, or
dropped past a cut), a Unicode or `wbr` opportunity or an image's or
inside marker's edge. `Split` falls
between two scalars of a word with nothing between them, where its
content wraps anywhere (or reaches `line_scalars`), the next line
continuing the word. `Newline` marks a preserved newline (CR LF as one)
or a mandatory Unicode separator. `Break` marks a `br` and `End` the
end of its inline sequence, at its
block's end or a block box inside it. A `Wrap` does not promise a
space: the white space laid between its line and the next may be none
(an edge), one, or several (pre-wrap), and a consumer copies it as
laid, past a cut only what layout dropped as space. A last `br` or
preserved newline leaves an empty line after it, ended `End`. A
consumer reads paragraphs, copy separators and selection moves from
these and `Line::block` rather than from gaps between lines: in a
whole layout a paragraph is a run of one block's lines ended by one
that ends `Newline`, `Break` or `End`, the lines of the floats and
inline-blocks it holds lying between two of them, laid after the line
they are met in (§5, "Floats", "Inline-blocks"); a window can leave
two runs' lines adjacent.

`inline::wrap_text` accepts source TextRuns, a whole-pixel width and a
StyleId for the line strut, which also sets the tab interval. It returns
bounded lines, byte/work charges and cuts.
The same internal flow can measure without retaining lines. BudgetVec growth
is admitted before allocation, including the old and replacement buffers
while they overlap. The byte model also counts conservative capacity and
allocation overhead. Pending scalar scratch is reused across block flows;
wrapping moves only the remaining word tail. Small event lists use four
inline slots before falling back to budgeted storage. One text fragment
and one replaced fragment can live directly in a line; additional
fragments use budgeted arrays. These inline values count as part of the
containing line allocation. Within one layout, the most recent ordinary
block dimensions are cached by StyleId and containing width/height;
replaced elements always read their own attributes and intrinsic size
(§5). Styling counts
the geometry-producing boxes, allowing layout to admit and allocate its
geometry array once at the exact required capacity.

Line height uses participating text scalars, replaced elements and explicit
breaks, with CSS line-height and half-leading around the baseline. A
preserved newline contributes its metrics to the line it ends. Initial
text-align supports left/start, right/end and center. Justify uses left.
Letter spacing contributes to scalar advances, clamped so an advance
cannot be negative. An HTML br uses the explicit-newline rule, including
its own metrics and the following empty line.

**Inline edges and baselines.** In a run of inline content, the left
margin, border and padding wrap with the first item and the right
edges with the last. Keep the opening and closing sides as separate
events on pending spans in tree order. The fit calculation counts
the sides even if an intervening space will hang. Once the line
ends, place the sides around the spaces that survived and give each
item its final position in one forward walk. Join adjacent text only
where the advances touch. A side consumes no extra scalar slot.
Margins can be negative. Inline vertical margins have no
effect. Vertical padding and borders paint outside the strut without
increasing the line's height (CSS 2.2 §10.8). Percentages of margins
and padding use the containing width, zero in intrinsic measurement.
Line layout and intrinsic measurement use the same item rules for
trailing spaces, wrapping and closing sides. An opening before a
hard break waits for its first item. An interrupting block ends
the run and resumes its ancestors without another opening. An empty
run on either side of that block contributes no horizontal advance.
An empty element with padding, borders or horizontal margins can
contribute an item without source bytes. If it contains only a
collapsible space, keep the sides when that space ends the line and
show the space inside the sides when content follows on the line.
Generated inline boxes use the same rules.

Carry a word's edges when it moves to the next line. A closing edge
can force a wrap, but never wraps onto a line by itself. Each line
retains the border rectangles in opening order (`Line::inlines`),
relative to the top of that line in y. The first and last slices
alone have a left and right side respectively. Keep a slice even for
an inline whose only decoration is a visible background colour, so
nested fills follow their own heights. One slice costs one fragment.
The extra arrays use the same admission as text fragments
and leave undecorated lines in their compact representation. Open and
recently closed inline spans use the caller's scratch budget. Each
visit spends work. The queue keeps the same item size by carrying
the text's source offset, byte count and rise in the text variant.

A length in `vertical-align` raises the baseline and a percentage
uses the element's own line height. Shifts accumulate in descendants.
Text-top and text-bottom use the parent's line metrics. Approximate
x-height as half an em for middle and use 0.4 and 0.2 of the parent's
em for super and sub. Top and bottom place an aligned subtree's edges
against the finished line, growing its descent then ascent where
needed. Include the root strut and the extents of its descendants
except those starting independent top or bottom alignment groups.
`Line::text_baseline` reports the resulting baseline of a text
fragment. Inline images and inline-blocks use their own baselines
before the same shift. After an intervening block resume the open
decorations on the next run in nesting order, with no new left side.
A preserved newline or br can leave the closing side on an empty
continuation. A block interrupting an otherwise empty first or last
slice can still drop the side on that slice. Relative offsets remain
deferred.

## 5. Block flow and replaced elements

display:none suppresses its subtree. Normal blocks stack vertically;
adjacent inline content forms anonymous line sequences between blocks,
including a block encountered inside inline descendants. Width, min/max
width, height, min/max height, box-sizing, padding, border widths and
margins use computed values. Percent horizontal dimensions and all
padding/margins use the containing content width. Percent heights need a
definite containing height; otherwise height is auto and percentage
min/max height has the corresponding unconstrained initial behavior.
A comparison length with a remaining percentage uses the same basis
and the same indefinite-size rules as a percentage sum. Resolve the
linear term before applying the comparison bounds.
A min-width or min-height of `auto`, td-css's initial value, is 0
everywhere it is read, as CSS 2.2's initial 0 was, but for a flex
item's `min-width` in a row or `min-height` in a column and a grid item's
minimum contribution, where it is its automatic minimum (below, "Flex",
"Grid").
Auto horizontal margins divide positive free space. Over-constrained
left-to-right boxes adjust the used right margin. Negative margins remain
signed. Adjacent block sibling margins collapse by largest positive plus
most negative; parent/child and empty-through margin collapse are deferred
and their margins add. Block relative offsets move visual geometry, not the space reserved
in flow. A box whose `position` is `absolute` or `fixed` is laid out of
flow (below, "Positioning"), and a `sticky` one where a static one would
be. Layout reports overflow and scroll ranges (below, "Scroll ranges").
The consumer owns clips, positions within ranges and stacking contexts.

**Block alignment.** Following [Box Alignment 3 §5.1.1][align-block],
a normal-flow block with `align-content` other than `normal` opens a
formatting context. Its content moves as one within its content box,
after floats and markers have contributed to its natural height.
`center`, `space-around` and `space-evenly` take half the positive
free height. `end`, `flex-end` and the `last baseline` fallback
take all of it. Other values start at the top. Use safe alignment
even for a scroll container or explicit `unsafe` (td-css drops the
overflow position). Table cells keep their vertical alignment below.
The positioning limits below apply to moved contents.

A block that may move its content keeps the lines and markers above
the window as a table does, until the outermost such move is final.
As with flex items, each moved line, box and marker costs one unit.
Move the overflow bounds and last in-flow baseline too. A flex or
grid item that aligns this way can need layout again at its used
height (below, "Flex" and "Grid").

[align-block]: https://www.w3.org/TR/css-align-3/#distribution-block

Tables are laid as grids (below, "Tables"). Inline-blocks are laid
whole in their lines (below, "Inline-blocks"). Flex containers lay
their items in rows, wrapping or not, or in a column (below, "Flex").
Grid containers place their items in rows and columns of sized tracks
(below, "Grid").
List items use block flow, with
the markers below. visibility:hidden
retains geometry and style so the eventual painter can suppress it.
Floats are placed beside the lines they shorten, and `clear` moves a
block below them (below, "Floats").

HTML img is a replaced element even when no image bytes are available,
and so is an inline drawing, the outermost SVG `svg` td-dom projects: its
subtree is its picture's, painted by the caller (td-web/DESIGN.md §10,
"Inline drawings"), so none of it, its text neither, is laid. So is an
HTML form control, `input` (a hidden one has no box), `select` and
`textarea`: what it shows, a value, a box checked, an option chosen,
is the caller's to size and paint (td-web/DESIGN.md §10, "Form
controls"), so a select's options and a textarea's text are not laid;
a `button` is not replaced, its content laid as its label, and one a
page makes inline is an inline-block (td-css's
`Element::inline_as_block`).
Its content size comes from its CSS width and height, then its width
and height attributes (an `img`'s, a drawing's and an image button's
only), then the intrinsic size the caller supplies, then
the 300 by 150 CSS px placeholder. An `img`'s attribute is read by
HTML's rules for parsing dimension values: after ASCII whitespace,
digits and an optional fraction, whatever follows ignored, so `20px` is
20; one with no leading digit (a sign, a word), or a percentage, `50.%`
among them, is absent. An inline drawing's are SVG lengths, read by
td-svg's `attribute_length` as td-svg reads the root's own size, so it
is laid at the size it is drawn at: `1em` is 16 px and `72pt` 96, at
the initial font size; a percentage, a negative or anything else, as
`20abc`, is absent, its size left to td-svg's measure. Either counts
when it is a number from 0 to td-css MAX_ABSOLUTE_VALUE (1,000,000 px).
Box-sizing applies to the CSS values; attributes and intrinsic sizes
are content sizes.

An inline replaced box sits its bottom margin edge on its line's
baseline (CSS 2.2 §10.8.1), unless the caller gives it a baseline of
its own (`IntrinsicSizes::baseline`, as td-page gives a one-line form
control's text): that many 1/64 px below its border box's top at its
intrinsic height, and half of any height it is laid past that lower,
its line centred down it. The line's baseline then passes there, the
box and its top margin rising that far above it and the rest of its
height and its bottom margin, signed as an inline-block's are, below,
so the box's text stands on the line's baseline with the text about
it. Apply the alignment of §4 to this natural baseline.

**Intrinsic sizes.** `Request::intrinsic` names the caller's
`IntrinsicSizes` lookup, `Sync` so a request stays `Send` and `Sync`,
which a layout asks once for each image box it sizes, and again for
each time a table measures that box's widths (below, "Tables") or a
flex container sizes it as an item (below, "Flex"), by the
img's NodeId and StyleId, and no other node: the style lets a caller measure
a stand-in in the image's own font. Layout holds the caller's
FontMetrics mutably while it asks, so a lookup cannot borrow them: it
answers what was measured before the layout, or measures with a handle
of its own. An `IntrinsicSize` holds an optional width and height in
1/64 CSS px, FontMetrics' unit, so neither can be NaN or infinite, each
clamped to MAX_VIEWPORT, and an optional natural ratio of two `u32`
terms, none when either is zero. The ratio is given, not derived from
the dimensions: `IntrinsicSize::picture` sets all three for a decoded
picture (`picture_px` from whole CSS px, saturating), while a caller
sizing a stand-in (td-web: an `alt` text's line, td-web/DESIGN.md §10)
gives dimensions without one, so the stand-in does not scale as a
picture would. Zero is a size: an image given 0 by 0 takes no space
beyond its margins, borders and padding. An answer of None, or no
lookup, gives no intrinsic width, height or ratio.

For a painted image, `painted_dimensions` rounds CSS dimensions to
sixty-fourths. For a ratio alone it scales the larger side to 2²⁴ and
keeps at least one unit on each positive side. `painted_box_by_ratio`
uses that retained pair to complete a box with one zero side, applying
the same viewport limit as replaced layout.

**Preferred ratios.** [CSS Sizing 4 §4](https://www.w3.org/TR/css-sizing-4/#aspect-ratio)
gives a box with `aspect-ratio` a preferred width divided by height.
An explicit ratio transfers a definite dimension through the CSS sizing
box, including padding and border for border-box, to the automatic
one. The known dimension is clamped first, the dependent one last,
and two specified sizes still win. For normal blocks with both sizes
auto the available width supplies the height. For images, both
attributes can give both sizes. Otherwise take one attribute, then
the natural width or a lone natural height, then the available width.
A ratio accompanied by `auto` gives way to a natural picture ratio.
A float or inline-block deriving its width from a definite height
keeps that width. Otherwise transfer its shrink-to-fit width to the
auto height. Fixed and absolute boxes do the same after their insets
are solved. Two definite vertical insets fill the height they leave.
Zero terms have no effect. These rules apply during initial sizing.
Flex and grid redistribution, intrinsic contributions, content-based
automatic minimums and transferred min/max constraints do not implement
the full Sizing 4 algorithm.

Without an explicit preferred ratio the ratio is the natural one, else the attributes' when both are
positive (HTML maps them to `aspect-ratio: auto w / h`), and is used
only when finite and positive. The used size follows CSS 2.2 §10.3.2
and §10.6.2, with CSS Images 3 §5.2's fallbacks to a natural dimension
and then the default:

- Both CSS dimensions set: each, clamped by its own min and max.
- One set: that one is clamped by its min and max first. With a ratio
  the other is that used value through it, else its attribute, else its
  intrinsic dimension, else 300 or 150; then it is clamped by its own
  min and max, which can distort, as CSS has it.
- Neither set: the width is the width attribute, else the height
  attribute through the ratio, else the intrinsic width, else the
  intrinsic height through the ratio, else for a ratio alone the
  containing width less the box's margins, borders and padding (§10.3.2's
  suggestion for a ratio with no size), else 300. The height is the
  height attribute, else the width attribute through the ratio, else the
  intrinsic height, else the used width through the ratio, else 150.
  With a ratio, min and max sizes then resolve by §10.4's table, which
  keeps the ratio where the constraints allow; without one, each
  dimension is clamped alone.

The table's rows are taken on the tentative size, unclamped, as §10.4
writes them: each fixes one side at its bound and derives the other
through the tentative size's own ratio, which is the ratio above unless
two attributes disagree with a picture's, and is the ratio above where a
side is zero and the size has none of its own. Where both sides are
over their maxima, or both under their minima, the side fixed is chosen
by that ratio (the width's maximum through it against the height's
maximum, the height's minimum through it against the width's minimum).
Both sides are then clamped by their min and max, a minimum winning
over a smaller maximum, so a size with a zero side still meets every
bound it can. Two attributes beside a picture of another ratio keep
their own proportions, and the picture's ratio applies where the
tentative size is on it or a dimension is auto: `<img width=300
height=300>` with a 4:1 picture under `max-width:500px` is 300 by 300
at `max-height:300px`, 299 by 299 at 299 px and 200 by 200 at 200 px,
continuous as the bound tightens, where a browser, keeping both
attributes as hints, lays 300 by 200 at the last.

A replaced box's intrinsic widths, which a float, an inline-block or a
table cell shrinks to, are its size so laid with no containing width.
A ratio alone stretches to none, so contributes nothing and is laid 0
there, as Blink's `StretchFit` and Gecko's `IntrinsicISize` have it;
under a percentage width, which has no basis there, a picture with no
natural width or height contributes 300, the default object size's
width, as Blink's does, and is laid that share of it.

Every size derived through a ratio, and every side the rules above
return, is clamped to 0 to MAX_VIEWPORT; a ratio is finite and
positive, so no product or quotient of a finite size is NaN, and a
hostile ratio, from a caller or from attributes such as `width=1000000
height=0.000001`, costs only the box it sizes. Boxes are bounded each,
not together: enough images at MAX_VIEWPORT still pass MAX_COORDINATE
and refuse the layout, so a picture arriving can turn a page that laid
out into one that is refused on its relayout.

HTML maps the attributes to presentational `width` and `height` hints,
which any author `width` or `height` overrides, `auto` included. td-css's
computed style cannot tell `auto` from no declaration, so td-layout
treats the attributes as a fallback for an auto dimension, which departs
from a browser toward the common responsive sheet,
`max-width:100%; height:auto`: a sheet that sets one dimension alone
gets the other through the ratio rather than from its attribute, and
`<img width=1200 height=800>` under `max-width:100%` at 500 px is 500 by
333, its ratio kept, where a browser whose sheet does not say
`height:auto` keeps the height attribute and lays 500 by 800. A test
holds the rules with no lookup against the attribute rule written out
on its own (CSS over the attributes, the attributes' ratio for an auto
side, 300 by 150, each side clamped alone) wherever the attributes give
no ratio or no bound applies, against the same attributes given as a
picture's size where both do, and against values worked by hand for a
row of each kind.

The lookup belongs to the request, not the styled document: no style,
box or geometry count depends on it, so a changed intrinsic size needs
another layout of the same styled document, not a cascade, and that
layout equals one of a fresh build. The lookup is the caller's code and
is not timed or charged; the image box it answers for is charged its
work as before. Inline images are atomic; wrapping modes allow a break
before or after them. No image decode or load can change geometry inside
a layout call. SVG/MathML remain excluded with the td-dom projection;
object and embed have no content-specific renderer.

`Limits::canvas` opts into HTML canvas replacement. It leaves the
element and its children in the DOM for selectors. Each visible canvas
generates an image box and skips its descendants during box generation.
The caller gives the bitmap dimensions as its intrinsic size, including
for a clear bitmap. CSS can size the box independently. The attributes
set the bitmap size through the caller and supply no second layout hint.
The default keeps laying out the fallback content.

### Scroll ranges

`Layout::scroll_ranges` reports the padding box and the furthest
horizontal and vertical offsets in CSS px of each non-replaced box
that scrolls or requests a bar. The root scrolls with the viewport.
When the root has visible overflow on both axes, its HTML body
child also leaves scrolling to the viewport. Tables, inline tables,
rows, columns and their groups have no ranges.

The entries name geometry indices in geometry order. On each axis
td-css's computed `auto` gives a range when content extends past
the end of the box. `scroll` always gives
one, even with zero travel. Other values give none. A box with neither
range has no entry. This query leaves the layout, including its page
overflow, unchanged.

The consumer supplies its lookup of an element or pseudo-element's
geometry and of a geometry's outer clip parent. The latter is the
nearest ancestor with geometry for an ordinary box, the containing
block for an absolute box and none for a fixed one (see "Positioning").
A parent follows its children in the postorder array. This keeps
scrolling and painting on the same ancestor chain.

A block takes in the bottom edges of its lines, the right edges of
their text and the right and bottom edges of pictures. An inside list
marker contributes its right and bottom edges to its item, an outside
one to the item's clip parent. In postorder each box contributes its
border box to its clip parent, and on a `visible` axis also the content
extending past that box.

In-flow content extends the range by its distance beyond the content
edge, keeping the trailing padding in view at the end. An absolutely
positioned child is laid against the padding box, so only its extent
beyond the padding edge adds travel. The same edge applies to its
outside marker. Distances round to the nearest
1/64 px so a rounding error at a flush edge cannot create a bar.
Overflow before the left or top edge has no negative travel. Ink
overhangs, shadows and trailing margins alone do not extend a range.

The query needs a whole layout. A request with a window sets
`Layout::windowed` and the query then returns `Error::Invalid`.
The marker count of the styled document alone cannot say whether
the result is complete. A table column can contain a styled list
item that lays no marker even without a window.

The query scans for `auto` or `scroll` first. If found, it makes one
lookup per line and marker and one per geometry, plus one per outside
marker for its clip parent. Each geometry uses one pair of transient
edge coordinates. Scratch and output use the caller's budget,
separate from `Layout::output_bytes`.
The pass has its own work count under the styled document's limit,
with cancellation as in §3. Failure leaves no partial ranges.

### List markers

A box whose computed display is `list-item` and that is not replaced
generates a marker, unless its `list-style-type` is `none`, from the two
longhands td-css computes, `list-style-type` and `list-style-position`
(td-css/DESIGN.md §4, with the `list-style` shorthand). There is no
`::marker` rule, no `list-style-image`, no `counter-reset`,
`counter-increment` or `counter-set`, and no `marker-side`: the marker
is drawn in its item's style, from its item's ordinal and type. A
replaced element with `display: list-item`, as an `img` may have, is
neither owned nor numbered and draws no marker. HTML_UA_CSS lays out
lists as HTML §15.3.7 (Lists) does (td-css/DESIGN.md §4): `dir` and
`menu` like `ul`, a list inside another list without block margins,
`ol` decimal, `ul`, `menu` and `dir` disc, and nested lists' bullets: a
`ul`, `menu` or `dir` inside any list is circle, inside two square, an
`ol` decimal at any depth. The `type`
attribute of `ol`, `ul` and `li` is a presentational hint, which td does
not map (td-web/DESIGN.md §10, "Out"), so `<ol type=a>` counts in
decimal.

**Numbering.** The ordinal is HTML's ordinal value of an owned list
item ([HTML §4.4.8](https://html.spec.whatwg.org/multipage/grouping-content.html#the-li-element)),
the implicit `list-item` counter of
[CSS Lists 3 §4.6](https://www.w3.org/TR/2020/WD-css-lists-3-20201117/).
An item's list owner is its closest `ol`, `ul` or `menu` ancestor, at
any depth, else its parent; an item in `display: none` is not owned, an
item whose type is `none` is and takes its number. An `ol`'s starting
value is its `start` attribute, else, when `reversed`, its count of
owned `li` elements, else 1; any other owner starts at 1. In tree order
each owned item takes the owner's next number, an `li`'s `value`
attribute resetting it first, and the next number is one more, or one
less in an `ol` with `reversed` (CSS maps only `ol[reversed]` to a
reversed counter, so `reversed` on a `ul` does nothing). Integers are
parsed by HTML's rules for parsing integers (whitespace, a sign, the
digits to the first non-digit) and, like every step, clamped to `i32`:
CSS Lists 3 §4 clamps a counter at the range its UA keeps rather than
letting it overflow, so `start=99999999999` numbers every item
2147483647. Nested lists number independently, each its own owner;
an item nested in another item without a list between them belongs to
the outer list.

HTML's ordinal value is not CSS Lists 3's implicit counter in every
corner, and td follows HTML. A reversed `ol` without a start counts its
owned `li` only, where CSS counts every list item:
`<ol reversed><li>a<div style=display:list-item>b</div><li>c</ol>`
numbers 2, 1, 0, CSS 3, 2, 1. A `value` in a reversed `ol` leaves the
start at the count, where CSS §4.4.2 counts down to the first one set:
`<ol reversed><li>a<li value=7>b<li>c</ol>` numbers 3, 7, 6, CSS 8,
7, 6. And an item outside any list is its parent's, where CSS's
counter runs on through its following siblings' subtrees:
`<div><li>a</li><section><li>b</section><li>c</div>` numbers 1, 1, 2,
CSS 1, 2, 3.

The styled document numbers its items once, during box generation, so a
relayout does not: owners are a stack opened at an owner's box and
closed when its subtree is done, and a reversed `ol` without a start
fixes its items' numbers when it closes and knows its count, through a
scratch list of those items. The owner stack, at most one owner an
ancestor and so bounded by the tree's depth, and that scratch list, at
most an entry a list item and so bounded by `MAX_BOXES`, are transient
scratch charged to no limit, as layout's waiting outside markers are
(at most one an open item, bounded by `MAX_DEPTH`); all three fall
within `WORKING_BYTES`. Each list-item box keeps a 16-byte record,
its box and ordinal, charged to the styled document in the doubling
steps a layout's arrays are (§6, "Text pages"), against `Limits::bytes`
(`MAX_PAGE_BYTES` by name); `StyledDocument::ordinal(BoxId)` reads it,
`list_item_count()` and `marker_count()` count them. A page without list
items keeps none.

**Text.** `MarkerKind` is the type, `MarkerKind::text(ordinal)` the
marker string of CSS Lists 3 §3.2, the predefined counter style's
representation and its suffix, in a `SmallText` of at most
`MAX_MARKER_BYTES` (17), with no allocation:
[CSS Counter Styles 3 §6](https://www.w3.org/TR/2021/CR-css-counter-styles-3-20210727/)'s
`disc` (U+2022), `circle` (U+25E6) and `square` (U+25AA) and a space;
`decimal`, and `decimal-leading-zero` padded to two symbols with the
negative sign counting toward the pad, then `. `; `lower-roman` and
`upper-roman` from 1 to 3999, their range, and `lower-alpha` and
`upper-alpha` (or their aliases `lower-latin` and `upper-latin`) from
1, bijective base 26, each falling back to decimal outside its range,
as each style's fallback is decimal. The longest is `MMMDCCCLXXXVIII. `
(3888); decimal's is `-2147483648. `, alphabetic's seven letters
(`fxshrxw. `, 2147483647). Text is measured in its item's
style, letter-spacing included, a work unit a scalar; a bullet of the
style and type measured last, or the same number, is not measured again
but charged as if it were.

**Outside**, the initial position, the marker hangs: its end abuts its
item's border-box start edge (with the item's relative offset), and its
baseline is the baseline of the first line laid within the item at any
depth, a nested block's first line included. It takes no line width,
adds no line height and stays where text-align moves the line: the
line's fragments are exactly those of the same item with no marker.
Items whose first lines coincide share the line, outermost first,
as `<ul><li><ul><li>x` draws two bullets beside `x`. An item that lays
no line (empty, only collapsible spaces, only blocks without lines)
puts its marker at the top of its content box, with no line, and its
content box is at least the marker's line height tall, as Chromium does;
a block image in the item keeps its own height. A marker counts toward
the layout's overflow, so one hanging past the page's start widens it,
with a line or without. Its baseline is its line's, so a relatively
positioned child holding that line moves the marker by its top offset
but not its left one, whose end stays at the item's edge; Chromium
places the marker at the child's static position, unmoved by either.
CSS Lists 3 §3.5 leaves the position undefined.

**Inside**, the marker is an atomic inline leading its item's first
inline content, as CSS Lists 3 §3.5 places it before the item's
contents: it takes its width on the first line, sets that line's
height with its item's metrics, moves with text-align, and is followed
by a wrap opportunity where its item's white space wraps, as its text
ends in a space. A word that does not fit beside it moves whole to the
next line, and later lines start at the content edge, not under the
text. Collapsible spaces after it are dropped as at a line's start, a
deviation from strict CSS, which keeps one since the marker's own space
is preserved and so does not collapse what follows it. An item
whose first child is a block, or that has no inline content, lays the
marker as a line of its own before the block, as browsers do. It
shares the scratch slot of an image, so a pending item is no larger,
and takes one of the line's `line_scalars` slots (§4, "Long lines").

**Fragments.** A `MarkerFragment` names its item (the element, never a
text node), its `ordinal`, `kind`, `inside` and `style`, its line's
index in `Layout::lines` (`line`, None for an item that laid none), and
its own box: `x`, `y`, `width` and `height` from its style's line
metrics, and its absolute `baseline`, which is its line's. Its text is
`text()`. It has no byte range: `inline::replay` takes only a
`TextFragment`, no fragment holds marker text, and a marker's place in
copied or found text is the consumer's (td-web/DESIGN.md §10, "Places,
find, selection and links"). Markers live in `Layout::markers`, not in
a line, so a line stays 136 bytes and a page without list items pays
nothing; those with a line are in line order, outermost first, and one
without is added when its item ends. A layout without a window admits
`marker_count()` markers at once, as it does its geometry, at 72 bytes
each charged twice; a windowed one keeps a marker where it keeps its
line, or where the window meets a marker with no line, and grows its
array as lines do. Each marker counts toward `MAX_FRAGMENTS`.

**Measured.** Release, the host of §6, deterministic metrics, pinned to
one CPU, 2026-11-15. Pages without list items do not slow: interleaved
with a build of the crate without markers, medians of nine rounds of
nine layouts, 2 MiB prose 45.6 ms without and 45.5 with, one word 44.4
and 44.1, blocks 62.9 and 62.6; styling is §6's. With list items the
markers cost their measurement: `<ol>` and 100,000 `<li>item text`
lay out in 44.3 ms without markers and 57.2 with, and style in 380 and
395 ms. 200,000
empty items, within td-html's `MAX_NODES` (262,144) only without a text
node each, style in about 790 ms, admitting 74.4 MiB while
construction runs and holding 53.8 MiB of tree and styled after, and
lay out decimal markers in 49 ms (bullets 33 ms, none 28 ms), charging
156.4 MiB with the tree and styled document (129.0 MiB without
markers), 3% of
`MAX_LAYOUT_WORK`. Inside, each of those markers lays a line, and the
lines' 68 MiB step refuses the layout `Limit("MAX_PAGE_BYTES")`; 131,000
items of one letter, which lay a line each anyway, charge 162.6 MiB
with markers either way and 144.6 without (charges after §2's split).

### Generated content

An element laid as a block or an inline box, not a replaced one,
generates boxes for its `::before` and `::after` when td-css selects
one (td-css/DESIGN.md, "Pseudo-elements") with a `content` list
(td-css/DESIGN.md, "Generated content") and a display other than `none`
([CSS 2.2 §12.1](https://www.w3.org/TR/CSS22/generate.html#before-after-content)):
the `::before`'s as its first child, before its DOM children, the
`::after`'s as its last, after them. Each is a box of its display,
`Inline` for `inline` and `Block` for any other, and in it, unless the
list gives no text, a `Generated` text box holding it. Both carry the
pseudo-element's style, name the originating element and say which
pseudo-element they are (`BoxNode::pseudo`, and `BoxGeometry::pseudo`
on a block-level one's geometry, by which a consumer nests it in its
element's and paints it in its place, td-web/DESIGN.md, "Painting").
So a pseudo-element is laid as an element of its display: inline text
in its element's line, a block with its own line, margins, borders,
padding and size, a float, an inline-block, a table, or a flex or grid
item, td-css blockifying it under a flex or grid container; and the
clearfix `::after`, an empty block or table that clears, holds its
element's floats ("Floats"). `content: normal` or `none`, a
pseudo-element no rule selects, and `display: none` generate nothing,
`content: ""` an empty box. An absolutely or fixed positioned
pseudo-element is laid out of flow as any such box is ("Positioning"):
a badge, `.b::after { content: "3"; position: absolute; top: -4px;
right: -4px }`, sits on its element's corner. An `img`, an inline drawing, a form control and a `br`
have no pseudo-element boxes, nor have the elements browsers replace
by what they embed (`iframe`, `object`, `embed`, `video`, `audio`,
`canvas`), even when laying out their fallback content, nor has
anything in a subtree laid as none. An `iframe` has none to lay: its
children, unparsed markup, make no boxes whatever its display. A pseudo-element whose display is
`list-item` is laid as a block, neither numbered nor given a marker.
`content` on an element itself is ignored.

**Cascade.** While cascading, after an element's own style, the styled
document asks td-css for its two pseudo-elements' styles, but only
when its style set selects a pseudo-element at all
(`StyleSet::has_pseudo_rules`), so a set whose sheets name none pays
nothing; HTML_UA_CSS names `q`'s, keyed by tag, so on a page without
a `q` or author pseudo-element rules a probe is one tag lookup in each
pseudo-element's buckets, td-css building nothing past it. 2 MiB of
`<div><p>` (131,000 elements) styles in 361.7 ms with those rules and
346.5 ms without, its cascade work 19,660,578 units against
19,398,438 (release, fastest of seven, a loaded host, 2026-12-09). A
probe td-css answers None, no rule declaring `content`
among those its own buckets gather and match (a `*::before` reset of
`box-sizing` declares none), is charged its units without an
element's 64 ("Cascade work"); one that computes a style is charged
as an element. Each pseudo-element that generates is recorded, its
element, which and its interned style, in doubling steps, as
construction's scratch under `Limits::bytes`, and sorted once the
cascade ends. The box array is then reserved for two more boxes each,
charged with the styled document, and the link map's slots with the
scratch.

**Text.** Box generation makes a pseudo-element's boxes where tree
order meets them and appends its list's text, item by item, to one
generated text the styled document keeps: a string; for `attr(name)`
the originating element's attribute of that name (td-css lowercases
the name, as HTML's parser does attributes'), nothing where it has
none; and for the quotes the mark `quotes: auto` gives English, which
td-css does not compute, so a page's `q { quotes: none }` is not
honoured: `open-quote` shows the mark for the current depth and
deepens it; `close-quote` above depth 0 shallows it and shows that
depth's closing mark, and at depth 0 changes nothing and shows
nothing; `no-open-quote` and `no-close-quote` step the depth unseen.
Depth 0's marks are U+201C and U+201D, every deeper one's U+2018 and
U+2019 ([CSS Generated Content 3
§3](https://www.w3.org/TR/css-content-3/#quotes)), the depth one
count over the page's pseudo-elements in tree order, those that
generate a box alone: a quote keyword in a pseudo-element left
ungenerated (`q::before { content: open-quote; display: none }`) does
not step it, and one laid out of flow does. A `content` value's strings are bounded by td-css's
MAX_CONTENT_BYTES, but an `attr()`'s text is the attribute's, as long
as td-html let it be: it is bounded only by the page's byte limit,
against which all generated text is charged. The text's capacity is
charged in doubling steps against `Limits::bytes` as list items are,
with each
generated text box's record, its box and byte range, beside it;
`StyledDocument::generated_text(BoxId)` reads one. A pseudo-element's
box is one below its element in `MAX_DEPTH` and its text box two, and
both count toward `MAX_BOXES`. A page that asks for more is refused
by name, as any page is.

**Laying.** A generated text box is laid as a text node is: its
scalars wrap, collapse white space and measure in its style,
letter-spacing, white-space and line-height included, across its
edges with the text around it, and a float, an inline-block or a flex
item shrinks to fit them. Its fragments are generated `TextFragment`s
("Public data and source identity"), a fragment never running across
two generated text boxes, though an empty element's `::before` and
`::after` adjoin in the generated text, nor into DOM text; a window
keeps them with their line and every move of a line moves them. A
line cut in one ("Fonts and inline flow", "Long lines") is placed at
its element and offset 0, as a replaced element's.

**Generated text holds no place.** A consumer paints it, in its own
style, but finds, selects and copies none of it (td-web/DESIGN.md,
"Places, find, selection and links"), as browsers keep generated
content out of a selection and of find; a line of generated text alone
lays no piece.

Counters and images in `content` are invalid in td-css, so their
declarations are dropped, and `quotes` is not computed. There
is no `::marker`, `::first-line` or `::first-letter`. An inline
pseudo-element takes the edges and alignment of §4.

### Floats

A box **floats** when its computed `float` is left or right and it is a
block, which td-css's blockification makes a floated inline, or an
image laid as a block, and its display is not a table's: a floated
table keeps its place in flow, as before. The root never floats.
`StyledDocument::has_floats` says whether any box floats, set while
boxes are generated, so a page without one takes none of what follows:
its geometry, lines, work and charges are those of a layout without
floats. The references are CSS 2.2 [§9.5][floats], §9.4.1's block
formatting contexts and §10.3.5's shrink-to-fit width.

[floats]: https://www.w3.org/TR/CSS22/visuren.html#floats

**Formatting contexts.** Floats belong to the block formatting context
their box is in, and a context's floats shorten only the lines of
blocks in it, not those in a context nested in it. Contexts are rooted
by the root, each float, each table cell and caption, each flex
container and flex item (below, "Flex"), and each block whose
`align-content` is not `normal` or whose `overflow-x` or `overflow-y`
is neither `visible` nor `clip`. td-css has no `flow-root`.
A root's auto height reaches its floats' bottom margin
edges (§10.6.7); an ordinary block's does not, and its floats hang out
of it, shortening lines after it.

**Placement.** A float is laid as a context's root at its used width:
its set width, or, auto, min(max(min-content, room), max-content)
within its min and max widths, where room is its containing block's
width less its margins, borders and padding, and min- and max-content
are measured as a table cell's (§5, "Tables"); an image floats at its
replaced size. Its margins are as computed, auto ones 0, and never
collapse. Its margin box is then placed (§9.5.1): no higher than the
top of the line it is met in (between blocks, the flow's y past the
margin pending), than an earlier float's top in its context, or, with
`clear`, than the floats it clears; and from there at the first y
where its width fits between its containing block's content edges less
the margin boxes of its context's floats overlapping its height, left
floats' right edges and right floats' left edges, at that room's left
edge, or right; where no float overlaps it is placed at the edge,
overflowing if it is wider. Since every earlier float's top is no
lower than that start, the room is narrowest at its top. Widths are
compared with rooms in whole 1/64 px, as a table's cells are (below,
"Tables"), so floats whose percentages sum to their container's width
fit beside each other at any fractional x. A margin box narrower than
nothing (negative margins) excludes nothing, and a right float's right
margin edge still meets the room's. A float met within a line goes on
that line where it fits beside what the line holds so far, which then
starts past it or ends before it, and no float met earlier in the line
waits; one that goes lower anyway, past other floats, is placed there
at once, unless one met earlier waits; any other waits for the next
line's top, after those before it.

A float's height is known only once it is laid, and its layout does
not depend on where it goes, so each float an inline sequence holds is
laid first, at the sequence's start and its container's left edge, and
moved, its boxes, lines, markers and own overflow, to where the
sequence places it, as a table cell's content is moved by its
alignment. Its boxes therefore come before the sequence's lines, in
postorder as ever. Its lines, and the markers on them, are then moved
to follow the line of the sequence on which what came before it was
laid (wherever that went: a word the float was met in that wraps takes
it to the next line), or to precede the next line where nothing did or
what did was dropped (spaces at a wrap), in one pass that moves each
line and marker once. So lines lie in the tree order of their
starts, a float's lines starting and ending between two places of the
line it was met in and following that line, markers stay in line
order, and lines are not in y order around a float, as around a table
(§5, "Tables", "Output and lines"). A table cell's baseline, and the
first line it keeps whatever the window, is that of its first line in
flow, not of a float laid before it. While a sequence with floats
is laid, its lines and its floats' are kept whatever the window, as a
table's are (a float only moves down from where it was laid, so a line
starting below the window stays dropped), and the outermost such
sequence, or table, keeps only the window's once they are moved. A
windowed layout equals the filtered whole one.

**Lines beside floats.** A line takes the room its context's floats
leave between its block's content edges over its top and the block's
own line height (its strut), so a line taller than the strut, with a
large image or font, may overlap a float below that. It starts at the
room's left edge and text-align moves it within the room; tab stops
are measured from that start, not from the block's edge, where a left
float shortens the line. A line whose first unbreakable piece (a word,
an image, or a run that does not wrap) does not fit moves down to the
nearest bottom of the floats beside it, until it fits or none shortens
it (§9.5). A word wider than the whole line then overflows or splits
according to its wrapping policy.

**Clear.** A block's `clear` puts its border box's top no higher than
the bottom margin edge of each earlier float on those sides in its
context. Clearance does not change how its margins collapse with those
above: its top is the larger of where they put it and the floats'
bottom. Only a block's `clear` is read: a `<br>`'s is not, nor an
inline `::after`'s. So a block holding only floats has no height from
them unless it roots a context or ends in a block that clears them, as
the clearfix `::after { content: ""; display: block (or table); clear:
both }` is (below, "Generated content").

**Roots beside floats.** A context's root in flow, a block with
`overflow` neither `visible` nor `clip`, does not overlap the floats beside its
top: it is sized in the room they leave there, its auto width that
room's and its percentages resolved against it, where its margin box
fits, else it moves down to the nearest float bottom until it fits or
none is beside it. Its height is unknown when it is placed, so a float
lower than its top that started beside its lower part (one that went
down to fit) may overlap it. A block-level picture is placed so too
(CSS 2.2 §9.5), opening no context and keeping the size its container
gives it, its percentage margins the container's: beside the floats if
its margin box fits, its auto margins sharing the room they leave,
else below. A table beside floats is laid
where it is, overlapping them.

**Measured widths.** In an inline sequence measured for a table cell
or a float's width, a float is no wrap opportunity, as it is none when
laid: its own min-content width is a piece of its own, and its
max-content width is added to its line's with any space before it,
which the line's pen holds when the float is placed.

**Bounds.** Each open context's placed floats are a budgeted list,
charged with the layout's output as it grows, as are the floats laid
and not yet placed and the contexts open. A context places its floats
in the order of their tops, none higher than an earlier one's, and
queues them so, each with the lowest bottom of those queued up to it.
Its lines (with a root in flow, laid where its lines are) and its float
placements are two views asking for room, each mostly at a y no higher
than the last: each takes a float from the queue when it asks at or
past its top, and lets it go when it asks below its bottom, so a query
visits, a unit of work each, the floats it has reached and not passed,
not every float below it however far the other has gone. A view asking
above where it last asked (past a negative margin, or after a block
whose set height is less than its lines') takes back, by one binary
search of those lowest bottoms, the floats from the first reaching
below it, visiting them again; placements never rise. A clear reads
the lowest bottom on each side, which the context keeps. Placing a
sequence's floats' lines after the lines they were met in visits each
of the sequence's lines and markers twice, a unit each, its scratch
of four bytes each charged while held and given back; a float met
before any of its sequence moves nothing. Three shapes cost more than linear, each charged and so
refused by name past MAX_LAYOUT_WORK: floats side by side, each placed
past all those before it; many tall floats overlapping, each line
beside them visiting them all; and auto-width floats nested d deep,
each measuring its content, d measures of the innermost, as nested
tables do (§5, "Tables", "Bounds").

**Measured.** Release, the host of §6, §6's deterministic metrics, at
1280 px, under a load average of 6 to 11 (2026-11-23), interleaved
with the build before floats. The 2 MiB prose, word and blocks shapes
do the same work and charge the same as before, to the unit and the
byte. Prose and one word take the same time or up to 3% more
(medians of fifteen and twenty-five rounds of nine layouts, before and
after: prose 55.2 and 55.1 ms, then 52.9 and 54.5; one word 53.4 and
53.2); blocks, a run of inline content each, is 3 to 6% slower
(forty-one rounds: medians 79.4 and 82.0 ms, fastest 65.4 and 68.8;
twenty-five: 74.8 and 79.0), about 40 ns a block, which the float
paths, out of line, leave in the branches that skip them and a larger
line flow. 2 MiB of paragraphs each led by
a 40 px image floated left and three lines' words lays 14,170 lines
beside them in 48 ms (3,347,477 work, 73.2 MiB charged), where in flow
they took 28,339 lines; 2 MiB of 40 px floats each clearing the last,
a one-line paragraph after each, so the floats pile up below the
lines, in 37 ms (786,454 work, 108.5 MiB); 2 MiB of zero-width floats
side by side, some 44,000, is refused `Limit("MAX_LAYOUT_WORK")` in
109 ms.

**Painting.** Geometry stays in postorder. `StyledDocument::is_float`
says whether a box's geometry was laid for a float, by the rule above,
so a painter can paint floats after the in-flow blocks of their
context, as CSS does (td-web/DESIGN.md §10, "Painting").

### Inline-blocks

A box is an **inline-block** when it is a block, not the root, whose
computed display is `inline-block`, an **inline table** when it is
`inline-table`, an **inline flex container** when it is `inline-flex`,
or an **inline grid container** when it is `inline-grid`; what follows
says inline-block of all four but where it names the others. td-css
blockifies a floated one, and the root (an inline table into a
block-level table, which keeps its place in flow, above, "Floats"), so
none floats; an image whose display is `inline-block`, `inline-table`,
`inline-flex` or `inline-grid` is an inline image.
`StyledDocument::has_inline_blocks` says whether any box is one, set
while boxes are generated, so a page without one takes none of what
follows: its geometry, lines and work are those of a layout without
inline-blocks, and its charges too, but for its floats' items, smaller
than they were (below, "Bounds"). `has_nested_lines` says whether floats
or inline-blocks may put lines within another line. The references are
CSS 2.2 §9.2.2's atomic inline-level boxes, §10.3.9's width, §10.6.6's
height and §10.8.1's baseline, and §17.4's inline table.

**Model.** An inline-block is an atomic inline: its content is laid as
a block formatting context of its own, which holds its floats as a
float's does (above, "Floats", "Formatting contexts"), and its margin
box is one piece of its line that nothing breaks. Its layout does not
depend on where its line puts it, so it is laid as a float is (above,
"Placement"): each inline-block an inline sequence holds is laid
first, at the sequence's start and its container's left edge, at its
set width or shrink-to-fit (§10.3.9 sizes it as §10.3.5 does a float,
measured as a cell's content is), its auto margins 0, its height its
content's or its set one within its min and max heights, reaching its
floats' bottoms (§10.6.6 takes §10.6.7's). An inline table is laid
there by its table, as a block-level one is (below, "Tables"), at its
set width or its columns' within the room its margins leave, which is
shrink-to-fit, but its auto margins 0, not centring it; its margin
box, its captions' included, is its table's. The sequence queues it as
an item of its margin box's width, and as the line holding it is laid,
retained or not, records where that line puts its margin box's top
left, after text-align and beside any float shortening the line; its
boxes, lines, markers and own overflow are then moved there, as a
float's are. Its lines, and the markers on them, follow the line
holding it, as a float's follow the line it was met in, so lines lie
in the tree order of their starts, an inline-block's starting and
ending within the line holding it, and one nested in it within its
holder's. That line keeps a placeholder, a `ReplacedFragment` of its
border box as drawn, its own relative offset with it, with `atomic`
set (the flag fits the fragment's padding: it
stays 48 bytes), which counts toward `MAX_FRAGMENTS`, has no picture
and draws nothing: a consumer draws the inline-block's box and its
lines. Its geometry follows its content's in postorder, before the
sequence's lines, as a float's.

**In its line.** It has a wrap opportunity on each side where its
parent's white space wraps, as an inline image has its own: it moves
whole to the next line where it does not fit the room left, and
stands alone on a line it is wider than; where its parent does not
wrap it stays on its line whatever its width. Collapsible spaces
around it collapse to one on each side, laid, as around an image, and
inside it at its edges as at a block's. A line cut at
`Limits::line_scalars`, or holding that many items, ends before it,
with a `Wrap` end, rather than dropping it, since its box and lines
were laid and must be placed: what follows it on a cut line is laid
from it on. Its line's start is reported in flow (`LineSink::measure`),
before any relative offset, since its boxes were laid with the offset:
an offset on its container moves it once.

**Baseline.** Its line applies `vertical-align` (§4) to the following
natural baseline. Its baseline is that of its last
line box in flow at any depth, a nested block's included, else, where it
lays none or its `overflow` is neither `visible` nor `clip` (which, like
`visible`, makes no scroll container), its bottom margin edge (§10.8.1).
An inline table's is its first row's (§17.4), as §17.5.3 defines a
row's: where any cell starting and ending in it is baseline-aligned, the
baseline those cells were aligned to (below, "Tables", "Rows and
cells"), else the bottom content edge of its lowest such cell, the row's
bottom less that cell's bottom padding and border; where it has no row,
or its first row no such cell, its bottom margin edge. An inline flex
container's is its first baseline (below, "Flex", "Baselines"), else its
bottom margin edge; an inline grid container's is its first item's in
grid order (below, "Grid", "Inline grid and baselines"), else its bottom
margin edge. A cell spanning rows is left out, where §17.5.3 lets a
baseline-aligned one set its first row's baseline, as td-layout lays
such a cell at its top (below). Its captions are not its rows, and its
`overflow` is not read. A line's height takes its margin box above and
below that baseline, either part negative where its margins make it so,
which grows no line, as it takes an image's margin box above its
baseline. Lines of floats, of an inline-block nested in it and of a
table in it are not its lines: tables keep the last baseline as they
found it, a departure, as browsers take a table's last row's. A table
cell's baseline is that of its first line in flow, the line holding an
inline-block, not the inline-block's own.

**Measured widths.** In an inline sequence measured for a table cell,
a float's or an inline-block's width, an inline-block contributes its
own min- and max-content widths with its margins, borders and padding,
as a float does, an inline table its table's (below, "Tables",
"Widths"); where its parent wraps, with a wrap opportunity each
side, its min-content width a piece of its own and its max-content
width added to its line's with any space before it; where its parent
does not wrap, its min-content width is added to the piece around it
that nothing breaks and its max-content width to the line.

**Departures and later increments.** A table never gives an inline-block's baseline,
but an inline table gives its own. Its lines are their own block's
paragraphs, between two places of the line holding it: td-web reads its
text where it lies in that line and the line's paragraph as going on
past it, but finds nothing across it (td-web/DESIGN.md §10, "Places",
"Find").

**Bounds.** It takes the floats' paths: an item laid apart is 136
bytes (160 before inline-blocks, a float's too: an inline-block's
border box is read from its last box, its output's ranges are u32
pairs and where it was placed is NaN until it is) in a budgeted stack
charged with the layout's output as it grows (each sequence's dropped
when it is placed, its charge kept); a line emitted in a
sequence holding an inline-block visits its items once more to place
them, a unit each; placing the items' lines after the line holding
them visits each of the sequence's lines and markers twice; moving one
visits its lines, boxes, markers and fragments once. Its shrink-to-fit
width measures its content, so inline-blocks of auto width nested d
deep measure the innermost d times, as nested floats and tables do:
charged, and refused by name past `MAX_LAYOUT_WORK`. Its layout is no
deeper than its box's, which `MAX_DEPTH` refuses first. An inline
table is measured and laid, and bounded, as a block-level one is
(below, "Tables", "Bounds").

**Measured.** Release, the host of §6, §6's deterministic metrics, at
1280 px, under a load average of 3 to 5 (2026-11-24), interleaved with
the build before inline-blocks, pinned to one CPU. The 2 MiB prose,
word and blocks shapes do the same work and charge the same as before,
to the unit and the byte, and take the same time within run-to-run
noise (medians of twelve rounds of nine layouts, before and after, in
three interleaved passes: prose 54.5 and 55.7 ms, 54.8 and 54.1, 55.5
and 56.1; one word 54.1 and 54.6, 52.4 and 53.3, 54.6 and 54.1; blocks
78.3 and 79.2, 79.7 and 80.2, 85.8 and 85.1); 2 MiB of paragraphs
each holding a float lay the same lines and work, charging 48 bytes
less. With inline-blocks, laid before as blocks splitting their lines
(medians of five rounds of five, two passes), charged with the tree
and styled document against the 224 MiB `MAX_PAGE_BYTES`, the item
stack and the lines holding inline-blocks the largest new terms: one
2 MiB paragraph of 69,904 `aa <span>bb cc</span> ` lays 73,899 lines
in 78 ms (69 before, 139,809 lines), 3,287,581 work, charging 192.0
MiB (167.4 before); 87,376 `<b>x</b> ` in one paragraph, 79 ms (47),
189.9 MiB (129.5); 65,532 of the first unit, 88 ms (41), 163.8 MiB
(123.7); 123,361 empty ones of 4 px between words, as many as
td-html's `MAX_NODES` admits beside a text each, 80 ms (88), 174.2
MiB (143.8); 36,157 paragraphs each holding one, 91 ms (72), 115.3
MiB (107.6). The densest, 131,064 `<b>x</b>` in one paragraph, as
many as `MAX_NODES` admits, laid before as blocks in 140.5 MiB, is
refused `Limit("MAX_PAGE_BYTES")`: the lines holding them take the
line array past 2^17 lines, whose growth is charged at twice its
capacity (130,000 lay 130,823 lines, charging 193.2 MiB). Measured
with the 200-byte item and before placing charged a unit for each
inline-block: 29,537 units of three nested three deep,
149.5 ms (68.7), 8,792,252 work, the nested measures; and 2,327 units
of 50 nested 50 deep are refused `Limit("MAX_LAYOUT_WORK")` in 849 ms,
as floats nested so are in 836 ms.

Inline tables, measured the same way against the build before them
(2026-11-24, a load average of 5): 2 MiB shapes without one (prose, one
word, blocks, a table of two-cell rows, tables nested in cells,
inline-blocks, inline-blocks holding tables, floats and floated tables)
lay the same output, work and charges, whole and windowed at 5,000 to
6,000 px, in the same time within noise (prose 56.0 and 53.5 ms, the
table 105.0 and 106.3). One 2 MiB paragraph of 26,886 two-cell inline
tables between words lays 61,454 lines in 97 ms, about 6.32M work,
charging 140.5 MiB (80,658 lines, 107 ms, 142.4 MiB laid as block-level
tables before).

**Painting.** `StyledDocument::is_inline_block` says whether a box's
geometry was laid for an inline-block, an inline table's included, so
a painter can paint it after the in-flow boxes around it, as CSS 2.2
appendix E paints an
inline-block with the inline content after the blocks' backgrounds
(td-web/DESIGN.md §10, "Painting").

### Positioning

A box is **absolutely positioned** when it is a block, or an image laid
as a block, not the root, whose computed `position` is `absolute` or
`fixed`; td-css blockifies it and computes its `float` to none
(td-css/DESIGN.md §4). `StyledDocument::has_absolutes` says whether any
box is one, set while boxes are generated, so a page without one takes
none of what follows: its geometry, lines, work and charges are those
of a layout without positioning. `box_is_absolute` says whether a box
is one. The
references are CSS 2.2 [§9.6][abs], §10.3.7, §10.3.8, §10.6.4 and
§10.6.5, and [Positioned Layout 3][pos] for `inset` and `sticky`.

[abs]: https://www.w3.org/TR/CSS22/visuren.html#absolute-positioning
[pos]: https://www.w3.org/TR/css-position-3/

A relatively positioned box is laid in flow and moved by its offsets
(above). A `sticky` box keeps its static position in flow and is a
containing block (below). After layout, `block::Sticky` resolves its
insets against the nearest scrollport, independently along both axes.
Supply the padding box of the port and the containing block's content
bounds. Supply the extra travel separately when the containing block
is the port. Percentage margins use the original content width.
`Sticky::shift` gives the displacement of the border and its contents
at the supplied scroll offset. Keep the box within its containing
block. Use declared margins except on table cells, rows and row
groups, which take none. The start inset wins if the
two leave less room than the box takes. An axis with no inset stays
in flow. td-page applies the displacement to its scrolling view.

**Out of flow.** An absolutely positioned box takes no room: in its
line it is no piece and no wrap opportunity, between blocks it divides
no inline sequence and collapses no margin, its parent's auto height
and the widths a float, an inline-block, a table cell or a flex or
grid container measures (§5, "Tables", "Widths") leave it out, and a
flex or grid container makes it no item (Flexbox 1 §4.1, Grid 2 §9).
It roots a block formatting context of its own, which holds its
floats, and its own overflow counts toward the layout's.

**Containing block.** A fixed box's is the initial containing block:
the viewport's width and height at the page's origin, where td-page
draws it however the page is scrolled (td-web/DESIGN.md §10, "Fixed
boxes"). An absolute
box's is the padding box, where its relative offset puts it, of its
nearest ancestor whose `position` is not `static` and that is a block
being laid (the root, a block, a float, an inline-block, a flex or grid
item or container, a box laid out of flow; a table cell, row or group
is none, and the next is taken), else the initial containing block.
Where that ancestor is an inline, CSS takes the box its fragments span;
td takes the padding box of the nearest block holding the inline, so a
badge on a positioned link sits on its paragraph's corner. Layout
keeps the blocks being laid in a stack, one entry a block on a page
with absolutely positioned boxes, so an absolute box finds its
containing block by walking its ancestors and the stack together, a
unit of work an ancestor.

**Static position.** An absolutely positioned box met in an inline
sequence is laid where the sequence starts, apart, as a float is
("Floats", "Placement"), and placed when the sequence meets it: its
static position is the pen there, from its block's content edge (or a
left float's), before text-align moves the line, and the line's top;
between blocks, it is where the next block's top margin edge would be
and its block's content edge. A flex or grid container's absolutely
positioned children are laid once its content is, their static
position its content box's top left, where CSS takes the box as its
container's sole item aligned in it. Its lines follow the line of the
sequence holding what came before it, as a float's do, so lines stay
in the tree order of their starts.

**Size and place.** Horizontally (CSS 2.2 §10.3.7), with `left`,
`width` and `right` all set, auto margins share what is left, the left
none below 0, else the one auto margin takes it, else `right` is
ignored; otherwise auto margins are 0, an auto width fills what both
insets leave where both are set, else shrinks to fit (min(max(min-
content, room), max-content), as a float's, in the room the set insets
leave, an auto one taken as 0), within its min and max widths, and an
auto `left` is solved from `right` or, both auto, taken from the static
position. A width both insets leave that a min or max width changes is
taken as set and the rules applied again (§10.4), so auto margins
centre it: `position: fixed; left: 0; right: 0; margin: auto;
max-width: 500px` in 800 px is 500 px at 150. A picture takes its
replaced width (§10.3.8). Vertically (§10.6.4, §10.7) the same with
`top`, `height` and `bottom`, an auto height its content's, both
margins auto centring it, and over-constrained `bottom` ignored; a
picture its replaced height (§10.6.5). Percentages of insets, widths and
margins are of the containing block's width, of `top`, `bottom` and
heights of its height. So `position: fixed; inset: 0; margin: auto`
with a width and height centres a box in the viewport.

**Waiting for a height.** A containing block's width is known when its
descendants are laid, its height, where auto, only once they are. A
box whose place or size needs that height (a percentage `top`,
`bottom` under an auto `top`, a percentage height or bound, or both
insets about an auto height or an auto vertical margin) is placed as at
a height of 0 and waits; when the block's height is known (before its
own geometry is kept, so geometry stays in postorder) each such box is
moved by the difference, its boxes by their range, its lines and the
markers on them by the box subtree their block lies in, among the
block's lines, a marker of an item in it that laid no line by its
item's box among those moved, and its own box made as tall as its
insets make it. Its overflow follows the whole vertical move, including
any movement of an ancestor while it waited. Its content is not laid again: a percentage height
within a box stretched so stays auto. A dropdown, `top: 100%` in a
relative parent of auto height, so hangs below the parent wherever its
lines end. A re-lay of a flex item drops what of it waited.

**Windows.** An absolute box may move its lines into a window once its
block's height is known, so a windowed layout of a page with
absolutely positioned boxes keeps every line until it is laid whole,
then keeps the window's (§6): its output equals the filtered whole
layout's, and its work and peak charge are the whole layout's.

**Departures.** Moving a float, an inline-block, a table cell's or
block's contents, a flex item or an absolutely positioned box moves
all its descendants. This includes fixed boxes and absolute boxes
whose containing blocks stay in place. CSS positions those boxes by
their containing blocks alone. The static position does not
follow text-align, and is on the line where the box was met whatever
its display before td-css blockified it: an originally block-level box
met after inline content (`<li><a>Menu</a><ul style="position:
absolute">`) stands on that line, where CSS puts it below; telling the
two apart needs td-css to keep the outer display it blockified. A
shrink-to-fit width's room takes an auto `left` as 0, where CSS takes
the static position. `z-index` is not read here; the painter stacks
(td-web/DESIGN.md §10, "Painting").

**Bounds.** The stack of open blocks, the plans of the absolute boxes
of the sequences being laid and the boxes waiting for a height are
budgeted lists charged as the layout's output grows. A box placed is a
unit, the walk to its containing block a unit an ancestor, its shrink
to fit a measure of its content (so absolute boxes of auto width nested
d deep measure the innermost d times, as floats do), and a wait settled
a unit for each box, line and marker it moves plus the block's lines
and markers it looks through and, for a marker of a lineless item, the
boxes moved it looks through for its item. Each block whose height
settles waits looks through every box waiting on any block, a unit
each: w boxes waiting on blocks nested d deep cost about d·w, and
absolute boxes waiting on blocks nested d deep each of n lines look
through about d·n lines; all are charged and refused by name past
`MAX_LAYOUT_WORK`.

### Tables

A box whose computed display is a table display is laid by CSS 2.2
[§17][tables] in its separated borders model, with HTML's
[table processing model][html-tables] for the grid. The roles, read from
`display` alone, are `table` and `inline-table`, `table-caption`,
`table-column-group`, `table-column`, the three row groups, `table-row`
and `table-cell`; `StyledDocument::table_role` reports a box's and
`has_tables` whether any box has one, so a page without one never looks.
An `inline-table` is laid whole in its line, as an inline-block is
(above, "Inline-blocks").

[tables]: https://www.w3.org/TR/CSS22/tables.html
[html-tables]: https://html.spec.whatwg.org/multipage/tables.html#table-processing-model

**Anonymous objects** (§17.2.1). Text of HTML white space alone between
table boxes makes no box. In a table, anything but a caption, column,
column group, row group or row is wrapped with its neighbours in an
anonymous row; in a row group, anything but a row; in a row, anything
but a cell is wrapped in an anonymous cell, laid with the row's style.
A run of internal table boxes (rows, cells, groups, captions, columns)
among a block's children with no table box around it is wrapped in one
anonymous table, which takes its parent's inherited values and has no
margins, borders or padding. A column group's children other than
columns are not rendered; a column, and anything in it, has no content.
Real HTML parses rows into a `tbody`, so only CSS-made tables lean on
these rules.

**Grid.** Rows are in tree order, row groups' rows in their place: a
`tfoot` is not moved to the bottom, a `thead` not to the top, unlike a
browser. Cells take the first column free of rowspans in their row.
`colspan` is HTML's non-negative integer, 0 or junk being 1 and above
MAX_COLSPAN (1,000) being 1,000; `rowspan` likewise, 0 meaning to the end
of its row group and above MAX_ROWSPAN (65,534) being 65,534, and every
span ends with its row group. A cell that overlaps a rowspan (HTML's
table model error) does not shorten it: a column stays held to the
latest row any span in the group holds it to. `span` on a column or
column group is 1 to 1,000. A grid of more than MAX_TABLE_COLUMNS (4,096) columns, counting
spans and column elements, refuses the layout `Limit("MAX_TABLE_COLUMNS")`.
Spans are recorded per column as a row-group epoch and an end row, so a
cell's placement costs its span, charged as work, and no row-by-column
array exists. The grid's columns are then merged into **effective
columns** wherever no cell or column element starts between them, as
browsers do, so `colspan=100` over three cells is three columns and not a
hundred gaps of spacing.

**Widths** (§17.5.2). With `table-layout: fixed` and a width other than
auto, column elements' widths set their columns, then the first row's
cells' widths theirs, each span divided evenly; columns with no width
share what remains evenly, and where every column has one the rest is
spread by their widths. No cell is measured, and such a table measured
as a cell's content is its set width or its columns', the wider.
Otherwise the automatic algorithm measures each cell's min-content and
max-content width with §4's white space, wrap opportunities, tabs and
advances (a separate walker, `block/intrinsic.rs`, that emits nothing),
an inside list marker counted as the first item of its line, each
unbreakable piece rounded to whole px as a line's fit test is, plus its
padding and border rounded up. A percentage of a cell's padding is
zero, measured and laid alike. A cell's set width is its preferred
width, as browsers take it (CSS Tables 3's outer max-content): its
maximum is that width, never under its minimum, which only its content
and its `min-width` set. A percentage width is kept as its column's
share. Single-column cells set their columns' minimum and maximum, a
column with set cells preferring the widest of those and not its other
cells' content; a column element's width replaces a column's maximum
the same way. Spanning cells then spread their excess over the columns
they span, narrowest span first, in proportion to the columns' own
values (evenly where those are zero); a spanning cell's percentage is
spread over its columns by their maxima where none has one, and its
set width marks them set. Nested tables, images and blocks in a cell
contribute their own intrinsic widths, a replaced box's minimum being
its border alone when its width or max-width is a percentage. A
caption's min-content width raises the table's minimum.

The table's width is its set width (border-box in HTML's sheet), never
under the columns' minimum, else its columns' preferred width within
the room its margins leave, never under their minimum: a table wider
than its container overflows it. The preferred width counts percentage
columns as Gecko does, as the width their maximum is that share of.
Each percentage column takes its share of the table's room, then auto
columns their maximum, columns with a set width theirs. Extra room goes
to auto columns by their maxima, else to set columns by theirs, else to
percentage ones by their percentages; a shortfall comes from auto
columns, then set ones, then percentage ones, each down to its minimum.
Widths are integers of 1/64 px, the table's floored from the room it is
given, and every share given or taken sums exactly, rounding's remainder
going to the last column or to those with room left, so columns sum
exactly to the table and never past its container. A cell's width is
its columns' own sum, not a difference of two x's, which at a
fractional table x fell an ulp short and wrapped content measured to
fit. Auto margins center a table as §10.3.3 would a block of that
width.

**Rows and cells.** Cells are laid in their columns' width, less
spacing, at their row's top, as §5's blocks in their own context; a
row is as tall as its tallest single-row cell, and a row-spanning cell
taller than the rows it spans grows the last of them. Cell `height` and
row `height` raise the row; a table's set height beyond its rows is
added below the last row, not spread over the rows. Within its row's
height a cell's content is aligned by `vertical-align` (§17.5.3),
against the height its content takes and not a height set on the cell:
top, middle and bottom, and baseline, where every single-row baseline cell's
first line's baseline meets the row's lowest such, and any other value
is baseline; such a cell makes its row the taller of its set height and
its content moved to the baseline. A spanning baseline cell is laid at
the top. A cell's baseline is its first line's as laid, else the bottom
of its content, so a relative offset on a block in it moves it, and its
row's and an inline table's baseline with it, a departure: CSS applies
the offset after alignment. HTML's sheet
gives cells `vertical-align: middle` through their row group. A cell's
box keeps the row's top and full height; its lines, replaced boxes,
markers and descendants' geometry move by the alignment offset, rounded
to 1/64 px. `empty-cells` has no effect; an empty cell has its
column's width and row's height.

**Borders and spacing** (§17.6). `border-spacing`, one td-css
longhand holding both axes, lies around every column and row, inside the
table's padding.
`border-collapse: collapse` is approximated, not resolved: no spacing,
no table padding, and the table's and every cell's border width halved
in their geometry, so adjacent cells' halves sum to one width. Conflict
resolution (§17.6.2.1) is not done; a painter draws each box's own
half. Row, row group, column and column group boxes have geometry for
backgrounds and are given none of the edges; a column box spans the
table's rows, a row group its rows, a row its columns.

**Captions.** A caption before the table's first row is laid above
the table box, at the table's border-box width (HTML centres its text);
one after any row is laid below it, in tree order, whatever its
`caption-side`. The table's vertical margins lie outside its captions,
as on §17.4's table wrapper box, and a caption's own margins add.

**Output and lines.** Geometry is in postorder, as every box's: each
cell, then its row, then its group, then the table; a caption after
rows is laid after them all, so its geometry follows theirs. Lines are in tree
order: row by row, and within a row, cell by cell left to right, each
cell's lines top to bottom. Line order is therefore not y order inside
a table: within a row a middle-aligned cell's first line can lie below
its neighbour's second, a rowspan's lines come with its first row's
though a bottom-aligned one lies beside later rows, and a caption after
the rows comes after them whatever their heights. A table's lines are
one contiguous run of the layout's lines (its nested tables' inside
it), so a consumer seeking a line by y may binary-search the ordered
lines around a table but must scan a table's run, by y and then x.
Every fragment keeps its DOM node and byte range, as in §3; a table adds
no fragment kind and generates no text. Anonymous rows and cells have
no box and so no geometry.

**Windows.** A cell's lines move once its row's height is known, and
only down, so while any table is laid layout drops a line that starts
at or below the window's end as it would outside a table, but keeps
those above the window, and each cell's first line whatever the
window, since its row's baseline is that line's. The outermost table
keeps those its window meets and drops the rest, renumbering its
markers' lines, as each of its rows ends with no rowspan still open,
and once more as it ends. A windowed layout equals the filtered whole
one, as everywhere. What a window holds at once is the lines above it
in the row being laid, those of rows a rowspan still holds open, and
a line for each cell: 20,000 lines in one cell windowed at the top
charge 1/20 of the whole layout's bytes, and a window at the end of
20,000 rows no more than one at their top. Each filtering moves what it
kept into vectors of their size where the old ones are four times too
large, charging the new and giving back the old capacity's charge, so a
window far down a long row returns its few lines in a few lines'
capacity and output bytes, which a next layout passed as
`retained_output_bytes` can admit. A million lines of `pre` in one
cell, windowed at 0 to 1,000 px, lay out where the whole layout is
refused `MAX_PAGE_BYTES` (measured below); a window there holding more
than 524,288 of those lines above it, past 10,485,763 px or 52% of the
page, needs the lines vector to double past that and is refused
`MAX_PAGE_BYTES` too.

**Bounds.** Every box looked at, span column visited, scalar measured,
line moved and line filtered is charged to MAX_LAYOUT_WORK, and a block
or table measured, a cell, or an inline image measured, eight units
(`MEASURE_BOX`), its style
read, edges resolved and children gathered taking some ten scalars'
time. The grid, cell, row, column, item and span-order records live in
one stack of BudgetVecs a nested table extends after its ancestors' and
truncates when done, charged to the page budget as they grow. Measuring
is linear in the content per level of table nesting: a table measures
its cells, a table nested in one is measured with its cell and again
when laid, so a scalar d tables deep is measured d times, bounded by
MAX_DEPTH and MAX_LAYOUT_WORK. The child lists a measure gathers are
charged while held and given back after, so content d tables deep
charges them at their peak, not d times. A table level spends four of
MAX_DEPTH, whatever elements the page wrote for it, since laying one
recurses through the table, its row, its cell and the cell's content
and measuring as deep: nested HTML tables, four elements a level,
reach td-html's own 256 first, but cells nested in cells with nothing
between, one element a level wrapped in an anonymous table and row,
are refused `Limit("MAX_DEPTH")` at the 64th (DOM depth 66), where
blocks reach 256.

**Measured.** Release, the host of §6, §6's deterministic metrics,
pinned to one CPU, 2026-11-15 under a load average of 3 to 5, medians of
three to nine layouts per process. Wikipedia articles fetched that day
with their stylesheets (nothing kept):

| Page | Layout ms, tables as block flow / as tables | Height px |
| --- | ---: | ---: |
| *List of countries and dependencies by population* (1,390,111 bytes, 3 tables) | 3.8 / 4.4 | 57,405 / 22,220 |
| *Germany* (1,647,153 bytes, 15 tables and infoboxes) | 5.7 / 6.2 | 51,261 / 45,129 |
| *List of chemical elements* (495,772 bytes, 9 tables) | 1.8 / 2.3 | 76,567 / 12,255 |

Pages without tables lay out with identical work: §6's 2 MiB prose in
51.4 and 51.3 ms, word in 50.7 and 49.4, blocks in 69.2 to 74.4 ms
against 71.1 to 72.2 over four alternated runs. Blocks' cascade takes
22% fewer instructions and 4% fewer cycles than before td-css's faster
cascade and these longhands, and the Wikipedia articles' about 4% fewer
instructions and the same cycles (td-css/DESIGN.md, "Computed-style
sharing").

Worst cases, in one process each, the same day:

| Shape | Result |
| --- | --- |
| 100,000 cells, 1,000 rows of 100 (604,015 bytes) | 59 ms, 132 MiB charged with the tree and styled document |
| 28 rows of 4,096 columns | 64 ms, 143 MiB |
| 2,000 rows each one `colspan=1000` cell | 2.6 ms |
| 200 `rowspan=65534` cells beside 20,000 rows | 70 ms |
| a 4 MiB cell of words, `Limits::input` at MAX_INPUT, 1 / 2 / 8 / 10 tables deep | 137 / 177 / 409 / 476 ms (54,473,298 work at 10) |
| the same 30 deep | `Limit("MAX_LAYOUT_WORK")` after 583 ms |
| 4,097 columns | `Limit("MAX_TABLE_COLUMNS")` in 0.5 ms |
| 20,000 / 50,000 rows of four `colspan=1000` cells | `Limit("MAX_LAYOUT_WORK")` in 38 ms / in about 37 ms (`Limit("MAX_PAGE_BYTES")` in 9 ms before §2's split) |
| 2 MiB of one-cell tables each holding 62 nested empty divs | 62 ms, 2,120,466 work (29 ns a unit) |
| 300 one-cell tables nested 61 deep | 249 ms, 20,369,104 work (12 ns a unit) |
| 100,000 empty divs in a cell 45 tables deep | 575 ms, 40,737,039 work, 62 MiB |
| a million lines of `pre` in one cell | whole `Limit("MAX_PAGE_BYTES")` in 106 ms; windowed at 0 to 1,000 px 76 ms, 9.6 MiB, as without the table; at 10,000,000 px 143 ms, 9.6 MiB, no output bytes past its 51 lines'; past 10,485,763 px `Limit("MAX_PAGE_BYTES")` |
| 100,000 inline images 5 px square in a cell 60 tables deep | 744 ms, 54,465,584 work (14 ns a unit; 59 before images measured at `MEASURE_BOX`) |

Measuring is weighted so its boxes cost what text does: text in cells
runs about 9 ns a unit, and empty divs before `MEASURE_BOX` ran 83 ns
a unit and tables nested 61 deep 34. Laying deep empty blocks outside
tables, at 84 ns a unit, is §6's own and unchanged. Before measuring's
child lists were charged at their peak, the 45-deep divs were refused
`Limit("MAX_PAGE_BYTES")`.

### Flex

A block box whose computed display is `flex` or `inline-flex` is a
**flex container**, an `inline-flex` one laid whole in its line as an
inline-block is (above, "Inline-blocks"; below, "Inline flex").
`StyledDocument::has_flex` says whether any box is one, set while boxes
are generated, so a page without one takes none of what follows: its
geometry, lines, work and charges are those of a layout without flex. A
container lays its items by [CSS Flexbox 1][flexbox] (§4's items, §8's
alignment, §9's algorithm) and Box Alignment 3's values: in rows
(`flex-direction` `row`, or `row-reverse` from the right), one where
`flex-wrap` is `nowrap` and as many as its items need where it wraps, or
in one column (`column`, or `column-reverse` laid as `column`), which
never wraps. `order` places the items of a row laid on one line
(below, "Order").

[flexbox]: https://www.w3.org/TR/css-flexbox-1/

**Items** (§4). td-css blockifies a container's children as it does a
float (td-css/DESIGN.md §4) and computes their `float` to `none`, so
no item floats or is an inline-block, and a table display other than
`table` is `block`. Each element child is an item: a block, a table,
or a picture laid as a block. Each run of other children between them,
text and breaks, is one anonymous item laid as an anonymous table
cell's run is (§5, "Tables"), in the container's style, its lines
naming the container; a run holding only HTML white space, whatever
its `white-space`, is none, as §4 has it. The container and each item
root a block formatting context (above, "Floats", "Formatting
contexts"): an item's floats stay in it, no float outside shortens an
item's lines, and a container meeting floats is placed beside them as
any root is.

**Main sizes** (§9.2, §9.7), in whole 1/64 px. An item's flex base
size is its definite `flex-basis` (a length, or a percentage of the
container's content width), else its `width`, else (an auto width, or
`flex-basis: content`) its max-content width; `box-sizing` applies to
both. Its main size is bounded by its `max-width` and by its
`min-width`, a minimum winning, or, where `min-width` is `auto` and the
item is no scroll container (its `overflow-x` visible or clip), by its
automatic minimum (§4.5): its min-content width, or its width where
that is less, within its maximum; a scroll container's is 0. A
picture's base size and automatic minimum are its used width, a
table's its table's max- and min-content widths (§5, "Tables",
"Widths"), of its border box. Content is measured as a cell's is, a
flex container's as below, at most once an item and only where needed:
for a base size from content, or an automatic minimum that may exceed a
definite basis; an automatic minimum that can only bound a shrink is
measured once the line is known to shrink, and only for a flexible
item. Flexible lengths are resolved by §9.7's loop: items of factor 0,
and those their bounds hold off the base size the way the line flexes,
are frozen at their hypothetical size; each pass gives the remaining
free space to the unfrozen items by `flex-grow`, or takes it by
`flex-shrink` times base size, factors kept as multiples of 2^-20;
factors summing under one, beyond their half-unit roundings, give
that share of the initial free space to the nearest 1/64 px;
each share is the step between floors of the cumulative shares, so
each is within 1/64 px of its exact share and they sum exactly; the
items are clamped and those violating as the total violation's sign
does are frozen, all where it is zero.

**Lines** (§9.3). A wrapping row (`flex-wrap` `wrap`, or `wrap-reverse`
laid as `wrap`) breaks its items into lines in tree order, each line
as many as fit its content width by their hypothetical outer main
sizes (§9.2 step 3, above) with the `column-gap`s between them, and one
at least. They fit within two 1/64 px units an item and one more: each
item's base size, margins and padding with border are rounded to
1/64 px apart and the room down, so percentages summing to 100%
(Bootstrap's thirds and sixths, with or without its gutters) fit one
line at every width, as a browser has them; an item that cannot shrink
may overflow by that rounding. Each line resolves its items' lengths
and places them alone. Lines lie down the page `row-gap` apart (a
length, or a percentage of the container's definite height; `normal`
is 0), so Bootstrap's `flex: 0 0 50%` columns lie two by two.

**Main axis** (§8.1, §8.2, §9.5). `column-gap` (a length, or a
percentage of the container's content width; `normal` is 0) lies
between items. Auto margins take positive free space first, in equal
shares by cumulative floors; else they are 0 and `justify-content`
places the items: `normal`, `stretch`, `start`, `flex-start` and `left`
at the start, `end`, `flex-end` and `right` at the end, `center`,
`space-between`, `space-around` and `space-evenly`, each space a step
between cumulative floors. Where the free space is negative, the start
overflows the end, the end and `center` overflow the start, `center`
both sides alike, `space-between` lies at the start and `space-around`
and `space-evenly` centre, as Flexbox 1 states their fallbacks. td-css
drops `safe` and `unsafe` (td-css/DESIGN.md §4): on a row's main axis
every value is unsafe; a column's negative free space moves nothing
(below, "Columns"). A `row-reverse` row places its items from the
right: their offsets, found as above, are mirrored, so `flex-start`
lies at the right and `flex-end` at the left, while `start`, `end`,
`left` and `right` keep to the writing mode; its items are still laid,
and their lines kept, in tree order, each line of a wrapping one
mirrored alone. Nothing moves across a line once laid.

**Laying.** Each item is laid once, at its final x and the line's top,
or again at its used height (below, "Laying again"): a block in its own
context at its resolved main size, its used margins, its own height (a
percentage of the container's definite height, else auto), and its
percentages against the container's content width; an anonymous item as
a cell's run, at its main size; a table by its table, as an inline table
is laid (§5, "Inline-blocks"), in the room its main size and margins
leave.

**Cross axis** (§9.4, §8.3, §8.4). A single line's cross size is the
container's definite height, else its tallest item's margin box within
the container's min and max heights, which a single line takes (§9.4
step 8), and the container's content height is the line's. Each line of
a wrapping row is its tallest item's, and the container's content height
their sum and the `row-gap`s between them, or its definite height,
within its min and max heights. Each is rounded up to whole 1/64 px so
that it holds its tallest item. In a wrapping row whose height is
definite or has a minimum, `align-content` places the lines in the free
space theirs leave (§9.4 step 9, §9.6 step 16): `normal` and `stretch`
grow each line by an equal share, each a step between cumulative floors;
`start`, `flex-start` and the baselines pack them at the start; `end`,
`flex-end`, `center` and the space values place them as
`justify-content` places items. Where the free space is negative, or the
container's height is neither, the lines pack at the start: they move
down only, as `safe` alignment has it. Then an item whose `align-self`
(its `auto` the container's `align-items`) is `stretch` or `normal`,
whose height and vertical margins are auto, and which is a block, keeps
what it laid and has its content and border heights rewritten to the
line's less its margins, within its own min and max heights, as a cell
takes its row's height, unless its content wants that height (below,
"Laying again"). A line whose cross size is known before its items are
laid, the one line of a row that does not wrap and whose height is
definite, or fixed by equal least and greatest heights as a flex
container grown in a column of least height is laid, lays each stretched
item at it once instead, the container's content height then its items'
heights as laid at it. A row that is a column item whose base is a
definite `flex-basis` and whose least height is automatic (`min-height:
auto`, its overflow visible or clipped), its content's height then its
minimum (§4.5), where a percentage in a stretched item is no content of
it, lays its items as other lines do. Every other item is aligned in the
line: `center`, `end`, `flex-end` and `self-end` move it down, auto
vertical margins share positive free space as `margin: auto` centres,
the baselines as below, and the rest leave it at the top. An item moves
down only, its lines, boxes and markers with it as a cell's content
moves (§5, "Tables", "Rows and cells"): one taller than the line stays
at its top, as `safe` alignment has it.

**Baselines** (§8.3, §8.5, §9.4 steps 6 and 7). In a row, an item
aligned `baseline`, `first baseline` or `last baseline` (laid as
`first`) whose vertical margins are not auto shares its line's baseline.
Its own is its first line's in flow at any depth, as a cell's is (§5,
"Tables": that line is kept whatever the window, as a cell's first is),
else its border box's bottom edge (a table's too), measured from its
margin box's top as laid, less its own relative offset, which CSS
applies after it is aligned (CSS 2.2 §9.4.3); a table item's line is its
first cell's first, not its first row's baseline. The line's baseline is
the lowest of them, and each moves down to it, its lines, boxes and
markers with it, never up; the line's cross size grows to hold them so
moved, and a definite height stays what it is. Each line of a wrapping
row has its own. In a column, baseline alignment is start alignment, as
§8.3 falls back. A container's first baseline is its first line's
baseline-sharing items', else its first item's in `order` (a column's
first), where they lie once moved, else none; td-layout reads it for an
inline flex container alone, watching that item's first line as a
sharing item's. So a navbar of 16 px and 24 px links aligned by
`baseline` sets its smaller links' text on the larger's baseline, 7.5 px
down at td's metrics.

**Order** (§5.4). A row that does not wrap, or wraps but whose items fit
one line (as Bootstrap's `.order-*` rows do at desktop widths: which
line an item lands on does not depend on its `order`), places its items
by `order`, then tree order: their offsets, found as above, are those of
the items in that sequence, an integer compared as one (`-0` is 0),
mirrored in a `row-reverse` row; they are still laid, and their lines
kept, in tree order, so copy, find and the caret read them in tree
order, as browsers' do. Its first baseline is its first item's in
`order`. A row that wraps onto several lines and a column lay their
items in tree order whatever their `order` (below, "Departures").

**Inline flex.** An `inline-flex` container is an inline-block whose
content is laid as a `flex` container's (above, "Inline-blocks"):
shrink-to-fit, its row's or its wrapping row's widths as below and a
column's its widest item's, its auto margins 0, placed by its line with
its boxes, lines and markers; its baseline its first baseline (above,
"Baselines"), else, with no item or none giving one, its bottom margin
edge. td-css blockifies a floated or flex-item one to `flex`.

**Painting** (§5.4). A flex item paints as an inline-block does, it and
the boxes within it after the in-flow boxes around its container:
td-page counts a box whose nearest ancestor with geometry is a flex
container as laid apart, as it counts floats and inline-blocks
(td-web/DESIGN.md §10, "Painting"), on a page with any flex container
alone (`StyledDocument::is_flex_container`). Items among themselves
paint in tree order, not `order`'s.

**Output and lines.** Geometry is in postorder: each item's, then the
container's. Lines are in tree order, item by item, as a table's cells'
are (§5, "Tables", "Output and lines"), so line order is not y order
in a line whose items moved: a centred item's first line can lie below
its neighbour's second. An anonymous item has no geometry; its last
line ends its paragraph (`LineEnd::End`), so text either side of an
element item is two paragraphs, though both name the container.

**Columns.** A column lays its items down the page in tree order,
`row-gap` apart, each once, at its cross size: a stretched block
(`align-self` `stretch` or `normal`, an auto width and no auto
horizontal margin) the container's content width less its margins, as
block flow gives it; any other its own width or its shrink-to-fit one
(above, "Floats"), at the container's left, centre or right by its
alignment, or as auto horizontal margins place it, which take the free
space first, never left of the container, as `safe` alignment has it. A
table item is laid as block flow lays one, its own auto horizontal
margins sharing the room it leaves, else placed by its alignment as any
other. An item's hypothetical main size is its definite `flex-basis` (a
length, or a percentage of the container's definite height) or definite
`height`, `box-sizing` applying, within its min and max heights and,
where its `min-height` is auto and it is no scroll container
(`overflow-y` visible or clip), its automatic minimum (§4.5): its
content's height at an auto height (a flex container's its lines' or
items' before its own height applies; a picture of specified width the
height that width gives it were its `height` auto), or its own height
where that is less, a table's its height as laid; else its height as
laid. Each item is laid where the hypothetical sizes of those before it
end, so that an item only moves down. Where the container's height is
definite or has a minimum and the items leave free space, their lengths
are resolved as a row's are, and they grow by `flex-grow`, each grown
box's content and border heights rewritten as a stretch rewrites them,
or the item laid again at its used height where its content wants it
(below, "Laying again"); then auto vertical margins take what is left,
else `justify-content` places the items in it, `left` and `right` as
`start`. Each item then moves down by what grew and opened before it,
its lines, boxes and markers with it. Items are not shrunk: where they
overflow the container's height they stay as laid, and negative free
space moves none. So the sticky footer, a `body` column of `height:
100%` in an `html` of `height: 100%` (or of a px or `vh` `min-height`)
whose `main` has `flex: 1`, grows its `main` and puts its
footer at the bottom. A grown table item takes its share of the column,
so what follows it lies below that, but its box keeps its rows' height:
its rows are not laid again. A column of no definite or least height has
no free space, so nothing in it grows or moves: each item is laid at its
hypothetical size as it is met, as block flow lays a child.

**Laying again** (§9.4 step 11, §9.8). A stretched or flexed item's used
size is definite, and what it holds is laid against it: an item whose
content would lay otherwise at another definite height of it is laid
again at its used height, as a block of that explicit height lays it.
Whether it would is a laid fact, gathered bottom-up as `block` lays a
box on a page with flex containers: a box's content wants its height
where a box in it, laid as its child or its item, has a percentage
`height`, `min-height` or `max-height`, a relatively positioned one a
percentage `top` or `bottom`, or a picture in its lines a percentage
height, which also resolves against a height that does not change, once
it is definite, where block alignment can move its contents or
where it is a flex container its height would move or
stretch: a row that does not wrap holding an element item stretched,
centred, at the end or with an auto vertical margin, or an anonymous
item centred or at the end, a wrapping row whose `align-content` is not
a start or whose `row-gap` is a percentage, a column holding an item
that grows, has an auto vertical margin or a percentage `flex-basis`, or
whose `justify-content` is not a start or `row-gap` a percentage; or
where it is a column an item of which holds percentages of its height,
which is definite once the column's is (§9.8). A box of auto height
passes none of its content's wants on: a percentage of it stays auto at
any height of its parent. Text, inline content and unaligned plain
blocks never want, and a nest of stretched blocks holding them is
never laid again.
Once a line is laid and its cross size known, the first of its stretched
items whose content holds percentages of its height, or wants its height
and is stretched from the height it laid, and every item after it in the
line, are laid again, once, at their places, each stretched one at the
line's cross size; once a column of definite or least height is resolved
and placed, the first item whose content wants its height and whose used
height is other than it laid, or whose content holds percentages of it
in a column of definite height, and every item after it, are laid again
at their resolved offsets, each such one at its used height and the rest
as before, so that nothing then moves. A column of least height gives no
definite height (§9.8). There only a flex container or a block that
aligns content within its height is laid again. For auto height use
its used height as both the least and greatest height,
so its own lines or items are laid within it and percentages of it stay
auto, as a percentage in any item there does, as browsers have it; a
stretched item of a row there is definite once its line's height is
known (§9.4 step 11), as anywhere. A flex container of px `height` grown
there is still laid at its used height as a definite one, so a 50% item
in it is half that height, where browsers keep it auto. An item of
percentage height in a column of definite height lays its content for
its hypothetical size and automatic minimum as at an auto height, so a
percentage of that height in it is no content of it (§4.5), and is laid
again at its used height whatever it holds; where it could not be, its
first line awaited by an outside marker or itself laid in two open
re-lays, it is laid once at its definite height. Before the first such
item is laid its state is kept: the lines, boxes and markers laid, the
line, fragment, indent and cut counts, the list cursor, the last
baseline, a cell's first line and an inline flex container's first item
and line, each item laid whole so that its floats, inline sequences and
outside markers are settled within it. What was laid from it on is
dropped and that state restored, then each item laid again, so its lines
stay in tree order and an `<ol>` numbers as before. An outside marker
waiting for the next line, which an item's first line would take, keeps
that item from being laid again. Re-lays nest at most `MAX_RELAY` (2)
deep: an item laid in two open re-lays is laid once, as at its
hypothetical size, and so is everything it holds, as the build before
lays it; nor is a line or column laid again inside them.

**Measured widths.** Measured for a cell, a float, an inline-block or
an item, a row's max-content width is the sum of its items'
max-content contributions and its gaps, a percentage one 0; its
min-content width is the sum of their min-content contributions and
the gaps where it does not wrap, else the largest of them, each item
then on its own line (§9.9.1). A column's widths are the largest of its
items' contributions, as block flow measures its children. An
element item's contribution is its own as block flow measures it
(above, "Tables", "Widths": its content's, or its px width), with its
padding, border and margins, clamped as §9.9.3 has it by its flex base
size (a px `flex-basis`, else its width, else, for `content` or an
auto width, its max-content width): as a maximum where its
`flex-grow` is 0, as a minimum where its `flex-shrink` is, and, where
that lowered it, never below its automatic minimum, its min-content
width or its width where that is less; then within its min and max
widths. So a `flex: 1 1 0px` item contributes its content's widths.

**Departures and later increments.** `wrap-reverse` is laid as `wrap`
and `column-reverse` as `column`: their lines and items would move up or
leave tree order. A column does not wrap (`flex-flow: column wrap` is
laid as a column) and does not shrink its items. `last baseline` is laid
as `first baseline`, and a table item's baseline is its first cell's
first line. A row that wraps onto several lines and a column lay their
items in tree order whatever their `order`: their order-modified lines
or offsets would lay an item above, or in a line before, one laid before
it, which the down-only, tree-order laying cannot; and items paint in
tree order, not order-modified order. As in a cell (§5, "Tables"), a
relative offset on a box within an item moves the baseline read from its
lines, as browsers' do not; the item's own does not. An item laid in two
open re-lays keeps the content it was laid with at its hypothetical
size, a percentage height in it auto and a flex container in it at the
cross size its items were laid at (above, "Laying again"): a card's
grown body three re-lays deep keeps its footer under its text. A
stretched item of a wrapping row whose `align-content` grows its line is
laid again at the line's own cross size, not the grown one; one whose
first line an outside marker waits for is not laid again; and a table in
block flow within an item, its percentage height of the item the only
want, does not make the item laid again. An item after the first laid
again in its line or column is laid again inside that re-lay, so reaches
`MAX_RELAY` a level sooner than one before it: in a deck whose card's
body is a growing column, the card is laid as browsers lay it where a
sidebar of percentage height follows it, and its body at its
hypothetical size where one comes before it. A picture keeps the height
its own size gives whatever width it flexes to, and a picture and a
table are not stretched; a table item is never wider than its columns'
preferred width, nor narrower than their minimum. A picture item in a
column whose width its height gives is not shrunk below its laid height,
where a browser would shrink it to its natural height and give it the
width that height does: td keeps its ratio, taller than a browser's,
rather than draw it distorted at its laid width; one whose width
`max-width` clamps against a CSS height keeps block flow's size, off its
ratio, where a browser restores it. A picture whose height a column's
growth or shrinking changes keeps its laid width, so it is drawn off its
ratio where its width is auto and it is not stretched (a 100x50 picture
grown to 180 px is 100x180, a browser's 360x180). Cross-axis alignment
and `align-content` are safe, as above. td does not scroll a box and
draws one that would as visible (td-web/DESIGN.md §10), so a column
never shrinks an item that would scroll or hides its overflow
(`overflow-y` `auto`, `scroll` or `hidden`) below the height it laid,
whatever its `min-height`, `flex-basis` or factors, where §4.5 lets it
shrink to 0: a `main` that scrolls between a header and a footer in a
browser, or a hidden box holding such a pane, is laid whole, its footer
below it. One collapsed to a `height` or `max-height` of 0 still lays 0
tall and hides its content; `clip` keeps the spec's minimum. A
container's lines, like a table's, are no inline-block's last in flow:
`last_baseline` is restored around it (§5, "Inline-blocks", "Baseline").

**Windows.** Whether anything will move down is decided from styles
before what it moves is laid: in a row, an item aligned `center` or at
the end, or with an auto vertical margin, or, in a wrapping row whose
height is definite or has a minimum, `align-content` other than the
start; in a column whose height is definite or has a minimum, an item
from the first that `justify-content` other than the start, an auto top
margin, or an earlier item's auto bottom margin or `flex-grow` may move.
A baseline-sharing item moves as a centred one does; its first line, and
an inline flex container's first item's, is kept whatever the window, as
a cell's first is, and filtered with the rest. Where nothing will, lines
are kept for the window as everywhere. Where something may, the
container's lines and markers are kept whatever the window above its end
while they are laid, as a table's are, and the outermost such container
or table keeps the window's once its items are final (§5, "Tables",
"Windows"): a row's line by line, as a table's rows, so a window holds
at most one flex line above it; a wrapping row whose lines
`align-content` may move, once all are laid or they reach its definite
or least height, past which no free space is left and the lines laid are
aligned as they lie; a column once its items reach its definite or least
height, past which nothing moves, or once all are laid. A line or column
laid again is laid again before its items are final, and so before the
window is kept from it: what is dropped is its own and its items', laid
whole since the window was last kept, and what is laid again is laid at
its final places, kept or filtered as it is met as anything laid is, the
outermost container keeping the window from where it was dropped. A
column keeps the window once its items reach its height only where none
laid before then may be laid again, else once they are placed, so what
is laid again is the same wherever the column lies, in a cell, a float
or the page. So a sticky footer's column holds nothing past its first
screen: its `main` grows, but nothing before it does or wants its
height, so nothing moves it. A windowed layout equals the filtered whole
one.

**Bounds.** Each item is a 224-byte record, and each line a 24-byte one
(a row that does not wrap holding one), in budgeted stacks a nested
container extends after its ancestors' and truncates when done, charged
with the layout's output as they grow; a column of no definite or least
height holds one item's at a time. Breaking lines charges a unit an
item, and every line resolves, places and aligns its own items alone, so
many lines cost what as many items do in one, linearly. Each child
looked at is a unit of work and blank text its bytes; each item is
measured at most once, charged as measuring is (`MEASURE_BOX` and its
scalars), laid once and moved at most twice (its line by
`align-content`, then itself in the line), its lines, boxes and markers
a unit each. A line's baseline-sharing items are a unit each; an item's
`order` is read with its `align-self`, and a row laid on one line where
any is not 0 is a unit an item more and sorts their 8-byte keys in a
budgeted scratch vector, without allocating more. Inline flex containers
cost what as many inline-blocks holding flex containers do, linearly.
Laying again (above) keeps a 104-byte mark, its counts 32-bit, for an
item whose content wants its height only where it may be the first laid
again. In a line, whose height is its tallest item's within its bounds,
a stretched item is: certainly, where its content holds percentages of
it or its stretch at the least or the greatest height the line may take
is other than it laid, and then it is the last marked; never, where its
stretch at the greatest is what it laid (at its `max-height`, or a line
of definite height as tall); else only at a line taller than it, and
then so is every item before it shorter and not at its `max-height`, so
it is marked only where shorter than each such marked before it. In a
column of definite height every item may be, until one holding
percentages, which is laid again; in one of least height only a flex
container may. The marks are a budgeted stack as the items' is, charged
with the layout's output, so a row of 120,000 items each wanting its
height (1.6 MiB), stretched with or without a `max-height`, and a column
of definite height of 120,000 grown items each holding a percentage
height, keep one mark each, laying in the bytes the build before did; a
column of definite or least height whose items are each a grown flex
container wanting its height keeps a mark for each, some 230 bytes an
item as the stack grows (120,000 charge 26 MiB more than the build
before, 227.9 MB, and 128,000 are refused `MAX_PAGE_BYTES`). What a
box's content wants is a field `block` writes only on a page with flex
containers, and an item keeps it in its geometry's spare bits, so the
record stays 224 bytes. A percentage height in a table cell, which no
`block` of the cell lays, makes the item holding the table want its
height, laid again for nothing. A line or column is laid again in one
pass, from the first item laid again, each line, box and marker it drops
a unit of work: a line or column of n items each laid again costs about
twice laying it once, more where the second lay takes another path, and
one whose last item alone is laid again about one item more. A Bootstrap
grid of `h-100` cards (a wrapping row of `col-4` columns, each card a
column of percentage height) lays each column again at its line's
height, each card then a column of definite height, so each column's
content is laid twice: 1.6 to 2.15 times the build before's work, as the
page holds more or less beside its cards (1.6 to 1.8 times on 2 MiB
grids whose rows measure their columns' widths, 2.0 on 2 MiB grids of
`border-box` cards, 2.15 on a smaller grid, 1,380,820 work against
641,908, in 1.9 times the time). A box is laid once in each open lay of
its ancestors' lines and columns, so where m of them lay again it is
laid at most 1 + m + m(m - 1)/2 times, re-lays nesting at most
`MAX_RELAY` deep; that work is charged as any laying and refused by name
past `MAX_LAYOUT_WORK`. The worst a page asks is such a nest: 250
growing columns each nested in the last, of `min-height: 100em` and a
font a little smaller each, 1,751 bytes, each laid again at its grown
height, cost 26.1 million work and 1.3 s, some 15,000 work an input
byte; three such nests are refused `MAX_LAYOUT_WORK` after 3.3 s. The
worst found nests rows and stretched columns: `<x><y>` 125 deep (1,751
bytes, `x{display:flex;flex:1;font-size:.99em;min-height:100em}
y{display:flex;flex-direction:column;flex:1}`), each row's column
stretched and grown again, is refused `MAX_LAYOUT_WORK` after 1.3 s,
where the build before laid it in 141,260 work: a page it laid is
refused. 64 deep (897 bytes) costs 13.7 million work and 280 ms. Every
size is clamped to `MAX_COORDINATE` and every factor to 2^40 units of
2^-20, and the weights a share is taken by are scaled to fit 2^68
together, so every share is exact integer arithmetic within i128
whatever a page sets. Resolving charges a unit an item, and each pass of
§9.7's loop three units an item, frozen or not: a pass freezes one item
at least, so n items take n passes at most, but in 1/64 px each pass
freezing one leaves the next a gap smaller by its share, and a cascade
built to freeze one an item, factors halving, runs some 17 passes for 16
items. Nested containers of auto width measure their content once a
level, as nested floats and tables do (§5, "Tables", "Bounds"): charged,
and refused by name past `MAX_LAYOUT_WORK`. A container's items are laid
one level below it, as a block's children are, and `MAX_DEPTH` bounds
the nesting.

**Measured.** Release, the host of §6, §6's deterministic metrics,
2026-11-24 under a load average of about 3.5, pinned to one CPU, medians
of nine layouts. Nine 2 MiB shapes without flex (prose, one word,
blocks, table rows, nested tables, floats, inline-blocks, nested lists,
inline tables; those of many elements cut to stay under td-html's
`MAX_NODES`) give identical boxes, lines, markers, height, overflow,
cuts, work and charges, whole and windowed at 1280, 832 and 200 px,
against the build before. Pages whose flex containers laid as blocks
before now lay their items in a row: 1.8 MiB of 16,000 navbars of four
links each (`column-gap`, `align-items: center`, the last link
`margin-left: auto`) lays 64,000 items in 58 ms at 1280 px, 1,810,300
work, charging 112.5 MiB with the tree and styled document (23 ms,
16,000 lines and 94.9 MiB as inline text before); 1.4 MiB of 16,000 rows
of three `flex: 1` cards with padding and borders, 52 ms, 2,446,860
work, 83.7 MiB (32 ms in block flow, charging 1.8 KiB less). With
wrapping and columns, 2.0 MiB of a Bootstrap grid (3,195 rows of three
`33.333333%` cards and as many rows of four `50%` columns laid two by
two, gutters as Bootstrap sets them) lays 63,903 boxes and 38,340 lines
at 1280 px in 80 to 110 ms, 4,956,156 work, 76.6 MiB with the tree and
styled document, and 134,090 lines at 375 px, 5,055,101 work, 127.6 MiB:
1.2% more work and 192 bytes more than the build before, which laid each
row of halves as block flow, in the same time within the noise of a load
average of 13 to 18 (2026-11-24). With inline flex, baselines and
`order` (2026-11-24, load average about 5, pinned to one CPU, medians of
nine): a Bootstrap grid of 1.9 MiB, 18,999 navbars of four links, and
14,054 inline-blocks holding a flex row, lay identical boxes, lines and
work, whole and windowed, against the build before, each layout charging
16 bytes more for each line record its lines stack held at its peak (a
record 8 bytes larger, charged twice as `admit_growth` charges a
vector's growth; `flex_order` charges nothing unless a row orders its
items), in the same time within the noise (62 to 72 ms). 2.0 MiB of
23,749 baseline-aligned navbars of a 24 px link between two 16 px ones
lays in 86 ms, 2,615,452 work (6.8% more than laid at their tops); as
many navbars with one `order: -1` link, 87 ms and 2.9% more work; and
2.0 MiB of 16,342 two-item inline flex containers in paragraphs, 49,026
lines at 1280 px in 90 ms, 5,615,128 work, 83.1 MiB, against 82 ms,
4,989,840 work and 85.6 MiB for 14,054 inline-blocks each holding such a
row (71 ms, 79.6 MiB as block-level rows before). Laying again
(2026-11-24, load average 13 to 20, pinned to one CPU, least of five
rounds of five, interleaved with the build before): the nine shapes
without flex, navbars, flex rows, columns of definite height, rows of
definite height and a sticky footer whose `main` holds text lay
identical boxes, lines, markers and work, whole and windowed, at 1280,
832 and 200 px, and a Bootstrap grid of 2.0 MiB as many boxes and lines
in the same work, charging up to 736 bytes more for the mark stack on
pages with flex, in the same time within the noise (42 to 79 ms, -3% to
+5%); none is laid again. 2.0 MiB of card decks (two column cards, a
growing body and a footer each) lay none again where the cards are as
tall, and 7,142 at 200 px, 13.5% more work and 74 ms against 59; 2.1 MiB
of a shell of nested stretched rows and columns lays 9,998 again at 832
and 200 px, each a row stretched to its line holding a stretched item,
28% more work and 108 ms against 82, where its items' boxes are then
stretched as browsers' are; 1.6 MiB of cards nesting four grown columns
lays 9,522 again, two per card, 68% more work and 61 ms against 34.
Laying again whatever a measured item holds, centred text, and marks for
the first item a line may lay again (2026-11-25, load average 3 to 4,
pinned to one CPU, least of three rounds of five) lay the shapes above
as the previous sentence has them, those laid again the same re-lays and
work, those with flex charging 240 to 928 bytes more than the build
before for the mark stack; 2.0 MiB of navbars nesting rows of centred
links lays none again, identical work, and 2.0 MiB of the `h-100` grid
above 4,794 columns again, 1.7 times the work, 62 ms against 36,
charging 2 KiB more. Marking from a line's bounds, a column of least
height's flex containers laid at their used height, and a definite base
the only one to lay a row at an auto height (2026-11-25, load average 3
to 4, pinned to one CPU) lay every shape above as the build before them
did, boxes, lines, markers and work, charging within 240 bytes of it.

### Grid

A block box whose computed display is `grid` or `inline-grid` is a
**grid container**, an `inline-grid` one laid whole in its line as an
inline-block (above, "Inline-blocks"; below, "Inline grid and
baselines"), laid by [CSS Grid 2][grid2] without subgrid or masonry,
and Box Alignment 3's values. `StyledDocument::has_grid` says whether
any box is one,
set while boxes are generated as `has_flex` is, so a page without one
takes none of what follows: its geometry, lines, work and charges are
those of a layout without grid. The code is `block/grid.rs`.

[grid2]: https://www.w3.org/TR/css-grid-2/

**Items** (§6). td-css blockifies a grid container's children as a
flex container's (td-css/DESIGN.md §4) and computes their `float` to
`none`. Each element child is an item, and each run of other children
holding more than white space one anonymous item, laid in the
container's style, as a flex container's (above, "Flex", "Items";
`next_source` gathers both). The container and each item root a block
formatting context.

**Placement** (§8). Each item's lines are resolved from its four
placement longhands (§8.3): a positive integer counts lines from the
explicit grid's start, a negative one from its end; with a name, only
lines of that name count, an area's edges naming lines `name-start` and
`name-end` (§7.3.2) beside those the track lists name, and past those
there are, every implicit line counts as named; a lone name is the area
edge it names, else the first line of that name; `span` counts lines, of
a name where given, from the opposite edge. Conflicts resolve as §8.3.1
has them: lines swapped when reversed, an end equal to its start one
past it, two spans the start's, a named span alone a span of one. Lines
are clamped to ±MAX_GRID_LINE (10,000), as Gecko's are and td-css clamps
their integers. Each of the last eight styles a grid's items had is
resolved once and its placement kept, so an item sharing one is at most
eight style comparisons. A name is looked up in an index of each axis's
line names, made once a grid as an item first names one, from the track
list as written, not as its repeats expand: each distinct name, sorted,
with the lines it holds outside repeats, ascending and once, and for
each repeat holding it a block, the repetitions' start, period and count
and its offsets within one, so the lines below a line are a binary
search of the names and arithmetic over the blocks, and the `k`th is a
binary search over lines of that count; an area's edge is merged in
among the lines of its name. The explicit grid is the template's tracks,
an automatic repeat repeated (below, "Tracks"), or the areas' rows and
columns, the more. Items are then auto-placed by §8.5's sparse algorithm
in rows, or in columns for `grid-auto-flow: column` (`dense` is laid as
sparse, below, "Departures"): those of definite lines in both axes
first, those of a definite row (a column, flowing by columns) each past
those placed in its row before it, then the rest by a cursor moving
along the row and down, an item of a definite column only down. The
cells occupied are a bitset, a row of 64-bit words for each row, grown
as rows are and copied wider where a row-locked item passes the columns,
each word probed or set a unit of work. A grid of more than
MAX_GRID_CELLS (4,194,304) cells, rows by columns, is refused
`Limit("MAX_GRID_CELLS")`, as placed and as the bitset grows rows or
widens: 512 KiB of bitset at most and a word a row more, and a bound on
the tracks a page can ask for with lines at the clamp, 20,000 rows by
10,000 columns, whose items are few. The bitset and each row's cursor
are scratch, dropped once the grid is placed. Implicit tracks take
`grid-auto-rows` and `grid-auto-columns` in turn, forward from the
template's last track and backward from its first (§7.6); tracks the
areas add past the template take them as the implicit ones after it.

**Tracks** (§7.2, §12). A size is a length, a percentage of the
container's content width (a column) or its definite height (a row; auto
where it has none, §7.2.1), `fr`, `auto`, `min-content`, `max-content`,
`minmax()` or `fit-content()`: `1fr` is `minmax(auto, 1fr)`,
`fit-content(L)` an auto minimum and a max-content maximum capped at L.
An `auto-fill` or `auto-fit` repeat repeats as many times as its tracks
fit the content width (§7.2.3.2), a row's its definite or greatest
height, else as few as fill its least one, else once; each track at its
maximum where that is fixed, floored by its minimum where that is too,
else its minimum, at least 1 px, the gaps counted, and at most as many
as keep the list within MAX_GRID_LINE tracks. An `auto-fit` repeat's
columns no item occupies collapse to 0, their gaps with them, so `fr`
columns share the whole width. Tracks are sized by §12: base sizes and
growth limits from fixed functions (§12.4), then from the items (§12.5):
those of one track not flexible set it (step 2), those spanning several
and no flexible track distribute, smallest span first, each span's
together (step 3, §12.5.1's six sub-steps, frozen at limits then past
them as §12.5.1 has it), those crossing a flexible track distribute to
its flexible tracks by their factors (step 4); an infinite limit is then
its base (step 5). A track is maximized to its growth limit by equal
shares of a definite free space, or, at an auto height, outright, but by
equal shares of what a `max-height` leaves where its limits would pass
it (§12.6); flexible tracks are expanded (§12.7) by the fr size definite
space leaves, tracks whose base exceeds their share inflexible until
none does, or at an auto height by the largest fr size any flexible
track's base or item crossing one asks, worked again as definite space
at a `min-height` that leaves the grid short of or a `max-height` it
passes (§12.7.1), so a sticky footer's `auto 1fr auto` rows fill a least
height through their `1fr`; `auto` tracks then share what a definite or
least size leaves where the content alignment is `normal` or `stretch`
(§12.8). Every size is whole 1/64 px; equal and `fr` shares are steps
between floors of the cumulative ones, as flex's are, so a `repeat(n,
1fr)` row lays as `flex: 1 1 0px` items do and columns sum exactly to
the room they fill. An item's contributions are its min-content and
max-content widths as block flow measures a child (above, "Tables",
"Widths"), measured once a layout an item and only where a track it
spans is intrinsic (an `auto`, `min-content` or `max-content` minimum or
maximum, `fit-content()`, `1fr`'s auto minimum), and its minimum
contribution (§6.6): its px width, its px `min-width`, else, no scroll
container (`overflow-x` visible or clip) spanning an auto minimum, and
no flexible track where it spans several, its min-content width; else
its edges alone. So `repeat(auto-fill, minmax(200px, 1fr))` and
`minmax(0, 1fr)` columns measure nothing, `1fr` measures every item it
holds, and an item spanning `1fr` columns has no automatic minimum.
Columns come first: the container's width is definite. Then
`justify-content` places them in what they leave (Box Alignment 3 §5.3),
each gap the column gap: `start`, `end`, `center`, `left` and `right`,
and `space-between`, `space-around` and `space-evenly`, each share a
floor of the cumulative one in 1/64 px, as flex's are, so the shares
sum exactly to the free space; `normal` and `stretch` stretch the
`auto` columns (§12.8), else start. Columns overflow unsafely, centred
or ended past the content box's start as browsers lay a grid, as flex's
main axis does; rows safely (below, "Alignment"). td-css drops a
`safe` or `unsafe` keyword (td-css/DESIGN.md §4), so neither is
chosen per value.

**Rows and bands.** Items are laid once each in tree order, so their
lines stay in tree order, each at its columns' x and width and the
least top its rows may take: the rows above it, each at its **floor**,
and their gaps. A row's floor is its fixed minimum, and what §12.5
step 2 gives its base size of the single-row items laid in it so far:
their outer heights as laid, or their minimum contributions (a px
`min-height`, a scroll container's edges); at an auto height without
bounds, where rows reach their growth limits, a non-flexible row's
floor is its growth limit's too, at least its fixed maximum. Base sizes
and growth limits only grow, so a floor only grows and never passes
the row's final size, and an item only moves down; items spanning
rows are left out of it. The floors' sums are a Fenwick tree, each
query and raise a unit of work a node. Where every row's size is fixed
(px, a percentage of a definite height, or `minmax(px, fr)` at a
definite height), the rows are sized before any item is laid, and each
item is laid at its area directly, a stretched one at its height, so
nothing moves but by an item's own alignment. Otherwise the items are
laid in **bands**: a band of rows closes after an item where every item
laid so far ends above a row every later item starts at or below (the
least row start of the items after each, found once), and where
nothing couples rows across the grid: `fr` rows, whose fr size is the
largest any item asks or what a definite height leaves; a definite,
least or greatest height, whose free space each row shares or whose
bound a row's size is counted against (§12.6, §12.8). A coupled grid is
one band.
At each close the band's rows are sized by §12 from what its items laid,
their offsets placed below the band before, the tree raised to their
sizes, and each item moved down to its area, stretched or aligned there
or laid again (below), and the outermost retained container keeps the
window. So a row-major card grid closes a band every row, each row's
items laid at their final tops, and an out-of-order grid, or one of
`grid-auto-rows: 1fr`, is one band, every item moved once.

**Alignment** (§11, Box Alignment 3 §6). An item's `justify-self` and
`align-self` (`auto` its container's `justify-items` and `align-items`,
`legacy` its position) are `normal` and `stretch`, `start` (and
`self-start`, `flex-start`, `left`, the baselines), `center` and `end`
(`self-end`, `flex-end`, `right`); `normal` is `start` for a picture and
stretches anything else. Across, a stretched block of auto width and no
auto horizontal margin takes its area's width less its margins, as block
flow gives it; any other its own width or its shrink-to-fit one (above,
"Floats"): min(max-content, max(min-content, the area)) within its min
and max widths, measured as an inline-block's in a block of the area's
width is, not taken from its contributions, which are measured with its
percentages auto, and so a measure more for an item whose tracks
measured it. It is placed by its auto margins, which take the free space
first and none that is negative, else at its area's start, centre or
end, unsafely, as browsers place it: one wider than its area is centred
or ended past its start (Box Alignment 3 §4.4); a table sizes itself and
is placed so, as a flex column's table item, but never past its area's
start. Down, a block of auto height and no auto vertical margin is
stretched to its area's height less its margins, within its own min and
max heights: its content and border heights are rewritten as a flex
line's stretched item's are, or it is laid at that height where its rows
are fixed; auto vertical margins share positive free space; `center` and
`end` move it down; an item taller than its area stays at its top, as
`safe` alignment has it. A table and a picture are not stretched. A
stretched item overflows with its stretched box and what it holds, not
the box it first laid: block flow notes what a box's content reached
before its own border box, on a page with grid containers.
`align-content` places rows in what a definite or least height leaves,
safely: never up.

**Laying again.** An item's area height is definite once its rows are
sized, and what it holds is laid against it, as a stretched flex item's
(above, "Flex", "Laying again"): a stretched item whose content holds
percentages of its height, or wants its height and is stretched from
the height it laid, and an item of percentage `height`, `min-height`,
`max-height` or relative offset, laid first as at an auto height, are
laid again at their area's height, with every item after them in the
band, from the first such, once, at their final places; nothing then
moves. The state before each is a `Mark`, `mark` and `restore` as a flex
line's, on the same stack; one certain to be laid again (its own
percentage, or percentages in it) is the band's last marked, as a flex
line's `settled` one. Re-lays nest at most `MAX_RELAY` (2) deep with
flex's: an item laid in two open re-lays is laid once. A grid's content
wants its height (it lays otherwise at another definite height of it)
where it has `fr` rows, `auto` rows its `align-content` stretches, or
`align-content` other than a start, and its content holds percentages
of it where a row or its row gap is a percentage.

**Measured widths.** Measured for a cell, a float, an inline-block or
an item, a grid's content is placed and its columns sized under a
min-content and then a max-content constraint (§12.3), percentages auto:
its min-content width the columns' sum and gaps under the first, its
max-content width under the second. Under a constraint an auto minimum
takes the item's min-content contribution limited by a fixed maximum,
free space is 0 under the first and infinite under the second, and an
`fr` column takes its base under the first and, under the second, the
largest fr size its tracks' bases and its items' max-content
contributions ask. An automatic repeat repeats as many times as a px
`max-width` holds, else as few as fill a px `min-width`, else once.
Each item is measured at most twice a layout, charged as measuring is
(`MEASURE_BOX` and its scalars): its grid's second measure keeps its
contributions, by the box of the grid's first item, for whatever lays
the grid again or measures it; a grid measured once keeps none.

**Painting.** A grid item paints as a flex item does, it and the boxes
within it after the in-flow boxes around its container: td-page counts
a box whose nearest ancestor with geometry is a grid container as laid
apart (`StyledDocument::is_grid_container`), on a page with any.
Items among themselves paint in tree order, not by placement.

**Inline grid and baselines** (§10.8). A grid's first baseline is its
first item's in grid order: the first in row-major order of its areas'
first cells, tree order among items sharing one, whatever their source
order; that item's first line's baseline, else its border box's bottom
(its synthesized baseline), less its own relative offset; with no item
it has none. The offset is taken off only for an `inline-grid`: a
baseline cell or baseline flex item holding a block grid reads its
lead's line or box where the offset put it, so a lead of `top: 10px`
puts the baseline 10 px lower than browsers do. Its lines are no
inline-block's last in flow (below, "Output and lines"), so it has no
last baseline. An `inline-grid` is an
inline-block whose content is laid as a grid's, shrink-to-fit by
`grid_intrinsic`, its baseline its first: `lay_item` asks for it as for
an inline-flex's, and with no item it is its bottom margin edge. A cell
aligned on its baseline, or a flex item sharing its line's, whose first
line a grid lays takes the grid's first baseline the same way, so no
other item's line takes it. Where it is wanted the grid finds that item
once placed, a unit of work an item, and lays it watched, its first line
kept whatever the window as a cell's first is; what it found, the line
or, for an item of no line, that item's box, whose bottom is read once
it is placed, is kept where a first line is (`First`, which marks save
and restore as a re-laid flex line's, a box's index with the top bit),
so a grid whose first item is such a grid gives that item's synthesized
baseline too. Every table cell asks for its first line, so a grid that
is a cell's first content pays that unit an item whatever the cell's
`vertical-align`.

**Output and lines.** Geometry is in postorder: each item's, then the
container's. Lines are in tree order, item by item, as a flex
container's are, so line order is not y order where items are placed
out of source order or moved by their alignment: an item placed in the
first row after one in the second has its lines after the second's,
above them. An anonymous item has no geometry, its lines naming the
container. A grid's lines are no inline-block's last in flow, as a
flex container's (`last_baseline` restored around it); its first
baseline is above's, "Inline grid and baselines".

**Windows.** Lines laid in a grid may move down until their band
closes, so where any may (rows not all fixed, or an item centred, at
the end or with an auto vertical margin) a grid's lines and markers are
kept whatever the window above its end while a band is open, as a
table's are, and the outermost such container or table keeps the
window's once each band closes; one starting at or below the window's
end is dropped as laid, since lines only move down. A row-major grid
holds at most a row of lines above its window; one band, a coupled or
out-of-order grid, holds every line above its window until it ends,
charged as laid, and is refused `MAX_PAGE_BYTES` past the page budget.
What a re-lay drops is laid since the window was last kept and is laid
again at its final place. A windowed layout equals the filtered whole
one.

**Bounds.** Each item is a 192-byte record and each track an 88-byte
one, in budgeted stacks a nested grid extends after its ancestors' and
truncates when done, charged with the layout's output as they grow; the
floors' tree is 8 bytes a row, and sizing sorts its items' 8-byte span
keys in a budgeted scratch vector. Gathering items charges a unit a
child looked at, placement a unit an item and a word probed or marked.
An axis's name index, the engine's scratch while a grid's items are
placed, emptied for each grid and so charged once a layout at its
largest, reserves up to some 100 bytes a name as the list is written,
its entries and scratch grown by doubling (page bytes, counting twice
what is reserved, 1.2 KB for a list of 4 names, 25.6 KB for 100 and 198
KB for 1,000), charged a unit an item and a unit a name of the list, its
sort's bound before it (n log n comparisons of the longest name, a unit
each and one for each 64 bytes), and a unit a line or block each name is
given: what the list spells, not its repeats expanded, so 400 names of
2,503 bytes in an `auto-fill` repeat of 10,000 tracks cost 231,033 work
and 0.5 ms. A lookup is charged a unit a probe of the names and one for
each 64 bytes of the name, compared as byte slices, and a unit a block
and a probe of its lines each time it counts them, some 15 times for a
`k`th line. Sizing charges a unit a track, and three a track an item
spans for each sub-step it distributes in, and a unit a track for each
pass of a distribution or of finding an fr size, each pass freezing a
track. Each item is measured at most twice a layout, its contributions
kept from its grid's second measure in a 40-byte record, a unit of work
an item to keep and one to take, found by a table of 4 bytes a box made,
at its size, as a grid page first measures an item; laid once in each
open lay of its ancestors and moved once a lay (its lines, boxes and
markers a unit each), its floor's tree a unit a node. A band laid again
lays its items from the first marked one again, so costs what flex's
lines do: about twice laying it where that is its first item. As flex's,
a box is laid at most 1 + m + m(m - 1)/2 times where m of its ancestors'
bands and lines lay again, re-lays nesting at most `MAX_RELAY` deep. So
20,000 paragraphs of three words in d grids of `height: 100%` each
nested in the last, each grid's content wanting its height, cost 1.08
million work at d = 0, 4.6 million (66 ms) at 2, 13.2 million (174 ms)
at 4, 28.3 million (367 ms) at 6, 50.0 million (652 ms) at 8, and are
refused `MAX_LAYOUT_WORK` at 12; a lone leaf in such a nest costs as the
cube of the depth, 0.90 million work (30 ms) 60 deep, 7.0 million (236
ms) 120 deep (2.3 KB of page), 32.4 million (1.1 s) 200 deep and 63.1
million (2.2 s) 250 deep, a little short of the limit, which refuses
some deeper, about 2.2 s and 34 ns a unit. Placement, sizing and laying
cost what the items do, linearly, a Fenwick query and a name's searches
aside (log rows, log names). Nested grids of auto width measure each
item once, linear in depth: charged, and refused `MAX_LAYOUT_WORK` past
it; a grid's items are laid one level below it, and `MAX_DEPTH` bounds
the nesting. Every size is clamped to `MAX_COORDINATE` and every factor
to 2^40 units of 2^-20, so shares and fr sizes are exact in i128.

**Measured.** Release, the host of §6, a harness's deterministic metrics
(advances of 5 to 9 px by scalar, 1.25 em lines), 2026-11-28 under a
load average of about 1.3, pinned to one CPU, medians of nine layouts,
the build before built from `git archive` of its tree. Eleven 2 MiB
shapes without grid (prose, blocks, table rows, nested tables, floats,
inline-blocks, nested lists, inline tables, navbars, flex cards, a
wrapping row of `height: 100%` cards) and 300 generated pages of blocks,
tables, floats, inline-blocks, lists, pictures and flex give identical
boxes, lines, markers, height, overflow, cuts, work, page and output
bytes and charges, whole and in three windows, at 1280, 832 and 200 px
(4,043 layouts), against the build before; three rounds interleaved with
it lay them in the same time, -4.9% to +2.4%. Pages whose grids laid as
blocks before now lay them (work against the blocks', at 1280 px): 2.0
MiB of `repeat(auto-fill, minmax(200px, 1fr))` cards, a heading and a
paragraph each with padding and a border, each row a band, in 61 to 73
ms, 4,751,034 work (1.14 times, 49 ms before); the same cards in
`repeat(4, 1fr)`, whose `1fr` columns measure every card, 81 ms and 121
ms at 200 px, 6,590,118 work (1.6 times); page shells of
`grid-template-areas` (a header and a footer spanning a 150 px nav and a
`1fr` main), 85 ms, 7,021,786 work (1.6 times); 2.0 MiB of paragraphs in
`1fr 1fr` columns of `grid-auto-rows: 1fr` with the first item placed in
row 20,000, one band of every item, moved once, 104 ms and 131 to 152 ms
at 200 px, 9,449,618 work (1.9 times), every line held until the grid
ends. The worst found are grids whose items lay again: cards that are
each a grid of `auto 1fr auto` rows, each laid at its auto height and
again at its row's, 181 ms, 11,994,303 work (3.1 times, 47 ms before),
and cards holding a child of `height: 100%`, laid again so, 97 ms,
8,230,361 work (2.2 times). Line names cost their index and two searches
an item: 150,000 items placing by four absent names each in 1,000-name
lists of 28-byte names, in two styles in turn, lay in 137 ms, 2,404,401
work (4.3 s and 4,800,047 work before the index and kept placements); in
nine, each searching again, 197 ms, 28,804,049 work, 6.8 ns a unit.
Increment d, 2026-11-28 against 4acfac5cb, the same 4,043 layouts
without grid identical; timing them interleaved three rounds, the build
is 1.4% to 2.3% slower in total, the most 5% on a shape, as much as a
function never called added to the build before moves it (1.5%, 4.3% on
a shape): code placement: of what those pages run, only the picture
display check moved apart (`inline_picture`) and `lay_item`'s
inline-flex test, now one for grids too, changed. 2.0 MiB of paragraphs
each holding an `inline-grid` of two items, its second placed first in
its row, lay in 95 to 101 ms, 5,471,286 work at 1280 px, 512 a
paragraph, as an inline-block holding the same grid does (523 a
paragraph; 9.4 us a paragraph against its 9.1), an `inline-flex` 431.
The card grid above with `justify-items: center` or `end` measures each
card shrink-to-fit, 91 ms, 6,867,231 work (1.36 times stretched cards'
5,060,405); in `repeat(auto-fill, 200px)` columns of `justify-content:
space-between`, 62 ms, 4,944,429 work.

**Departures and later increments.** `dense` packing is laid as sparse.
Baseline self-alignment is start alignment (§11.6's shim and `last
baseline` with it), so no item shares a row's baseline and a grid's
first baseline is always its first item's in grid order (§10.8's first
rule never applies); a grid has no last baseline: an inline-block
holding one takes its bottom margin edge or a line after it. `order`
does not reorder items for placement, painting or grid order (§8.5's
order-modified document order is tree order). Subgrid, masonry and
writing modes other than horizontal left-to-right are not laid. §12.1
step 3, sizing the columns again once the rows' sizes are known for
items whose min-content width depends on their height, is not run.
Percentage rows of a grid of auto height are auto, not resolved again
against the height that gives (§7.2.1): sizing its rows again would move
items up. A row's `auto-fit` repeat is laid as `auto-fill`. Tracks an
area adds past the template, beside implicit tracks, take the auto sizes
from the first, not the cycle after the explicit grid. A spanning item's
limited contribution under a constraint is not limited by its tracks'
fixed maxima. Rows are aligned safely (never above the content box);
columns are not. An item taller than its area moves nothing up for
`center` or `end`. A table item is not stretched and is never narrower
than its columns' minimum. A stretched item laid again keeps the row
sizes the first lay measured, so content that grows when laid at its
area's height overflows it. An item whose first line an outside list
marker waits for is not laid again, as a flex item's is not (above,
"Flex"): `<li>` holding a grid whose first item is `height: 50%` lays it
at its auto height. `safe` and `unsafe` overflow positions are not told
apart (above, "Tracks"). A relative offset on a box within the first
item in grid order moves its grid's first baseline with the line it
moves, as it does a flex container's (above, "Flex"): a first item
holding a paragraph of `position: relative; top: 8px` gives 23 px where
browsers give 15. A picture of auto width is not stretched across its
area (one of a `width` attribute has a width not auto, which browsers do
not stretch either). A table item is placed across never past its area's
start.

## 6. Work bounds, resize and validation

All limits are named constants and tested at and beyond their edges.
The layout limits supplement, not weaken, td-html and td-css limits.

| Limit | Ceiling | Resource |
| --- | ---: | --- |
| MAX_PAGE_INPUT | 2 MiB | original input admission, by default |
| MAX_INPUT | 4 MiB | input admission a caller may set |
| MAX_PAGE_BYTES | 224 MiB | combined charged retained page, or one request's |
| WORKING_BYTES | 64 MiB | measured transient/allocator allowance |
| MAX_BOXES | 262,144 | box/source records |
| MAX_STYLES | 16,384 | distinct complete computed styles |
| MAX_POOL_BYTES | 64 MiB | style pool within page budget |
| MAX_POOL_WORK | 67,108,864 | pool field/component and string-byte visits |
| MAX_STYLE_COMPARISONS | 1,048,576 | pool equality probes |
| MAX_DEPTH | 256 | layout ancestor stack; a table level spends four (§5, "Tables", "Bounds") |
| MAX_LAYOUT_WORK | 64,000,000 | visited records/scalars per layout; a measured block, table or cell eight (§5, "Tables": worst cases there) |
| MAX_CASCADE_WORK | 128,000,000 | weighted cascade units per styled document |
| MAX_LINE_SCALARS | 65,536 | pending single-line scratch; a line past it breaks or is cut (§4) |
| MAX_LINES | 1,048,576 | counted lines, emitted or not |
| MAX_FRAGMENTS | 1,048,576 | emitted text, replaced and marker fragments and decorated inline slices |
| MAX_FRAGMENT_SCALARS | 1,024 | scalars one text fragment coalesces (§3) |
| MAX_MARKER_BYTES | 17 | one list marker's text (§5, "List markers") |
| MAX_TABLE_COLUMNS | 4,096 | one table's grid columns (§5, "Tables") |
| MAX_GRID_CELLS | 4,194,304 | one grid container's rows by columns (§5, "Grid"); td-css clamps its lines to ±10,000 |
| MAX_COLSPAN, MAX_ROWSPAN | 1,000, 65,534 | HTML's clamps on a cell's spans |
| MAX_VIEWPORT | 1,000,000 px | viewport width and height |
| MAX_COORDINATE | 1,000,000,000 px | absolute geometry extent |

Dimensions, arithmetic and metrics are validated before use; NaN,
infinity, overflow and exhausted budgets return errors. Traversal and
normalization charge work even when output is hidden or outside the window.
No panicking indexing or production panic surface is permitted. Input
length is supplied explicitly when borrowing an already-parsed Document,
because its decoded text cannot recover the original byte count.

Resizing width reuses the DOM and shared styles when the caller's media
environment is unchanged. Changed media queries require a new StyleSet
and recascade. Exact block heights require an O(nodes + text scalars)
measurement pass on every width change, which td-web pays at every
resize (td-web/DESIGN.md §10, "Relayout"). In the release-mode 2 MiB
fixtures below, a width-only resize from 1280 to 832 px took median
**54–67 ms** with synthetic font metrics; individual runs ranged from
**53 to 69 ms** on the measured host, under a load average of 1 to 2
(105–194 ms medians under a heavier load when first measured). These
figures exclude HTML parsing, cascade and the release of the previous
output. A full recascade is much more expensive for many-element pages.
This is synchronous O(page) work, not a guarantee of an interactive
frame time; the caller's flag (§3) can stop it, and scheduling belongs
to the consumer.

Line boxes can be emitted lazily for a half-open vertical window: measure
the whole flow, retain block geometry, emit only intersecting logical line
boxes. Empty windows emit none; on a page with absolutely positioned
boxes every line is kept until the layout ends, then the window's (§5,
"Positioning"). This is line-box intersection, not a glyph
ink query; a painter must account for overhang in its overscan.
Every line is measured for overflow even when not retained. Bounds include
signed image margins and fractional replaced geometry, rounded outward to
1/64 px. A line's content advance can be negative with negative image
margins; geometric rectangles still have non-negative extents. This saves
output memory but does not skip the measurement work. The first API repeats
that pass for another window; paragraph checkpoints and incremental layout
are deferred. A page's script changes its tree, and each coalesced change is
a full recascade and layout of a new snapshot, as a page arriving is, except
that a text-only change can reuse the cascade (§2, "Text updates");
incremental restyle and relayout is td-js's stage of
that name (td-js/DESIGN.md, "Stages"), measured against this whole
pass. It has exact total height, unlike a progressively unknown
document tail. A consumer may discard the previous Layout before resize to
avoid overlapping outputs. If it keeps both, it passes the previous
output_bytes in Request.retained_output_bytes; the same admission budget
then covers both results. Width changes that alter active media rules add
stylesheet compilation and cascade costs to the layout-only pass.

Tests cover source ranges and transformations, sibling style sharing and
custom-property differences, CSS used-size examples, inline/block splits,
hidden trees, image placeholders, every refusal edge and deterministic
repeated layout. A small independent prose-wrap oracle checks line breaks
across changing widths, node boundaries and fractional advances. Windowed
output must equal filtering a full layout. No live network test enters the
gate. Corpus HTML/CSS remains under agent scratch, never committed; only
small synthetic reproductions enter the repository.

### Measured corpus and 2 MiB cases

Measured on an AMD Ryzen 7 5700G Linux host, with release optimization,
three fresh processes per page/configuration. Timings below are medians,
RSS is the largest Linux VmHWM across those processes, and MiB means
2^20 bytes. Other host checks ran concurrently: these are observations,
not portable latency thresholds. File reading is outside timed stages;
source strings and compiled sheets remain alive for RSS measurement.

The deterministic font provider returns 0.5 em advances for scalars through
U+00FF and 1 em for other scalars, a 1.25 em line box and a 0.9375 em
baseline, rounded to 1/64 px. It does not measure TrueType parsing, glyph
rasterization or font-cache growth. Separately, 3,500 generated text/width
cases passed against actual td-ui prose::wrap through the scale-one,
16 px metrics adapter. The committed independent word-wrap oracle and
synthetic corpus shapes run without a td-ui dependency or installed fonts.

The eight URLs are the td-dom corpus in td-dom/DESIGN.md, captured again
2026-11-11 05:19 UTC. Each page includes inline and linked stylesheets in
source order, with link/style media attributes wrapped as @media. No
@import, font, image or script is fetched. The four environments match
that earlier experiment: screen 1280x720 light; screen 390x844 dark;
print 1280x720; and desktop interaction with the first link focused and
hovered through its ancestors, plus checked/selected state from attributes.
All 32 page/configuration combinations of that capture complete with zero
refusals in all three trials, including full layout, resize and window
retention. The Guardian's front page fetched on 2026-11-15 styles and
lays out within the default limits (below, "Style-pool work on The
Guardian"). This
is a workload check, not a visual browser-equivalence claim. Unsupported
CSS and the fallback formatting in §5 still apply.

The table shows desktop values except peak RSS, which spans all four
configurations and all layout passes. Setup is parse + stylesheet compile
+ cascade; layout excludes setup. Charged page storage includes DOM,
original input, shared styles, full output and conservative capacities.
It can exceed process RSS because it deliberately overcharges allocations.
As measured it holds td-dom's index and construction's scratch too,
108 bytes a node, which a layout's charge no longer does (§2): 0.07 to
1.30 MiB for these pages.

| Page | HTML bytes | Nodes / styles | Charged page MiB | Setup ms | Layout ms | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Wikipedia | 635,870 | 12,607 / 335 | 17.1 | 409.5 | 8.5 | 14.1 |
| MDN | 328,385 | 8,164 / 118 | 9.4 | 1101.9 | 6.4 | 9.4 |
| Bootstrap | 96,197 | 3,770 / 365 | 11.1 | 83.3 | 2.4 | 11.3 |
| Debian | 15,863 | 713 / 45 | 1.1 | 5.8 | 0.4 | 3.8 |
| kernel.org | 20,436 | 857 / 46 | 1.2 | 3.7 | 0.4 | 3.7 |
| Rust Book | 34,512 | 696 / 34 | 1.1 | 7.6 | 1.0 | 4.3 |
| Guardian | 1,498,839 | 5,745 / 836 | 37.8 | 471.6 | 3.2 | 26.5 |
| GitHub | 320,585 | 3,099 / 205 | 11.3 | 297.2 | 1.4 | 37.9 |

For Wikipedia, MDN, Bootstrap, Debian, kernel.org and Rust Book, both HTML
and raw CSS bundle hashes equal the earlier td-dom capture. The latter
hash concatenates fetched sheets without media wrappers. Guardian and
GitHub changed; their new identities are below. No fetched bytes enter
the repository. MDN's exact-match comparison supports the reduction from
131.9 to 9.4 MiB; the overall 37.9 MiB peak comes from GitHub's retained
stylesheet inputs, not a claim that every page uses less than 38 MiB.

| Page | HTML SHA-256 | Raw CSS bundle SHA-256 |
| --- | --- | --- |
| Guardian | `0ccd62832c437c3fe14c593d77a666ffe5246c37d83805c174e03f3609490690` | `bf9390636879592cbf11920faecf320cb622fd48dcb7cefac319c87c1c6750bc` |
| GitHub | `4a2e1770d3de492ad9e66a6fb89dd258bc1541251504475cc88c611c8190c3cc` | `8ac92b79d9f97b8b98fd27509a2e848a54f9590f57e0a7e7eb89e783fc7697d5` |

The synthetic HTML inputs are exactly 2,097,152 bytes. Prose starts with
`<p>` and repeats `words here `; word starts with `<p>` and repeats `x`;
blocks starts with `<body>` and repeats `<p>abcdefghijklmnop</p>`. Each
repetition stops before exceeding the input ceiling and remaining bytes
are filled with `x`. They use HTML_UA_CSS alone. All have three interned
styles; prose and word have six DOM nodes, blocks has 182,365. Desktop
full layout is followed by a 1280-to-832 px resize with frozen styles and
a 1000..1800 px vertical window at the resized width. Measured again on
2026-11-15 under a load average of 1 to 2, before td-css's faster
cascade, which styles blocks in about 400 ms on the same host
(td-css/DESIGN.md, "Computed-style sharing").

| Shape | Parse / cascade ms | Full / resize / window ms | Full / window lines | Full / resized / window charged MiB | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Prose | 16.0 / 0.0 | 54.5 / 55.3 / 48.0 | 13,618 / 41 | 14.3 / 18.5 / 10.1 | 12.4 |
| Word | 16.1 / 0.0 | 54.7 / 53.7 / 47.0 | 13,274 / 41 | 14.3 / 18.5 / 10.1 | 12.3 |
| Blocks | 49.2 / 416.0 | 70.5 / 67.0 / 52.9 | 91,181 / 23 | 115.9 / 115.9 / 81.9 | 91.1 |

Charges are recomputed after §2's split; blocks' were 18.8 MiB more,
the index and scratch of its 182,365 nodes.

Resized full line counts are 21,184, 20,561 and 91,181 respectively.
Resized layout work is 6,333,820, 6,291,454 and 4,650,203 visits; windowed
work is identical, confirming that line retention is lazy but measurement
is not. Window output alone is 18,720 bytes for each text case and
36,299,872 bytes for blocks, whose whole-page box geometry remains.
These figures do not justify promising viewport-only CPU cost.

The overlap probe keeps the old full layout while constructing the new
one. It succeeds for prose and word at 22.8 MiB charged, and for blocks
at 184.5 MiB, its 68.6 MiB old output beside a 34.1 MiB tree, a 13.2
MiB styled document and the new 68.6 MiB, in a median 66.9 ms; the
table times the resize after releasing the old output. A denser page's
overlap is refused MAX_PAGE_BYTES (below, "Caller-set limits"), so a
caller should release or budget old output before choosing this path
rather than routinely retrying it. The largest accepted case, that
overlap, plus the 64 MiB working allowance is 248.5 MiB, within the
roughly 300 MB target; observed RSS does not exhaust that allowance.
This is measured coverage, not a worst-case RSS proof.

Committed synthetic regressions exercise the exact 2 MiB prose/word
shapes, DOM byte-range validity and window equivalence, a smaller dense
block shape that refuses overlapping output under a lowered page budget,
and repeated global custom properties shared by differently colored
siblings. Timing and RSS are deliberately not assertions in the gate.

Naming each line's block and end (§4, "Line ends") costs a full layout
little: interleaved with the build before it, pinned to one CPU under a
load average of 4 to 6, medians of seven processes of nine layouts
(2026-11-16), 2 MiB each: prose 50.8 ms before and 51.1 after, one
word 49.1 and 50.0, 46-byte text-page lines at 128 px 82.0 and 83.2,
`ab <img width=20 height=10>` 23.0 and 24.0, and blocks, a block and a
line each, 71.1 and 74.8 (5%).

### Caller-set limits

Each `Limits` field defaults to its constant above and is clamped to it,
with one exception. `Limits::input` defaults to MAX_PAGE_INPUT, a page's
markup, and a caller may raise it to MAX_INPUT, td-html's own input
bound (`MAX_INPUT_BYTES`, from which it is taken), for a text page whose
text is one node (td-web/DESIGN.md §10, "Cuts"); a larger value is
clamped there. Input past the limit is refused `Limit("MAX_PAGE_INPUT")`,
the default's name, which covers a raised limit too. Nothing else is
sized from the input bound: text offsets are `usize` byte ranges and the
input is charged at its length. The other bounds (td-html's MAX_NODES
and MAX_WORK, MAX_BOXES, MAX_CASCADE_WORK, MAX_LAYOUT_WORK, MAX_LINES)
hold 4 MiB of markup as they hold 2 MiB; td-html's MAX_NODES refuses the
blocks shape doubled. What does not hold is a margin under
MAX_PAGE_BYTES: 4 MiB of markup within MAX_NODES can lay out denser than
any 2 MiB shape, and MAX_PAGE_BYTES then refuses it by name (below).

`Limits::styles` is td-css's PoolLimits, passed to the style pool:
its `seed`, None by default, keys the pool's style and custom-map
fingerprints and the slots of its index tables, which without one td-css
takes from addresses ASLR places, with no system call (td-css/DESIGN.md,
"Computed-style sharing"). A caller with entropy of its own passes it
there; td-layout adds none. The pool's work, and so whether a page meets
MAX_POOL_WORK, does not depend on it.

`Limits::style_attributes`, true by default, cascades every element as
if it had no `style` attribute when false: the attribute is not looked
up, so it is neither parsed nor cascaded, and the cascade charges nothing
for it (its bytes stay in the document's charge, as td-html counted
them). Each computed style, the pool and `CascadeWork` equal those of
the same page with the attribute renamed. Removing it instead can change
the tree: td-html's Noah's Ark clause compares formatting elements'
attributes. Selectors still see the attribute, as any other: `[style]`
matches, and td-css's attribute scans count it. td-web's second rung and
`F9` cascade so, with the user-agent sheets alone (td-web/DESIGN.md
§10).

`Request::bytes`, None by default, sets one layout's ceiling on charged
bytes (the tree's and styled document's, `retained_output_bytes` and
the new output together, `Layout::page_bytes`) in place of the styled
document's `Limits::bytes`, fixed when it was cascaded. It is clamped to
MAX_PAGE_BYTES and may lie above or below the styled document's limit;
past it the request is refused `Limit("MAX_PAGE_BYTES")`. It bounds the
conservative admission model (§2), not td-alloc storage. A document
built by `new` or `with_state` owns a budget sized from its own
`Limits::bytes` (§2), so a request raised past that can still fail
`Error::Memory`; only a caller that builds with `with_budget` or
`shared` and sizes that budget gets the whole raise.
`inline::wrap_text`, which takes no request, keeps `Limits::bytes`.

**Measured.** Release, the AMD Ryzen 7 5700G host, deterministic metrics
as above (a monospace advance of 8 px at the 16 px UA size). The 4 MiB
markup rows were measured once each on 2026-11-15 under a load average
of 1 to 2, at 1280 px and at 128 px, td-web's narrowest viewport
(td-web/DESIGN.md §10, "Pipeline and threads"), which HTML_UA_CSS's body
margin leaves 112 px of. Peak is the smallest td-alloc budget, found by
bisection to 64 KiB, under which styling and one layout succeed; the
tree keeps a budget of its own, 24 to 30 MiB for these shapes. A
paragraph shape repeats `<p>` and that many letters; the `style` shape
repeats `<p style="top:0;left:0;color:red">a`.

| 4 MiB markup | Nodes | Parse / cascade / layout ms at 1280 | Lines at 1280 / 128 | Charged MiB at 1280 / 128 | Peak MiB at 1280 / 128 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 26-letter paragraphs | 254,203 | 83.5 / 567.1 / 129.7 | 127,100 / 254,201 | 152.6 / 186.6 | 64.4 / 89.9 |
| 32-letter paragraphs | 215,097 | 76.3 / 507.6 / 128.0 | 107,547 / refused | 138.0 / refused | 58.7 / — |
| 48-letter paragraphs | 152,523 | 62.2 / 340.5 / 109.2 | 76,260 / 305,040 | 114.8 / 216.8 | 49.6 / 126.1 |
| `style` attributes | 239,678 | 59.7 / 740.2 / 43.9 | 119,837 / 119,837 | 172.6 / 172.6 | 62.3 / 62.3 |

"Refused" is `Limit("MAX_PAGE_BYTES")` on one layout. Twenty-six letters
are the densest paragraphs MAX_NODES admits at 4 MiB. Of two layouts
held together, the 48- and 32-letter shapes' at 1280 px fit, at 178.4
and 212.1 MiB; the 26-letter shape's would charge 233.2. Charges are
after §2's split (2026-11-16), which admits two things refused before:
the 48-letter shape at 128 px, whose tree, styled document and layout
hold 114.8 MiB of td-alloc storage, and the 32-letter pair, 106.5 MiB.
At 128 px admission is not monotonic in paragraph length: 26 to 28
letters fit, 29 to 40 are refused, 41 and 42 fit under the line array's
68 MiB step, and 43 and more fit. 43 letters charge the most measured,
222.4 MiB, 168.2 MiB of it the output of 335,544 lines.
4 MiB of prose or of one word charges 28.5 MiB and lays out in about
107 ms (2026-11-14, medians of three).

**Text pages.** A text page is `<!doctype html><plaintext>` and its
text, styled `plaintext{display:block;white-space:pre-wrap;
overflow-wrap:break-word;font-family:monospace}` as td-web's sheet
styles it, its text within
td-web's `MAX_TEXT` (4 MiB) and cut where it would lay past
`MAX_TEXT_LINES` (262,144) lines at td-web's least width (below). A
layout's line array dominates its output, and is charged in capacity
steps: it grows by doubling, each step charging twice the capacity it
adds at 136 bytes a line, so up to 131,072 lines charge 34 MiB, to
262,144 68 MiB, to 524,288 136 MiB, and past 524,288 lines a layout is
always refused.
A per-line figure is therefore an artefact of where the count falls: 356
bytes a line at 199,999 lines is the 68 MiB step. A line holding more
than one fragment adds its fragment array, in the same steps: 224 bytes
for two fragments, 448 for three or four, 864 for five to eight. A
preserved tab coalesces with the source text around it (§4, "Tab
stops"), so a line of one text node is one fragment whatever its tabs
(one a 1,024 scalars, so at most `MAX_TEXT` / 1,024, 4,096, more in a
text page, under 1 MiB a layout),
and a tabbed page costs what an untabbed one of its laid lines does,
plus its bytes in the tree's and styled document's charges (about 1
MiB a tab a line at 199,999 lines). Measured on 2026-11-15 with the
deterministic metrics: one layout's charge in MiB, with its lines where
they differ from the source's (a page's lines end in a newline, so its
last line is empty and 199,999 lines lay 200,000), and whether a second
layout fits beside it (`retained_output_bytes`), else one, or refused
(`MAX_PAGE_BYTES`):

| Text page, 0.5 em (8 px) | 1280 px | 320 px | 128 px | 104 px |
| --- | ---: | ---: | ---: | ---: |
| 199,999 lines of 12 letters | 80.4, two | 80.4, two | 80.4, two | 148.4 (399,999), one |
| 199,999 lines of 19 letters | 87.1, two | 87.1, two | 155.1 (399,999), one | 155.1 (399,999), one |
| 46-byte lines, 4 MiB | 54.0 (91,180), two | 88.0 (182,360), two | 156.0 (364,720), one | 156.0 (455,899), one |
| a tab and 12 letters | 81.4, two | 81.4, two | 81.4, two | 149.4 (399,999), one |
| two tabs and 12 letters | 82.3, two | 82.3, two | 82.3, two | 150.3 (399,999), one |
| four tabs and 12 letters | 84.2, two | 84.2, two | 84.2, two | 152.2 (399,999), one |
| `aa\tbb\tcc\tdd\tee`, 199,999 | 82.3, two | 82.3, two | refused | refused |
| `name\tvalue\tthird\tx\ty`, 4 MiB (199,727) | 88.0, two | 88.0, two | refused | refused |
| `a\tb\t…\tj`, 199,999 | 87.1, two | 155.1 (399,999), one | refused | refused |
| 199,999 lines of 12 and one to 4 MiB | 88.0 (210,090), two | 88.0 (241,955), two | 156.0 (313,877), one | refused |

| Text page, 0.6 em (9.6 px) | 1280 px | 320 px | 128 px | 104 px |
| --- | ---: | ---: | ---: | ---: |
| 199,999 lines of 12 letters | 80.4, two | 80.4, two | 148.4 (399,999), one | 148.4 (399,999), one |
| 199,999 lines of 19 letters | 87.1, two | 87.1, two | 155.1 (399,999), one | refused |
| 46-byte lines, 4 MiB | 54.0 (91,180), two | 88.0 (182,360), two | 156.0 (455,899), one | refused |
| a tab and 12 letters | 81.4, two | 81.4, two | 149.4 (399,999), one | 149.4 (399,999), one |
| two tabs and 12 letters | 82.3, two | 82.3, two | 150.3 (399,999), one | 150.3 (399,999), one |
| four tabs and 12 letters | 84.2, two | 84.2, two | 152.2 (399,999), one | 152.2 (399,999), one |
| `aa\tbb\tcc\tdd\tee`, 199,999 | 82.3, two | 150.3 (399,999), one | refused | refused |
| `name\tvalue\tthird\tx\ty`, 4 MiB (199,727) | 88.0, two | 156.0 (399,455), one | refused | refused |
| `a\tb\t…\tj`, 199,999 | 87.1, two | refused | refused | refused |
| 199,999 lines of 12 and one to 4 MiB | 88.0 (212,170), two | 88.0 (251,428), two | refused | refused |

0.6 em is td-ui's monospace face (9.59375 px at 1/64 px precision).
The leading-tab measurements assumed a dropped indent. Under §4
the indent stays with the first word and can take more lines.
Each measured layout took 90 to 190 ms (medians of three), a tabbed
page about as long as an untabbed one (the TSV page at 1280 px 125 ms).
Refused, at td-web's narrowest pane
(128 px, 14 columns at 0.5 em and 11 at 0.6 em), and at 320 px with
0.6 em (31 columns), are only pages whose source lines each lay as
several lines: no layout holds more than 524,288 laid lines, and the
count is not the source's. With n source lines, B bytes of
text and c columns an untabbed page lays up to (B + (c - 2) n) / c
lines (471,019 at 14 columns, about 563,000 at 11); a tab can stand
for up to eight columns of one byte, so a tabbed line lays up to its
expanded width over c, and short tab-separated lines wrapping into
three (`aa\tbb\tcc\tdd\tee` is 34 columns, `name\tvalue\tthird\tx\ty`
33, `a\tb\t…\tj` 73) pass 524,288 at 200,000 lines. So a full 4 MiB
untabbed page (199,999 lines of 12 letters and one long line to 4
MiB, or 55,066 of 12 letters and 144,934 of 23) is refused on one
layout at 128 px with 0.6 em and at 104 px with 0.5 em, and so is a
page of short tab-separated lines at 128 px. Two layouts
of any page past 262,144 laid lines do not fit.

So td-web cuts a text page by the lines it lays at its least width,
not by its source lines, and `text::fit` counts them. Given the styled
text page, its metrics, a viewport width and a cap, it sizes the text's
block as layout sizes blocks, through the same `dimensions` from the
viewport down, and lays the one text node through the inline flow
layout lays it with, the same breaking, tab stops and
`MAX_LINE_SCALARS` breaks, into a sink that keeps no line and builds
no fragment, charged work and read for cancellation as a layout is, its
only storage the flow's pending scratch. It lays a source line at a
time, a long one 16 KiB at a time, and stops within that of the cap.
Lines past `Limits::lines` refuse `MAX_LINES` as layout's do, so a cap
within that of them can be refused rather than cut. A text page here
is one text node laid `pre-wrap` or `break-spaces` in an ordinary
block, every other box an ordinary block (no inline box, image, `<br>`,
table, float, inline-block, flex container or list marker, which would
put items or lines in the flow the count does not see, or lay its text
at another width), and its text holds no control scalar but tab,
newline and carriage return: any other shows as U+FFFD, a fragment of
its own (§3), so a line of them would hold several. `fit` refuses
anything else (`Invalid`); td-web's text, its controls but the tab
dropped, meets it.

It returns the lines laid, as `Layout::line_count` counts them for the
kept text, and where the text is cut, a byte offset in its text node:
within the source line that passes the cap, where its first laid line
past the cap would start, when that keeps at least one of its laid
lines; else at the end of the last source line kept, before its
newline. A soft break keeps the source line's indent on its first
line. With a double-width é in 14 columns, ` abcdefghijklmé` splits
before `é` and the kept prefix ` abcdefghijklm` lays in one line
with its indent. The count comes from the flow at the cut, without
a second pass. A line whose first laid line passes is left out whole,
since text cut at its start would lay one more line, empty or of its
indent alone. A page whose first laid line passes keeps nothing.
td-html makes a text page's CR and CRLF one LF and its NUL U+FFFD.
td-web's text, its newlines LF
and its controls dropped, is then its node's, byte for byte, so the
offset is one in td-web's text.

The count td-web needs is one that no wider width exceeds, so a page
cut at its least width fits at every width. In `pre-wrap` a line
from a given start keeps its first solid item. It ends at its last
opportunity before the next solid item that does not fit, or at an
emergency split when needed. Spaces at a line's end hang (§4).
Every advance but a tab's is fixed and a tab's runs to the next
stop after its pen, so an item's end is non-decreasing in its pen:
starting a line later never moves an item's end right, and a wider
line never fits less. A line's end is therefore non-decreasing in its
start and in the width, and by induction a wider width's k-th line
ends no earlier than a narrower one's, so within a source line it lays
no more lines. The breaks at `MAX_LINE_SCALARS` count items and
keep that property (tested below). For example, `   ab c` at four
columns keeps `   a` on the first line and `b c` on the second.
At five columns it keeps `   ab` together and `c` takes the second.
`Fit::lines` bounds the number of lines any wider width lays.
td-web cuts by it. Tests check, over random text pages of words,
runs of spaces and tabs, indents, newlines of every kind (a carriage
return kept in an escaped `pre-wrap` block, which td-html does not
normalise), long words, wide, zero-width and combining scalars, some
past small scalar bounds, under sheets that size the block through
margins, padding, a border and a percentage width, at 19 viewports
from 16 to 1,280 px, that `Fit::laid` equals block layout's line count,
that `Fit::lines` never rises with width and bounds every wider
width's lines, and that a cut text laid again lays what was counted
and stays within the cap at its width and every wider one.

262,144 is the line array's 68 MiB step. A text page within it lays
at most 262,144 lines at every width, a fragment each at most, so two
layouts, the old beside the new, charge at most 136 MiB beside a tree
and styled document of at most 17 MiB measured, within MAX_PAGE_BYTES.
Counting in td-web's least viewport, 128 px, and laying the kept page at
128 and 1280 px, release, pinned, medians of seven counts and of three
layouts under a load average of 3 to 4 (2026-11-15), each count cut at
262,144 laid lines:

| Text page | Em | Count ms | Kept | Lines at 1280 px | Layout ms at 128 / 1280 px |
| --- | ---: | ---: | --- | ---: | ---: |
| 199,999 lines of 12 and one to 4 MiB | 0.5 | 83 | the lines of 12, 0.8 MiB of the last | 205,506 | 123 / 113 |
| the same | 0.6 | 44 | 131,072 lines | 131,072 | 79 / 58 |
| 55,066 lines of 12 and 144,934 of 23 | 0.5 | 75 | 158,605 lines | 158,605 | 117 / 100 |
| the same | 0.6 | 50 | 105,736 lines and a part | 105,737 | 86 / 54 |
| `aa\tbb\tcc\tdd\tee`, 200,000 | 0.5, 0.6 | 33 | 87,381 lines and a part | 87,382 | 69 / 36 |
| `a\tb\t…\tj`, 200,000 | 0.5, 0.6 | 28 | 52,428 lines and a part | 52,429 | 62 / 27 |
| 46-byte lines, 4 MiB | 0.5 | 73 | 65,536 lines | 65,536 | 116 / 77 |
| the same | 0.6 | 58 | 52,428 lines and a part | 52,429 | 100 / 62 |
| a banner and a 4 MiB minified line | 0.5 | 72 | the banner, 2.8 MiB of the line | 18,726 | 115 / 71 |
| the same | 0.6 | 57 | the banner, 2.1 MiB of the line | 16,385 | 97 / 54 |

Every kept page lays 262,144 lines at 128 px, 68 MiB of output, and
its whole is refused there. The count costs half to two thirds of a
layout of what it keeps at 128 px.

None of the three limits slows a page: interleaved and pinned to one
CPU, the 2 MiB shapes cascade within 2% of two identical builds of the
crate without them, which differ by 1% between themselves, and lay out
within 1% (2026-11-14). A 2 MiB page of 43,690 paragraphs, each with a
two-declaration `style` attribute, cascades in about 255 ms with them
and 200 ms without.

Tab stops and the line bound do not slow a page either. Pinned to one
CPU and interleaved with a build of the crate without them, medians of
27 layouts each at 1280 px under a load average of 1 to 2
(2026-11-15): 2 MiB prose 52.8 ms without and 51.3 with, one word 51.9
and 50.9, blocks 68.8 and 67.5, and 2 MiB of 46-byte text-page lines
54.3 and 53.2. Letter-spacing is read once a run, not once a scalar.
The queue keeps the bound's handling and a line's break out of line
(`#[cold]`, `#[inline(never)]`) and a pending tab's interval in its
advance until it is queued: inlining either, or a pending scalar 16
bytes wider, measured 1 to 40% slower.

Intrinsic sizes and ratios kept through min and max (§5) do not slow
a page without images: pinned to one CPU and interleaved with a build
of the crate without them, medians of five rounds of nine layouts at
1280 px under a load average of 2 to 3 (2026-11-15): 2 MiB prose 51.2
ms without and 51.1 with, one word 50.5 and 50.6, blocks 69.2 and
69.7. 2 MiB of `ab <img width=20 height=10> ` (74,898 images, each
now sized through its attributes' ratio) takes 22.6 and 23.5, or 23.6
with a lookup answering every image.

List markers (§5) do not slow a page's layout, and styling a page
without list items takes about 3% longer, which is accepted: medians of
nine rounds, as in §5, "List markers", 2 MiB prose laid out in 45.6 ms
without them and 45.5 with, one word 44.4 and 44.1, blocks 62.9 and
62.6; the blocks shape styled in 406 ms without and 417 to 420 with,
before td-css's faster cascade.
None of that is the new `list-style-position` longhand (the blocks
shape styled in 402.7 ms with td-css's change alone against 403.8
without it), and the box walk's numbering adds at most 0.3 ms. Built
with `codegen-units=1`, the parent commit, this change and this change
with its numbering removed style the blocks shape alike, in 363.4,
363.9 and 361.9 ms: the difference is where the default build's code
units place the code, not work the change does.

### Cascade work

td-css bounds each compute call, not a page (td-css/DESIGN.md §5), so a
cascade could cost its elements times td-css's bound for one. A styled
document therefore sums each element's `ComputeStats` into `CascadeWork`,
which `cascade_work()` reports, and refuses `Limit("MAX_CASCADE_WORK")`
once the weighted total passes `Limits::cascade_work`, whose default and
maximum is MAX_CASCADE_WORK. It is checked after each element, so the
total overshoots by at most one element's work. A pseudo-element whose
style is computed is an element here, counted in `elements`; one td-css
answers None for, no rule declaring `content` selecting it, costs
what follows without the 64 ("Generated
content"). An element costs 64
units, plus:

- one for each match step that is not an inspected string byte (selector
  tests, tree hops, index lookups, gathered bucket entries, and the step
  td-css charges for every four attributes a lookup may compare and every
  four bytes a case-insensitive substring test searches), each candidate
  rule and each declaration taken into the cascade, custom ones included;
- one more for each candidate rule for every 2,048 the element gathers,
  since ordering them costs more as there are more;
- six more for each custom declaration and for each inherited custom
  entry copied into a changed map;
- one for every 16 inspected string bytes and every 64 substitution
  payload bytes;
- five for each substitution component, graph visit or reference;
- for each custom name the element declares itself, 6 times the bit
  length of their number less 12, at least 8, since a name costs more as
  the element's own map grows;
- one for each of td-css's `grid_items`, including each computed length
  comparison argument, a string byte and a named cell
  a `var()` value reparsed as `grid-template-areas` rows tokenizes, and
  two for each area it builds, each time a longhand reparses it, and an
  item of a track list computed for the element, one with an em, rem
  or viewport unit (td-css/DESIGN.md, "Grid"), and a component of a
  `background-image`, or of a background layer longhand's list, computed
  for the element (td-css/DESIGN.md, "Computed property set").

Review of the grid longhands found both uncounted: a substituted string
is a component and a 64th of its bytes, but the areas grammar reads it
a byte at a time and looks each cell up, and a list in `em` is computed
again for every element, `display: none` ones too. 200 thousand-cell
rows reparsed on each of 1,000 `<p>` took 18.0 s for 17,486,961 units,
1,027 ns a unit, and 262,000 hidden `<p>` each computing four
1,000-track lists 19.1 s, about 436 ns a unit; the same rows through
`width` took 23 ms. Measured as below (release, 2026-11-25, pinned to
one CPU, load average 3 to 5), each unit now costs:

| Shape | Units an element | ns a unit | Page |
| --- | ---: | ---: | ---: |
| `grid-template-areas: var(--t)`, 200 rows of 1,000 cells, 100 `<p>` | 1,197,602 | 16.1 | 1.9 s accepted |
| the same, 1,000 `<p>` | — | — | refused in 2.1 s |
| one row of 1,000 two-letter names, descending, `display: none`, 20,000 `<p>` | 6,225 | 16.7 | 2.1 s accepted |
| the same ascending | 6,225 | 16.5 | 2.1 s accepted |
| the same with its first name again at its end, invalid | 4,229 | 19.1 | 1.6 s accepted |
| one name across 1,000 cells | 4,227 | 4.7 | 0.4 s accepted |
| 300 names ascending | 1,992 | 15.4 | 0.6 s accepted |
| 100 names ascending, 120,000 `<p>` | 782 | 13.9 | 1.3 s accepted |
| four lists of 1,000 `minmax(1em,2em)`, `display: none`, 20,000 `<p>` | 4,167 | 17.5 | 1.5 s accepted |
| the same, 262,000 `<p>` | — | — | refused in 2.3 s |
| the same of `minmax(calc(1em + 1px),2em)`, 262,000 `<p>` | — | — | refused in 2.3 s |

A third review found the areas grammar's name lookup quadratic: each
new name was a sorted insertion, shifting the names after it, so a
reparsed row of distinct names arriving in descending order shifted
them all, and each area's name allocation went uncounted. With 120,000
hidden `<p>` (before, then after the binary search, pending runs and
the cell and area units, all refused MAX_CASCADE_WORK but where
accepted):

| Row reparsed on every `<p>` | Before | After |
| --- | ---: | ---: |
| 1,000 two-letter names, descending | 17.5 s | 2.2 s |
| the same ascending | 6.3 s | 2.1 s |
| the same descending through `grid` | 18.3 s | 2.2 s |
| the same descending, displayed (MAX_POOL_WORK) | 5.3 s | 1.6 s |
| 300 names, descending / ascending | 7.7 / 5.1 s | 2.0 / 2.0 s |
| 100 names, descending / ascending, accepted | 2.2 / 1.8 s | 1.3 / 1.3 s |
| one name across 1,000 cells | 1.1 s | 0.6 s |

Review of the first ceiling found four costs td-css did not count: an
element that changed one custom name copied its whole inherited map
entry by entry, an override walked the replaced value's tokens to
subtract its bytes, an attribute lookup scanned the element's
attributes for one step, and custom winners were inserted one by one
into a sorted map, quadratic in names arriving in descending order.
td-css now merges the inherited map once and counts its copies, keeps
each entry's bytes beside it, charges the scan through
`attribute_count`, and sorts the custom declarations once
(td-css/DESIGN.md §2, §3 and §5). Elements with `display: none` are
still cascaded, since their descendants inherit from them, and are
charged like any other. A second review found the same pattern twice
more: a declaration's references were inserted one by one, in token
order, into a sorted map, and resolution and cycle detection filled
sorted maps in visiting order, so `p{--x:var(--z043000)…var(--z000001)}`
took 206 ms an element at 234 ns a unit. td-css now sorts and dedups each
declaration's references once and indexes the graph, cycle detection
and resolution by a name's position among the element's sorted names.

Every order-dependent structure reachable from one element's cascade,
its style's interning, or td-layout's per-element path, after that
audit:

| Site | Worst order cost | Now |
| --- | --- | --- |
| a declaration's `var()` references (td-css `dependencies`) | quadratic in references | collected, sorted, deduplicated |
| dependency graph, cycle detection, resolved values (`variables::compute`, `cycles`) | quadratic in names, by visiting order | indexed by position |
| the element's custom winners (`compute_inner`) | quadratic in names, descending | collected, sorted, last per name |
| the element's custom map, merged with the parent's | linear, appends | one ordered merge, copies charged |
| winning declarations, computed values, `font` prefix | by property | bounded by the longhand roster |
| candidate rules (`RuleIndex::candidates`) | none: sorted and deduplicated once | charged per candidate, more past 2,048 |
| style pool buckets, custom buckets, map and token identities | a shift of the index's length per new key | charged that length against `MAX_POOL_WORK` |

td-layout's own per-element path and td-dom's projection keep no sorted
structure: they append. The rule index is built when a set compiles,
under compilation's bounds.

The weights are fitted so that no measured shape costs much more than
25 ns a unit; the corpus pages below cost 9 to 23 ns, counting td-dom's
projection and box generation, more for the smallest, whose fixed costs
dominate. Parsing a `style` attribute is outside the weights: the
declarations it gives are counted once taken, but its bytes and tokens
are not. It is linear in the attribute's bytes, which td-css's
MAX_TOKENS and MAX_DECLARATIONS bound for one element and the input for
a page: 4 MiB of `<p style="top:0;left:0;color:red">a` spends about
0.2 s more on its attributes than with them off (740 against 540 ms),
and 4 MiB of elements each holding the 32,767 declarations td-css
admits, about 176 ms of cascade for 395,369 units, some 450 ns a unit
(2026-11-15). Measured as
above (release, the same AMD Ryzen 7 5700G host,
2026-11-14, under a load average of 3 to 4 from other work), each
hostile row times one element computed repeatedly against its sheet,
then a page of 20,000 such paragraphs, or the elements the row names,
built to its result: "before" with the first ceiling (with the second
for the four reference and resolution rows, which shared their cost),
"after" with these fixes; the rows the second review's fixes changed were measured again
under a load average of 5 to 8. Where td-css's own caps now refuse a shape outright, the row
after it is its largest variant they accept.

| Shape, every element | µs an element | Units an element | ns a unit | Before | After |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2,000 universal `:not()` rules | 144 | 16,150 | 8.9 | 1.1 s | 1.2 s |
| 10,000 universal `:not()` rules | 3,198 | 120,158 | 26.6 | 2.5 s | 3.1 s |
| `var()` of 30,000 tokens | 6,564 | 301,571 | 21.8 | 2.6 s | 2.7 s |
| `var()` of 40,000 tokens | 9,743 | 402,040 | 24.2 | 2.8 s | 2.7 s |
| 30,000 declarations in one rule | 715 | 30,154 | 23.7 | 3.2 s | 3.2 s |
| 4,000 custom names on `*` | 3,006 | 349,158 | 8.6 | 3.5 s | 1.2 s |
| 8,000 custom names on `*` | 6,474 | 746,283 | 8.7 | 3.3 s | 1.2 s |
| 8,000 descending custom names on `*` | 6,042 | 746,568 | 8.1 | 6.8 s | 1.2 s |
| 100 custom names declared 320 times each | 4,877 | 229,175 | 21.3 | 13.0 s | 2.6 s |
| 2,400 custom names each a `var()` of a 50-word value | 17,295 | 1,451,813 | 11.9 | — | 1.9 s |
| 2,000 of those, 5,000 inherited names, 15,000 `:not()` rules | 17,688 | 1,422,864 | 12.4 | — | 1.8 s |
| 43,000 descending `var()` references, 140 `<p>` | 1,834 | 882,276 | 2.1 | 27.1 s accepted | 0.25 s accepted |
| the same ascending, 140 `<p>` | 2,080 | 882,276 | 2.4 | 0.96 s accepted | 0.25 s accepted |
| a first name referring to 4,095 later ones, 4,094 between | 6,808 | 910,491 | 7.5 | 4.5 s | 1.0 s |
| the same, the referring name sorting last | 7,747 | 910,491 | 8.5 | 2.5 s | 1.1 s |
| 8,000 inherited names, one changed, 262,000 `<p>` | 1,128 | 48,199 | 23.4 | 242 s accepted | 3.0 s |
| an inherited 130,000-token value overridden, 262,000 `<p>` | 5.2 | 194 | 26.8 | 95 s accepted | 1.6 s accepted |
| 140 rules of 1,000 `[x255]`, 900 256-attribute `<p>` | — | — | — | 113 s accepted | refused at once |
| 500 rules of four `[x255]`, the same 900 `<p>` | 2,050 | 132,150 | 15.5 | — | 1.8 s accepted |
| 1,380 `[t*=aaab i]` against a 100-byte value | — | — | — | 5.6 s | refused at once |
| 1,000 such rules | 468 | 35,650 | 13.1 | — | 1.6 s |
| 470 such rules against 300 bytes, 13,490 nodes | — | — | — | 4.2 s accepted | refused at once |
| 100 `:is()` of 64 attribute tests, 900 256-attribute `<p>` | — | — | — | 1.1 s accepted | refused at once |
| 30 such rules | 402 | 126,990 | 3.2 | — | 0.3 s accepted |
| 2,000 `:not()` rules, 900 256-attribute `<p>` | 469 | 144,150 | 3.3 | 0.4 s accepted | 0.4 s |

"Refused at once" is td-css's `MAX_MATCH_STEPS` on the first element,
in about 2 ms; rows not marked accepted are refused by the ceiling. So
the worst accepted cascade is about 3.5 s on this host, beside what
parsing, td-dom's projection and `MAX_POOL_WORK` cost: the costliest
shapes per unit reach the ceiling in 3.0 to 3.4 s, and loaded runs vary
by a fifth. A lookup is charged for every attribute its element has,
so the 256-attribute shapes are charged more than they cost, at 3 to
15 ns a unit, and a real page's elements, with a handful, about one
step more a lookup. The pages, fetched again with their stylesheets and
cut at MAX_PAGE_INPUT where longer, under the desktop environment of §6:

| Page | Elements cascaded | Units before / after | Cascade ms before / after |
| --- | ---: | ---: | ---: |
| WHATWG HTML, cut | 39,890 | 49,593,658 / 49,593,538 | 657 / 649 |
| Wikipedia, World War II, cut | 16,287 | 36,092,394 / same | 420 / 423 |
| MDN | 5,041 | 31,941,580 / same | 491 / 283 |
| Wikipedia, Asha Bhosle's Hindi songs | 24,629 | 30,565,162 / same | 401 / 397 |
| Wikipedia, Donald Trump, cut | 14,634 | 25,862,994 / same | 317 / 316 |
| Wikipedia, Cascading Style Sheets | 5,834 | 11,195,997 / same | 138 / 136 |
| ECMAScript, cut | 35,164 | 9,609,835 / same | 216 / 216 |
| GitHub | 1,576 | 6,579,517 / same | 75 / 73 |
| Bootstrap | 1,053 | 1,451,233 / same | 31 / 29 |
| Debian, kernel.org, Rust Book | 298 at most | 47,666 at most | 1.3 at most |

These were fetched again for the second review and measured before and
after its fixes; MDN's 5,041 elements declare 229,820 custom names
between them, which position indexing makes cheaper.
The heaviest, the WHATWG specification, stays 2.6 times under the
ceiling, the longest Wikipedia article 3.5 times and MDN 4.0 times. MDN
is the densest, at 6,336 units an element and 98 a byte: at that
density the ceiling is reached at about 20,000 elements or 1.3 MB of
page, and half of it at about 10,000 elements or 650 KB, so a longer
MDN-shaped page has less than twice the margin and a much longer one
steps down. The mobile (390 by 844 px, dark) and print environments
raise no page by more than a fifth, and none nearer the ceiling than
WHATWG's 53.8 million units under mobile, 2.4 times under it. A
Tailwind-style sheet declaring 40 custom names on `*` costs 2,116 units
(22 µs) an element, so the ceiling refuses such a page past about
60,000 elements, in 1.3 s measured. The Guardian's front page is not in
the table; its cascade is measured below. The ceiling, the flag reads
and td-css's new charges cost nothing measurable: the corpus cascades
above agree within run-to-run noise, and when the ceiling was first measured the 2 MiB blocks shape
cascaded in 390 then 395 ms (medians of six interleaved rounds) and the
2 MiB shapes' layouts agreed within 1% with no flag and with an unset
one. Making td-dom's attribute counts inlinable keeps the `:link`
charge off the Wikipedia pages' time, which a call for it raised by a
tenth.

The attribute charge raises td-css's per-element match steps, which
`MAX_MATCH_STEPS` (150,000) bounds for each element, by the attributes
an element carries, which on these pages is 4 to 14 at most. Each
page's costliest element, without the charge and with it (every
element computed against the page's set):

| Page | Most match steps of one element | Under `MAX_MATCH_STEPS` |
| --- | ---: | ---: |
| Wikipedia, World War II, cut | 47,125 → 47,183 | 3.2 times |
| Wikipedia, Asha Bhosle's Hindi songs | 44,953 → 45,011 | 3.3 times |
| GitHub | 44,449 → 44,743 | 3.4 times |
| ECMAScript, cut | 44,212 → 44,212 | 3.4 times |
| Wikipedia, Donald Trump, cut | 43,973 → 44,033 | 3.4 times |
| Wikipedia, Cascading Style Sheets | 43,787 → 43,847 | 3.4 times |
| WHATWG HTML, cut | 15,521 → 15,521 | 9.7 times |
| MDN | 9,174 → 9,186 | 16 times |
| Bootstrap | 8,752 → 8,830 | 17 times |
| The Guardian | 4,042 → 4,094 | 37 times |
| Debian, kernel.org, Rust Book | 1,412 at most | 106 times or more |

No page comes within twice the bound: the charge adds at most 0.7%,
GitHub's, to a page's costliest element.

### Style-pool work on The Guardian

The Guardian's international front page fetched on 2026-11-15
(1,374,527 bytes, HTML SHA-256
`bab3d56cafd93b35c558e00dde7e2472140c4af33b6e1862918f56d25c837028`;
its 20 inline and linked sheets in source order, media-wrapped,
`eceef6f4f780023bd067700bff9e0b498d9e101b8aa413c01163035d54bbdccc`)
styles in 159 to 165 ms with 734 styles and 21,441,319 pool visits, 32%
of MAX_POOL_WORK, the same in every process and with fixed keys, and
lays out at 1280 px in 1.0 ms, 517 lines, 110,955 px tall, under §6's
deterministic metrics. Its elements declare their own custom
properties, so each such element brings a new map with new token arrays
even where its tokens equal an earlier element's: the pool keeps 70
maps and indexes 13,169 token arrays by address, each lookup and
insertion a fixed two visits (td-css/DESIGN.md, "Computed-style
sharing"). Most of the pool's work is traversing those maps and
comparing them with equal ones, linear in their size; a page reaches
MAX_POOL_WORK that way, or MAX_POOL_BYTES first, at some 5,500
distinct maps (td-css/DESIGN.md, "Computed-style sharing").

## 7. Not built

Advanced text needs a design of its own; painting and td-web's integration
are td-web/DESIGN.md §10's. §5's "Flex" and "Grid" each list their
departures.

A windowed layout holds the lines above its window in the row being laid
and in rows a rowspan holds open (§5, "Tables", "Windows"). A window past
524,288 lines held in one row is refused `MAX_PAGE_BYTES`, as the lines
vector would double past the page budget: on a page that is one cell of a
million lines, any window past 10,485,763 px, about 52% of it. Filtering a
cell's lines at its row's end whatever rowspans remain open would bound that
to the open spans' own lines; a row's own lines above the window cannot be
dropped before the row's height is known.
